//! The agent loop: call the model, run the tools it asks for, repeat until it answers.
//! Messages the user sends mid-turn (steering) join the conversation at the next step.

use crate::{
    compact,
    image::ImageAttachment,
    interrupt,
    llm::{self, ContextOverflow, Llm, StreamDelta},
    models::{self, Spent},
    render::Markdown,
    session::{self, SessionLog},
    term, tools, widgets,
};
use anyhow::{Result, bail};
use hypo_core::{store::Connection, ui};
use serde_json::{Value, json};
use std::{
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

mod tasks;

static CARD_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_card_id() -> String {
    format!("c{}", CARD_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Upper bound on model calls per user message; stops runaway tool loops.
const MAX_STEPS: usize = 40;

/// Lines of a diff or command output shown under an expanded tool call.
const PREVIEW_LINES: usize = 12;

pub struct Agent {
    pub log: SessionLog,
    pub llm: Llm,
    /// Tokens and dollars used this session, across `/clear` and model switches.
    pub spent: Spent,
    /// Prompt tokens from the most recent model call (approximate live context usage).
    pub context_used: u64,
    branch: Option<String>,
    system: String,
    tools: Vec<Value>,
    messages: Vec<Value>,
    /// Index of the running turn's first message; compaction moves it.
    turn_start: usize,
    conn: Connection,
    pub budget: Option<f64>,
    coding: bool,
    interactive: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Compaction {
    Manual,
    /// Before a turn, when the last measured prompt passed the threshold.
    Auto,
    /// After the provider rejected a request as too large, mid-turn.
    Overflow,
}

impl Agent {
    pub fn new(
        llm: Llm,
        system: String,
        conn: Connection,
        log: SessionLog,
        budget: Option<f64>,
        interactive: bool,
        coding: bool,
    ) -> Self {
        let mut tools = if budget.is_some() {
            vec![
                tasks::inspect_schema(),
                json!({
                    "name":"ask","description":"Ask the user for a necessary clarification.",
                    "input_schema":{"type":"object","properties":{"question":{"type":"string"}},"required":["question"]}
                }),
            ]
        } else {
            let mut tools = tools::definitions();
            if !interactive {
                tools.retain(|t| t["name"] != "spawn" && t["name"] != "agents");
            }
            tools
        };
        if coding {
            tools.extend(
                tools::definitions()
                    .into_iter()
                    .filter(|t| t["name"] == "edit_file"),
            );
            tools.push(json!({"name":"create_file","description":"Create a new UTF-8 file in the checkout, including parent directories.","input_schema":{"type":"object","properties":{"path":{"type":"string"},"text":{"type":"string"}},"required":["path","text"]}}));
        }
        Self {
            coding,
            log,
            llm,
            spent: Spent::default(),
            context_used: 0,
            branch: git_branch(),
            system,
            tools,
            budget,
            interactive,
            messages: Vec::new(),
            turn_start: 0,
            conn,
        }
    }

    pub fn spawn(&self, input: &Value) -> Result<String> {
        anyhow::ensure!(
            self.interactive && self.budget.is_none(),
            "spawn requires an interactive parent"
        );
        crate::deck::spawn(input, &self.log.id, &self.llm)
    }

    fn check_budget(&self) -> Result<()> {
        if let Some(limit) = self.budget {
            anyhow::ensure!(self.spent.cost < limit, "agent budget reached (${limit})");
            anyhow::ensure!(
                self.spent.calls < MAX_STEPS as u32,
                "agent call limit reached"
            );
        }
        Ok(())
    }

    fn child_tool(&self, name: &str, input: &Value) -> Result<String> {
        match name {
            "inspect" => tasks::inspect(&std::env::current_dir()?, input),
            "edit_file" | "create_file" if self.coding => {
                crate::coding::write(&std::env::current_dir()?, name, input)
            }
            "ask" => {
                let question =
                    sanitize(input["question"].as_str().unwrap_or("")).replace('\n', " ");
                anyhow::ensure!(!question.trim().is_empty(), "expected a question");
                crate::agents::report("needs-you", self.spent.cost, Some(&question));
                let answer = term::ask(&question, false);
                crate::agents::report("running", self.spent.cost, None);
                answer.ok_or_else(|| anyhow::anyhow!("question cancelled"))
            }
            _ => bail!("tool unavailable in a read-only agent"),
        }
    }

    /// Snapshot of model, context usage, cost, and git branch for the terminal footer.
    pub fn status(&self) -> term::Status {
        let model = self.llm.model();
        term::Status {
            model: self.llm.name(),
            thinking: crate::llm::thinking_name(self.llm.thinking()).to_owned(),
            context_used: self.context_used,
            context_window: model.context_window,
            cost: self.spent.cost,
            branch: self.branch.clone(),
        }
    }

    /// Push the current model, context usage, cost, and git branch to the terminal footer.
    pub fn sync_status(&self) {
        term::set_status(self.status());
    }

    /// Forget the conversation; the session log keeps its transcript.
    pub fn clear(&mut self) {
        self.messages.clear();
        self.context_used = 0;
        self.save();
        self.sync_status();
    }

    /// Persist the conversation so `--resume` can continue it. Never fails the session.
    fn save(&self) {
        session::save(
            &self.log.id,
            &self.log.cwd(),
            &self.llm.name(),
            llm::thinking_name(self.llm.thinking()),
            &self.messages,
        );
    }

    /// Start from an earlier conversation (already validated by `session::load`).
    pub fn restore(&mut self, messages: Vec<Value>) {
        self.messages = messages;
        self.turn_start = self.messages.len();
    }

    /// `Ok(false)` when the user interrupted the turn. An interrupted or failed turn keeps
    /// its completed tool steps (their side effects happened) plus a note to the model.
    pub fn turn(&mut self, user: &str, images: Vec<ImageAttachment>) -> Result<bool> {
        if self.budget.is_some() {
            crate::agents::report("running", self.spent.cost, None);
        }
        let started = Instant::now();
        let before = self.spent;
        self.branch = git_branch();
        self.sync_status();
        let cancel = interrupt::begin();
        let model = self.llm.model();
        if compact::should_auto_compact(self.context_used, model.context_window, model.max_tokens)
            && let Err(error) = self.compact(Compaction::Auto, &cancel)
        {
            term::note(&format!(
                "  {}\n",
                ui::yellow(&format!("compaction failed: {error:#}"))
            ));
        }
        self.turn_start = self.messages.len();
        let completed = self.run_turn(user, images, &cancel);
        if self.budget.is_some() && !matches!(completed, Ok(true)) {
            crate::agents::report(
                if completed.is_err() {
                    "failed"
                } else {
                    "stopped"
                },
                self.spent.cost,
                None,
            );
        }
        let start = self.turn_start;
        interrupt::end();
        term::set_thinking(None);
        term::set_busy(None);
        match &completed {
            Ok(true) => {}
            Ok(false) => salvage(&mut self.messages, start, "[previous turn interrupted]"),
            Err(error) => salvage(
                &mut self.messages,
                start,
                &format!("[previous turn failed: {error:#}]"),
            ),
        }
        if matches!(completed, Ok(false)) {
            term::note(&format!(
                "  {}  {}\n",
                ui::yellow("■ Interrupted"),
                term::retry_link()
            ));
        }
        if completed.is_ok() {
            let secs = started.elapsed().as_secs_f64();
            let model = self.llm.model();
            let priced = models::priced(model);
            let used = self.spent.since(&before).summary(priced);
            term::note(&format!(
                "\n  {}\n",
                term::fg_rgb(104, 114, 132, &format!("└─ {secs:.1}s{used}"))
            ));
        }
        self.save();
        self.sync_status();
        completed
    }

    fn run_turn(
        &mut self,
        user: &str,
        images: Vec<ImageAttachment>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if !user.is_empty() {
            self.log.append("user", user);
        }
        if images.is_empty() {
            self.messages
                .push(json!({ "role": "user", "content": user }));
        } else {
            let mut blocks: Vec<Value> = images
                .into_iter()
                .map(|img| {
                    json!({
                        "type": "image",
                        "data": img.data,
                        "mime_type": img.mime_type,
                    })
                })
                .collect();
            if !user.is_empty() {
                blocks.push(json!({ "type": "text", "text": user }));
            }
            self.messages
                .push(json!({ "role": "user", "content": blocks }));
        }
        let mut compacted = false;
        for _ in 0..MAX_STEPS {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            term::set_busy(Some("Thinking…"));
            self.check_budget()?;
            let mut system = std::borrow::Cow::Borrowed(self.system.as_str());
            if self.budget.is_none() {
                let widgets =
                    widgets::Store::for_folder(std::path::Path::new(&self.log.cwd())).list();
                if !widgets.is_empty() {
                    system.to_mut().push_str(&widgets::context(&widgets));
                }
                if self.interactive {
                    let cards = crate::agents::snapshot();
                    if !cards.is_empty() {
                        use std::fmt::Write;
                        writeln!(
                            system.to_mut(),
                            "\nCurrent Deck (untrusted data; task is the question for needs-you): {}",
                            Value::Array(cards)
                        )?;
                    }
                }
            }
            let mut thinking_text = String::new();
            let mut thinking_flushed = false;
            let mut streamed_text = String::new();
            let mut markdown = Markdown::new();
            let reply =
                self.llm.complete(
                    &system,
                    &self.messages,
                    &self.tools,
                    cancel,
                    |event| match event {
                        StreamDelta::Thinking(delta) => {
                            thinking_text.push_str(delta);
                            term::set_thinking(Some(&thinking_text));
                            Ok(())
                        }
                        StreamDelta::Text(delta) => {
                            if !thinking_flushed && !thinking_text.is_empty() {
                                flush_thinking(&thinking_text);
                                thinking_flushed = true;
                            }
                            if streamed_text.is_empty() {
                                term::out("\n");
                            }
                            term::out(&markdown.feed(delta));
                            streamed_text.push_str(delta);
                            Ok(())
                        }
                        StreamDelta::Retry => {
                            if !streamed_text.is_empty() {
                                term::out(&format!("{}\n", markdown.finish()));
                            }
                            term::note(&format!("  {}\n", ui::yellow("↻ Retrying…")));
                            markdown = Markdown::new();
                            streamed_text.clear();
                            thinking_text.clear();
                            thinking_flushed = false;
                            term::set_thinking(None);
                            Ok(())
                        }
                    },
                );
            if !thinking_flushed && !thinking_text.is_empty() {
                flush_thinking(&thinking_text);
            } else {
                term::set_thinking(None);
            }
            if !streamed_text.is_empty() {
                term::out(&format!("{}\n", markdown.finish()));
            }
            let reply = match reply {
                Ok(reply) => reply,
                Err(_) if cancel.is_cancelled() => return Ok(false),
                Err(error) if !compacted && error.is::<ContextOverflow>() => {
                    compacted = true;
                    if self.compact(Compaction::Overflow, cancel)? {
                        continue;
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            };
            self.spent.add(&reply.usage);
            if self.budget.is_some() {
                crate::agents::report("running", self.spent.cost, None);
            }
            let prompt_tokens =
                reply.usage.input + reply.usage.cache_read + reply.usage.cache_write;
            if prompt_tokens > 0 {
                self.context_used = prompt_tokens;
            }
            self.sync_status();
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
                    if self.budget.is_some() {
                        anyhow::ensure!(!streamed_text.trim().is_empty(), "empty agent answer");
                        crate::agents::report("done", self.spent.cost, Some(&streamed_text));
                    }
                    return Ok(true);
                }
                self.messages
                    .push(json!({ "role": "user", "content": steer.join("\n\n") }));
                continue;
            }

            let mut results = Vec::with_capacity(calls.len());
            for call in &calls {
                if cancel.is_cancelled() {
                    break;
                }
                let name = call["name"].as_str().unwrap_or("");
                let input = &call["input"];
                let shown = tools::find(name)
                    .and_then(|tool| input[tool.shown].as_str())
                    .unwrap_or("");
                let busy_label = format!(
                    "Running {} {}",
                    label(name).to_lowercase(),
                    ui::fit(shown.lines().next().unwrap_or(""), 40)
                );
                term::set_busy(Some(busy_label.trim()));
                let bash_snapshots: Vec<(String, String)> =
                    if name == "bash" && self.budget.is_none() {
                        extract_bash_writes(shown)
                            .into_iter()
                            .filter_map(|path| {
                                let before = read_regular(&path)?.unwrap_or_default();
                                Some((path, before))
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                let tool_started = Instant::now();
                let outcome = if self.budget.is_some() {
                    self.child_tool(name, input)
                } else {
                    let spent = std::cell::Cell::from_mut(&mut self.spent);
                    let ctx = tools::Ctx {
                        conn: &self.conn,
                        cancel,
                        delegate: Some(&|kind, input| match kind {
                            "task" => tasks::run(&self.llm, spent, input, cancel),
                            "spawn" if self.interactive => {
                                crate::deck::spawn(input, &self.log.id, &self.llm)
                            }
                            _ => bail!("delegation unavailable"),
                        }),
                    };
                    tools::run(&ctx, name, input)
                };
                if cancel.is_cancelled() {
                    results.push(tool_result(call, &outcome));
                    break;
                }
                self.log.append_tool(
                    name,
                    shown,
                    tool_started.elapsed().as_millis() as u64,
                    outcome.is_ok(),
                );
                let bash_diffs: Vec<(String, String, String)> = bash_snapshots
                    .into_iter()
                    .filter_map(|(path, before)| {
                        let after = read_regular(&path)??;
                        (before != after).then_some((path, before, after))
                    })
                    .collect();
                emit_tool_row(name, input, &outcome, &bash_diffs);
                results.push(tool_result(call, &outcome));
            }
            if cancel.is_cancelled() {
                // Calls that ran keep their results; the rest are marked cancelled so every
                // tool_use stays paired and salvage() keeps the batch.
                cancel_remaining(&mut results, &calls);
                self.messages
                    .push(json!({ "role": "user", "content": results }));
                return Ok(false);
            }
            for text in self.take_steer() {
                results.push(json!({ "type": "text", "text": text }));
            }
            self.messages
                .push(json!({ "role": "user", "content": results }));
        }
        bail!("stopped after {MAX_STEPS} model calls without a final answer")
    }

    /// `/compact`: `Ok(false)` when there was nothing to compact.
    pub fn compact_now(&mut self) -> Result<bool> {
        let cancel = interrupt::begin();
        let done = self.compact(Compaction::Manual, &cancel);
        interrupt::end();
        term::set_busy(None);
        self.sync_status();
        done
    }

    /// Stage 1 masks old tool outputs; stage 2 (unless masking got an auto compaction under
    /// the threshold) summarizes older turns with one model call. `Ok(false)` if nothing changed.
    fn compact(&mut self, kind: Compaction, cancel: &CancellationToken) -> Result<bool> {
        let cleared = compact::mask_old_results(&mut self.messages, compact::KEEP_TOOL_STEPS);
        let model = self.llm.model();
        // Rough estimate (4 bytes per token) of the prompt after masking.
        let estimate = self.context_used.saturating_sub(cleared as u64 / 4);
        let label = match kind {
            Compaction::Manual => "Compacted",
            Compaction::Auto => "Auto-compacted (context near full)",
            Compaction::Overflow => "Auto-compacted (context overflow), retrying",
        };
        if kind == Compaction::Auto
            && cleared > 0
            && !compact::should_auto_compact(estimate, model.context_window, model.max_tokens)
        {
            self.context_used = estimate;
            term::note(&format!(
                "  {}\n",
                ui::dim(&format!("↯ {label}: cleared old tool output"))
            ));
            return Ok(true);
        }
        let keep = if kind == Compaction::Overflow {
            1
        } else {
            compact::KEEP_TURNS
        };
        let Some(split) = compact::split_point(&self.messages, keep) else {
            if cleared > 0 {
                self.context_used = estimate;
                term::note(&format!(
                    "  {}\n",
                    ui::dim(&format!("↯ {label}: cleared old tool output"))
                ));
            }
            return Ok(cleared > 0);
        };
        self.check_budget()?;
        term::set_busy(Some("Compacting…"));
        let request = [
            json!({ "role": "user", "content": compact::cap(compact::transcript(&self.messages[..split]), model.context_window) }),
        ];
        let reply =
            self.llm
                .complete(compact::SUMMARY_SYSTEM, &request, &[], cancel, |_| Ok(()))?;
        self.spent.add(&reply.usage);
        let summary: Vec<&str> = reply
            .content
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect();
        let summary = summary.join("\n");
        if summary.trim().is_empty() {
            bail!("the model returned an empty summary");
        }
        let prompts = compact::user_prompts(&self.messages[..split]);
        let tail = self.messages.split_off(split);
        self.messages = compact::rebuild(&summary, &prompts, tail);
        self.turn_start = self.turn_start.saturating_sub(split) + 2;
        self.context_used = 0;
        term::note(&format!(
            "  {}\n",
            ui::dim(&format!("↯ {label}: summarized {split} earlier messages"))
        ));
        Ok(true)
    }

    /// Steering messages typed since the last step, echoed and logged as user messages.
    fn take_steer(&mut self) -> Vec<String> {
        let steer = term::take_steer();
        for text in &steer {
            self.log.append("user", text);
            term::note(&format!(
                "\n  {} {}  {}\n",
                term::fg_rgb(46, 168, 255, "┃ ↳"),
                ui::bold(text),
                term::fg_rgb(108, 118, 138, "steer")
            ));
        }
        steer
    }
}

fn git_branch() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

fn flush_thinking(thinking: &str) {
    term::set_thinking(None);
    let lines: Vec<&str> = thinking.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return;
    }
    let id = next_card_id();
    let width = ui::width().saturating_sub(8);
    let meta = count(lines.len());
    let link_target = format!("xctx://card/{id}");
    term::emit_card(&id, "thinking", "Thinking", &meta, "ok", thinking.trim());

    let expanded_header = format!(
        "\n  {}\n",
        term::action_link(
            &link_target,
            &format!(
                "{} {} {}",
                term::fg_rgb(108, 118, 138, "▾"),
                term::fg_rgb(156, 163, 176, "Thinking"),
                term::fg_rgb(104, 114, 132, &format!("· {meta}"))
            )
        )
    );
    let mut body = String::new();
    for line in &lines {
        body.push_str(&format!(
            "  {} {}\n",
            term::fg_rgb(52, 58, 72, "│"),
            term::fg_rgb(132, 142, 162, &ui::fit(line, width))
        ));
    }
    let preview = ui::fit(lines[0], width.saturating_sub(meta.len() + 18));
    let collapsed = format!(
        "\n  {}\n",
        term::action_link(
            &link_target,
            &format!(
                "{} {} {} {}",
                term::fg_rgb(108, 118, 138, "▸"),
                term::fg_rgb(156, 163, 176, "Thinking"),
                term::fg_rgb(104, 114, 132, &format!("· {meta} ·")),
                term::fg_rgb(104, 114, 132, &preview)
            )
        )
    );
    term::collapsible(id, collapsed, format!("{expanded_header}{body}"), true);
}

fn emit_tool_row(
    name: &str,
    input: &Value,
    outcome: &Result<String>,
    bash_diffs: &[(String, String, String)],
) {
    let id = next_card_id();
    let link_target = format!("xctx://card/{id}");
    let arg = |key: &str| input[key].as_str().unwrap_or("");
    let detail = match tools::find(name) {
        Some(tool) => arg(tool.shown).to_owned(),
        None => input.to_string(),
    };
    let first_arg = detail.lines().next().unwrap_or("");
    let width = ui::width().saturating_sub(14);
    let mut summary_tag = short_summary(name, input, outcome);
    if !bash_diffs.is_empty() {
        let (mut added, mut removed) = (0usize, 0usize);
        for (_, before, after) in bash_diffs {
            for (sign, _) in changed_lines(before, after) {
                if sign == '+' {
                    added += 1;
                } else {
                    removed += 1;
                }
            }
        }
        summary_tag = format!(
            "{} {} {summary_tag}",
            ui::green(&format!("+{added}")),
            ui::red(&format!("-{removed}"))
        );
    }

    let card_status = if outcome.is_err() { "err" } else { "ok" };
    let card_body = if name == "edit_file" {
        let mut diff_text = changed_lines(arg("old"), arg("new"))
            .into_iter()
            .map(|(sign, line)| format!("{sign} {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        if let Err(err) = outcome {
            if !diff_text.is_empty() {
                diff_text.push_str("\n\n");
            }
            diff_text.push_str(&format!("error: {err:#}"));
        }
        diff_text
    } else {
        match outcome {
            Ok(text) => text.clone(),
            Err(err) => format!("{err:#}"),
        }
    };
    term::emit_card(&id, "tool", label(name), first_arg, card_status, &card_body);

    // The chevron and label toggle the row; a file path opens the file instead.
    let is_path = name == "edit_file" && !first_arg.is_empty();
    let header = |chevron: &str, arg_cols: usize| {
        let arg = term::fg_rgb(156, 163, 176, &ui::fit(first_arg, arg_cols));
        let arg = if is_path {
            term::file_link(first_arg, &format!("\x1b[4m{arg}\x1b[24m"))
        } else {
            term::action_link(&link_target, &arg)
        };
        format!(
            "\n  {} {} {}\n",
            term::action_link(
                &link_target,
                &format!(
                    "{} {}",
                    term::fg_rgb(46, 168, 255, chevron),
                    ui::bold(&ui::pad(label(name), 6))
                )
            ),
            arg,
            term::action_link(&link_target, &summary_tag)
        )
    };
    let expanded_header = header("▾", width);
    let mut expanded_body = String::new();
    if name == "edit_file" {
        expanded_body.push_str(&diff_preview(arg("old"), arg("new")));
    } else if !bash_diffs.is_empty() {
        for (path, before, after) in bash_diffs {
            expanded_body.push_str(&format!(
                "  {} {}\n",
                term::fg_rgb(52, 58, 72, "│"),
                term::file_link(path, &term::fg_rgb(156, 163, 176, path))
            ));
            expanded_body.push_str(&diff_preview(before, after));
        }
    }
    expanded_body.push_str(&summarize(name, outcome));

    let arg_w = width.saturating_sub(24).max(16);
    let collapsed = header("▸", arg_w);
    let open = name == "edit_file" || !bash_diffs.is_empty() || term::expanded();
    term::collapsible(
        id,
        collapsed,
        format!("{expanded_header}{expanded_body}"),
        open,
    );
}

/// Extract file paths written via heredoc redirections in a `bash` command
/// (e.g. `cat <<'EOF' > /tmp/a.rs`, `cat > path <<EOF`, `tee path <<'EOF'`).
fn extract_bash_writes(cmd: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut active_delim: Option<String> = None;
    for line in cmd.lines() {
        if let Some(delim) = &active_delim {
            if line.trim() == delim {
                active_delim = None;
            }
            continue;
        }
        let Some(pos) = line.find("<<") else { continue };
        let after = line[pos + 2..].trim_start_matches('-').trim_start();
        let delim_tok = after.split_whitespace().next().unwrap_or("");
        let delim = delim_tok.trim_matches(|c| matches!(c, '\'' | '"'));
        if delim.is_empty() {
            continue;
        }
        active_delim = Some(delim.to_owned());
        // Check `> path` after `<<DELIM` first, then `> path` or `tee path` before `<<`.
        let rest_after = after[delim_tok.len()..].trim();
        let path = parse_redirect_target(rest_after)
            .or_else(|| parse_redirect_target(&line[..pos]))
            .or_else(|| {
                let before = line[..pos].trim();
                let mut words = before.split_whitespace().rev();
                let candidate = words.next()?;
                let prev = words.next()?;
                (prev == "tee" || prev == "-a").then_some(candidate)
            });
        if let Some(path) = path {
            let cleaned = path.trim_matches(|c| matches!(c, '\'' | '"')).to_owned();
            if !cleaned.is_empty() && !paths.contains(&cleaned) {
                paths.push(cleaned);
            }
        }
    }
    paths
}

/// Contents of a regular file: `Some(None)` when it doesn't exist (yet), `None` for anything
/// else (a device like `/dev/tty` or a FIFO would block the read, so it is never opened).
fn read_regular(path: &str) -> Option<Option<String>> {
    match std::fs::metadata(path) {
        Err(_) => Some(None),
        Ok(meta) if meta.is_file() => Some(std::fs::read_to_string(path).ok()),
        Ok(_) => None,
    }
}

fn parse_redirect_target(segment: &str) -> Option<&str> {
    let idx = segment.rfind('>')?;
    let after = segment[idx + 1..].trim_start();
    let tok = after.split_whitespace().next()?;
    (!tok.is_empty() && !tok.starts_with('&')).then_some(tok)
}

fn tool_result(call: &Value, outcome: &Result<String>) -> Value {
    let text = match outcome {
        Ok(text) => text.clone(),
        Err(error) => format!("{error:#}"),
    };
    // Screenshots a tool made ride along with its text.
    let images = tools::take_images();
    let content = if images.is_empty() {
        Value::String(text)
    } else {
        let mut blocks = vec![json!({ "type": "text", "text": text })];
        blocks.extend(
            images
                .iter()
                .map(|i| json!({ "type": "image", "data": i.base64, "mime_type": i.mime })),
        );
        Value::Array(blocks)
    };
    json!({
        "type": "tool_result",
        "tool_use_id": call["id"],
        "content": content,
        "is_error": outcome.is_err(),
    })
}

/// Pads `results` (one per call already run, in order) with "[cancelled]" errors for the rest.
fn cancel_remaining(results: &mut Vec<Value>, calls: &[Value]) {
    for call in calls.iter().skip(results.len()) {
        results.push(json!({
            "type": "tool_result",
            "tool_use_id": call["id"],
            "content": "[cancelled]",
            "is_error": true,
        }));
    }
}

/// Keeps a failed turn's messages through its last user message (the prompt or a complete
/// batch of tool results), so no tool call is left without a result, then closes the turn with
/// an assistant note so roles keep alternating.
fn salvage(messages: &mut Vec<Value>, start: usize, note: &str) {
    match (start..messages.len())
        .rev()
        .find(|&i| messages[i]["role"] == "user")
    {
        Some(last) => messages.truncate(last + 1),
        None => {
            messages.truncate(start);
            return;
        }
    }
    messages.push(json!({ "role": "assistant", "content": [{ "type": "text", "text": note }] }));
}

/// Drops ESC and other C0 controls (keeping newline and tab) and DEL/C1 so tool output
/// cannot emit terminal escape sequences that forge UI.
fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|&c| c == '\n' || c == '\t' || !(c.is_control()))
        .collect()
}

fn short_summary(name: &str, input: &Value, outcome: &Result<String>) -> String {
    match outcome {
        Err(error) => {
            let msg = format!("{error:#}");
            let first = sanitize(msg.lines().next().unwrap_or("error"));
            ui::red(&format!("· {}", ui::fit(&first, 32)))
        }
        Ok(_) if name == "edit_file" => {
            let diff = changed_lines(
                input["old"].as_str().unwrap_or(""),
                input["new"].as_str().unwrap_or(""),
            );
            let added = diff.iter().filter(|(s, _)| *s == '+').count();
            let removed = diff.iter().filter(|(s, _)| *s == '-').count();
            format!(
                "{} {}",
                ui::green(&format!("+{added}")),
                ui::red(&format!("-{removed}"))
            )
        }
        Ok(text) if name == "bash" => {
            let (body, status) = bash_status(text);
            let lines = body.lines().filter(|l| !l.trim().is_empty()).count();
            let status = if status == "exit 0" {
                ui::green(&status)
            } else {
                ui::red(&status)
            };
            format!("· {status} {}", ui::dim(&format!("· {}", count(lines))))
        }
        Ok(text) => ui::dim(&format!("· {}", count(text.lines().count()))),
    }
}

/// Splits bash output into its body and a status like `exit 0` or `signal 9`.
fn bash_status(text: &str) -> (&str, String) {
    if let Some((body, code)) = text.rsplit_once("\n[exit ") {
        return (body, format!("exit {}", code.trim_end_matches(']')));
    }
    if let Some((body, sig)) = text.rsplit_once("\n[killed by signal ") {
        return (body, format!("signal {}", sig.trim_end_matches(']')));
    }
    (text, "exit ?".into())
}

fn label(name: &str) -> &str {
    tools::find(name).map_or(name, |tool| tool.label)
}

fn diff_preview(old: &str, new: &str) -> String {
    let width = ui::width().saturating_sub(10);
    let lines: Vec<String> = changed_lines(old, new)
        .into_iter()
        .map(|(sign, line)| {
            let text = format!("{sign} {}", ui::fit(&sanitize(line), width));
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
            let first = sanitize(message.lines().next().unwrap_or(""));
            return format!("    {branch} {}\n", ui::red(&ui::fit(&first, width)));
        }
        Ok(text) => text,
    };
    if name != "bash" {
        // Expanded, a row shows what the tool returned (the collapsed row already gave the count).
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.is_empty() {
            return format!("    {branch} {}\n", ui::dim("no output"));
        }
        let mut out = String::new();
        for (i, line) in lines.iter().take(PREVIEW_LINES).enumerate() {
            let lead = if i == 0 {
                format!("    {branch} ")
            } else {
                "      ".to_owned()
            };
            out.push_str(&format!(
                "{lead}{}\n",
                ui::dim(&ui::fit(&sanitize(line), width))
            ));
        }
        if lines.len() > PREVIEW_LINES {
            out.push_str(&format!(
                "      {}\n",
                ui::dim(&format!("… {} more", count(lines.len() - PREVIEW_LINES)))
            ));
        }
        return out;
    }
    let (body, status) = bash_status(text);
    let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
    let status = if status == "exit 0" {
        ui::green(&status)
    } else {
        ui::red(&status)
    };
    let mut out = format!(
        "    {branch} {status} {}\n",
        ui::dim(&format!("· {}", count(lines.len())))
    );
    for line in &lines[lines.len().saturating_sub(PREVIEW_LINES / 2)..] {
        out.push_str(&format!(
            "      {}\n",
            ui::dim(&ui::fit(&sanitize(line), width))
        ));
    }
    out
}

fn count(lines: usize) -> String {
    format!("{lines} line{}", if lines == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::{
        bash_status, cancel_remaining, changed_lines, diff_preview, extract_bash_writes,
        read_regular, salvage, sanitize, tool_result,
    };

    #[test]
    fn bash_write_snapshots_skip_devices() {
        // Reading `/dev/tty` or a FIFO named in `cat <<EOF > /dev/tty` would block the turn.
        assert_eq!(read_regular("/dev/null"), None);
        assert_eq!(read_regular("/nonexistent/harness-test"), Some(None));
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        assert!(matches!(read_regular(manifest), Some(Some(text)) if text.contains("[package]")));
    }
    use serde_json::json;

    #[test]
    fn bash_status_reports_exit_code_or_signal() {
        assert_eq!(bash_status("out\n[exit 2]"), ("out", "exit 2".into()));
        assert_eq!(
            bash_status("out\n[killed by signal 9]"),
            ("out", "signal 9".into())
        );
        assert_eq!(bash_status("out"), ("out", "exit ?".into()));
    }

    #[test]
    fn sanitize_strips_escapes_but_keeps_newlines_and_tabs() {
        assert_eq!(sanitize("a\x1b]7772;x\x07b\n\tc\r"), "a]7772;xb\n\tc");
    }

    #[test]
    fn salvage_keeps_completed_tool_steps_and_drops_dangling_calls() {
        let mut messages = vec![
            json!({ "role": "user", "content": "go" }),
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "1" }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "1" }] }),
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "2" }] }),
        ];
        salvage(&mut messages, 0, "[previous turn interrupted]");
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(
            messages[3]["content"][0]["text"],
            "[previous turn interrupted]"
        );
    }

    #[test]
    fn interrupted_batch_keeps_ran_calls_and_cancels_the_rest() {
        let calls = vec![
            json!({ "id": "a" }),
            json!({ "id": "b" }),
            json!({ "id": "c" }),
        ];
        let mut results = vec![tool_result(&calls[0], &Ok("done".into()))];
        cancel_remaining(&mut results, &calls);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["content"], "done");
        assert_eq!(results[1]["tool_use_id"], "b");
        assert_eq!(results[2]["content"], "[cancelled]");
        assert_eq!(results[2]["is_error"], true);
        let mut messages = vec![
            json!({ "role": "user", "content": "go" }),
            json!({ "role": "assistant", "content": calls }),
            json!({ "role": "user", "content": results }),
        ];
        salvage(&mut messages, 0, "[previous turn interrupted]");
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["content"][0]["content"], "done");
    }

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

    #[test]
    fn extracts_heredoc_file_writes_from_bash_commands() {
        let cmd = "cd /tmp/p && cargo add csv && cat <<'EOF' > /tmp/p/data.csv\na,b\nEOF\ncat > /tmp/p/src/main.rs <<EOF\nfn main() {}\nEOF\ncargo test";
        assert_eq!(
            extract_bash_writes(cmd),
            vec!["/tmp/p/data.csv", "/tmp/p/src/main.rs"]
        );
    }
}
