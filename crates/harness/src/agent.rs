//! The agent loop: call the model, run the tools it asks for, repeat until it answers.
//! Messages the user sends mid-turn (steering) join the conversation at the next step.

use crate::{
    interrupt, llm::Llm, models::Spent, render::Markdown, session::SessionLog, term, tools,
};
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
    /// Tokens and dollars used this session, across `/clear` and model switches.
    pub spent: Spent,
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
            spent: Spent::default(),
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
        let before = self.spent;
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
            let model = self.llm.model();
            let priced = model.cost.input > 0.0 || model.cost.output > 0.0;
            let used = self.spent.since(&before).summary(priced);
            term::note(&format!("  {}\n", ui::dim(&format!("─ {secs:.1}s{used}"))));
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
            self.spent.add(&reply.usage);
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
                let ctx = tools::Ctx {
                    conn: &self.conn,
                    cancel,
                };
                let tool_started = Instant::now();
                let outcome = tools::run(&ctx, name, input);
                if cancel.is_cancelled() {
                    return Ok(false);
                }
                let shown = tools::find(name)
                    .and_then(|tool| input[tool.shown].as_str())
                    .unwrap_or("");
                self.log.append_tool(
                    name,
                    shown,
                    tool_started.elapsed().as_millis() as u64,
                    outcome.is_ok(),
                );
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
    tools::find(name).map_or(name, |tool| tool.label)
}

/// `● Bash   cargo test`; edits also show the changed lines.
fn describe(name: &str, input: &Value) -> String {
    let arg = |key: &str| input[key].as_str().unwrap_or("");
    let detail = match tools::find(name) {
        Some(tool) => arg(tool.shown).to_owned(),
        None => input.to_string(),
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
    let lines: Vec<String> = changed_lines(old, new)
        .into_iter()
        .map(|(sign, line)| {
            let text = format!("{sign} {}", ui::fit(line, width));
            if sign == '-' {
                ui::red(&text)
            } else {
                ui::green(&text)
            }
        })
        .collect();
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

/// Removed (`-`) and added (`+`) lines, from a longest-common-subsequence line diff.
/// ponytail: O(old × new) table; fine for edit snippets, not for whole large files.
fn changed_lines<'a>(old: &'a str, new: &'a str) -> Vec<(char, &'a str)> {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    // common[i][j]: LCS length of a[i..] and b[j..].
    let mut common = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i][j] = if a[i] == b[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            (i, j) = (i + 1, j + 1);
        } else if j == b.len() || (i < a.len() && common[i + 1][j] >= common[i][j + 1]) {
            out.push(('-', a[i]));
            i += 1;
        } else {
            out.push(('+', b[j]));
            j += 1;
        }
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
    use super::{changed_lines, diff_preview};

    #[test]
    fn unchanged_lines_in_the_middle_are_skipped() {
        let old = "    return a - b\n\n\ndef average(numbers):\n    return sum(numbers)";
        let new = "    return a + b\n\n\ndef average(numbers):\n    if not numbers:\n        raise ValueError\n    return sum(numbers)";
        assert_eq!(
            changed_lines(old, new),
            vec![
                ('-', "    return a - b"),
                ('+', "    return a + b"),
                ('+', "    if not numbers:"),
                ('+', "        raise ValueError"),
            ]
        );
    }

    #[test]
    fn diff_preview_shows_only_changed_lines() {
        let preview = diff_preview("a\nold\nz", "a\nnew\nz");
        assert!(preview.contains("- old") && preview.contains("+ new"));
        assert!(!preview.contains("- a") && !preview.contains('z'));
        assert!(diff_preview(&"x\n".repeat(20), "").contains("more lines"));
    }
}
