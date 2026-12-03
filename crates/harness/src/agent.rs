//! The agent loop: call the model, run the tools it asks for, repeat until it answers.
//! Messages the user sends mid-turn (steering) join the conversation at the next step.

use crate::{interrupt, llm::Llm, render::Markdown, session::SessionLog, term, tools};
use anyhow::{Result, bail};
use hypo_core::{store::Connection, ui};
use serde_json::{Value, json};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// Upper bound on model calls per user message; stops runaway tool loops.
const MAX_STEPS: usize = 40;

/// Lines of a diff or command output shown under a tool call.
const PREVIEW_LINES: usize = 8;

pub struct Agent {
    pub log: SessionLog,
    pub llm: Llm,
    system: String,
    tools: Vec<Value>,
    messages: Vec<Value>,
    conn: Connection,
}

impl Agent {
    pub fn new(llm: Llm, system: String, conn: Connection, log: SessionLog) -> Self {
        Self {
            log,
            llm,
            system,
            tools: tools::definitions(),
            messages: Vec::new(),
            conn,
        }
    }

    /// Forget the conversation; the session log keeps its transcript.
    pub fn clear(&mut self) {
        self.messages.clear();
    }

    /// `Ok(false)` when the user interrupted the turn. An interrupted or failed turn is
    /// dropped from the history, so the next message starts from a consistent state.
    pub fn turn(&mut self, user: &str) -> Result<bool> {
        let start = self.messages.len();
        let started = Instant::now();
        let cancel = interrupt::begin();
        let completed = self.run_turn(user, &cancel);
        interrupt::end();
        term::set_busy(None);
        if !matches!(completed, Ok(true)) {
            self.messages.truncate(start);
        }
        if matches!(completed, Ok(false)) {
            term::note(&format!("  {}\n", ui::yellow("■ Interrupted")));
        }
        if completed.is_ok() {
            let secs = started.elapsed().as_secs_f64();
            term::note(&format!("  {}\n", ui::dim(&format!("─ {secs:.1}s"))));
        }
        completed
    }

    fn run_turn(&mut self, user: &str, cancel: &CancellationToken) -> Result<bool> {
        self.log.append("user", user);
        self.messages
            .push(json!({ "role": "user", "content": user }));
        for _ in 0..MAX_STEPS {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            term::set_busy(Some("Thinking…"));
            let mut streamed_text = String::new();
            let mut markdown = Markdown::new();
            let reply =
                self.llm
                    .complete(&self.system, &self.messages, &self.tools, cancel, |delta| {
                        if streamed_text.is_empty() {
                            term::out("\n");
                        }
                        term::out(&markdown.feed(delta));
                        streamed_text.push_str(delta);
                        Ok(())
                    });
            if !streamed_text.is_empty() {
                term::out(&format!("{}\n", markdown.finish()));
            }
            let reply = match reply {
                Ok(reply) => reply,
                Err(_) if cancel.is_cancelled() => return Ok(false),
                Err(error) => return Err(error),
            };
            self.log.append("assistant", &streamed_text);

            let calls: Vec<Value> = reply
                .content
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .cloned()
                .collect();
            self.messages
                .push(json!({ "role": "assistant", "content": reply.content }));
            if calls.is_empty() {
                // Messages typed during the answer keep the turn going.
                let steer = self.take_steer();
                if steer.is_empty() {
                    return Ok(true);
                }
                self.messages
                    .push(json!({ "role": "user", "content": steer.join("\n\n") }));
                continue;
            }

            let mut results = Vec::with_capacity(calls.len());
            for call in &calls {
                if cancel.is_cancelled() {
                    return Ok(false);
                }
                let name = call["name"].as_str().unwrap_or("");
                let input = &call["input"];
                term::note(&format!("\n{}", describe(name, input)));
                term::set_busy(Some(&format!("Running {}…", label(name).to_lowercase())));
                let outcome = tools::run(&self.conn, name, input, cancel);
                if cancel.is_cancelled() {
                    return Ok(false);
                }
                term::note(&summarize(name, &outcome));
                results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call["id"],
                    "content": match &outcome { Ok(text) => text.clone(), Err(error) => format!("{error:#}") },
                    "is_error": outcome.is_err(),
                }));
            }
            for text in self.take_steer() {
                results.push(json!({ "type": "text", "text": text }));
            }
            self.messages
                .push(json!({ "role": "user", "content": results }));
        }
        bail!("stopped after {MAX_STEPS} model calls without a final answer")
    }

    /// Steering messages typed since the last step, echoed and logged as user messages.
    fn take_steer(&mut self) -> Vec<String> {
        let steer = term::take_steer();
        for text in &steer {
            self.log.append("user", text);
            term::note(&format!(
                "\n  {} {}  {}\n",
                ui::accent("↳"),
                ui::bold(text),
                ui::dim("steer")
            ));
        }
        steer
    }
}

fn label(name: &str) -> &str {
    match name {
        "read_file" => "Read",
        "write_file" => "Write",
        "edit_file" => "Edit",
        "bash" => "Bash",
        "memory_search" => "Memory",
        other => other,
    }
}

/// `● Bash   cargo test`; edits also show the changed lines.
fn describe(name: &str, input: &Value) -> String {
    let arg = |key: &str| input[key].as_str().unwrap_or("");
    let detail = match name {
        "read_file" | "write_file" | "edit_file" => arg("path").to_owned(),
        "bash" => arg("command").to_owned(),
        "memory_search" => format!("“{}”", arg("query")),
        _ => input.to_string(),
    };
    let width = ui::width().saturating_sub(12);
    let mut out = format!(
        "  {} {} {}\n",
        ui::accent("●"),
        ui::bold(&ui::pad(label(name), 6)),
        ui::cyan(&ui::fit(detail.lines().next().unwrap_or(""), width))
    );
    if name == "edit_file" {
        out.push_str(&diff_preview(arg("old"), arg("new")));
    }
    out
}

fn diff_preview(old: &str, new: &str) -> String {
    let width = ui::width().saturating_sub(10);
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    // Skip the lines both sides share at the ends; show what actually differs.
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let removed = old_lines[prefix..old_lines.len() - suffix]
        .iter()
        .map(|line| ui::red(&format!("- {}", ui::fit(line, width))));
    let added = new_lines[prefix..new_lines.len() - suffix]
        .iter()
        .map(|line| ui::green(&format!("+ {}", ui::fit(line, width))));
    let lines: Vec<String> = removed.chain(added).collect();
    let mut out: String = lines
        .iter()
        .take(PREVIEW_LINES)
        .map(|line| format!("    {line}\n"))
        .collect();
    if lines.len() > PREVIEW_LINES {
        let hidden = lines.len() - PREVIEW_LINES;
        out.push_str(&format!(
            "    {}\n",
            ui::dim(&format!("… {hidden} more lines"))
        ));
    }
    out
}

/// `⎿ exit 0 · 12 lines` plus the tail of the output, or the error.
fn summarize(name: &str, outcome: &Result<String>) -> String {
    let branch = ui::dim("⎿");
    let width = ui::width().saturating_sub(10);
    let text = match outcome {
        Err(error) => {
            let message = format!("{error:#}");
            let first = message.lines().next().unwrap_or("");
            return format!("    {branch} {}\n", ui::red(&ui::fit(first, width)));
        }
        Ok(text) => text,
    };
    if name != "bash" {
        return format!("    {branch} {}\n", ui::dim(&count(text.lines().count())));
    }
    let (body, code) = text.rsplit_once("\n[exit ").unwrap_or((text, "?]"));
    let code = code.trim_end_matches(']');
    let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
    let status = format!("exit {code}");
    let status = if code == "0" {
        ui::green(&status)
    } else {
        ui::red(&status)
    };
    let mut out = format!(
        "    {branch} {status} {}\n",
        ui::dim(&format!("· {}", count(lines.len())))
    );
    for line in &lines[lines.len().saturating_sub(PREVIEW_LINES / 2)..] {
        out.push_str(&format!("      {}\n", ui::dim(&ui::fit(line, width))));
    }
    out
}

fn count(lines: usize) -> String {
    format!("{lines} line{}", if lines == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::diff_preview;

    #[test]
    fn diff_preview_shows_only_changed_lines() {
        let preview = diff_preview("a\nold\nz", "a\nnew\nz");
        assert!(preview.contains("- old") && preview.contains("+ new"));
        assert!(!preview.contains("- a") && !preview.contains('z'));
        assert!(diff_preview(&"x\n".repeat(20), "").contains("more lines"));
    }
}
