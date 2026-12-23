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
use hypo_core::{
    store::{self, Connection},
    ui,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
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
            tools.push(json!({"name":"bash","description":"Run a shell command in this isolated checkout (e.g., cargo test, linters). Timeout defaults to 60s (max 120s). Long output keeps its first 20 KB and last 8 KB.","input_schema":{"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"integer"}},"required":["command"]}}));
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

    fn child_tool(&self, name: &str, input: &Value, cancel: &CancellationToken) -> Result<String> {
        match name {
            "inspect" => tasks::inspect(&std::env::current_dir()?, input),
            "edit_file" | "create_file" if self.coding => {
                crate::coding::write(&std::env::current_dir()?, name, input)
            }
            "bash" if self.coding => {
                crate::coding::run_bash(&std::env::current_dir()?, input, cancel)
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
        if compact::should_auto_compact(self.context_used, model.context_window, model.max_tokens) {
            if let Err(error) = self.compact(Compaction::Auto, &cancel) {
                term::note(&format!(
                    "  {}\n",
                    ui::yellow(&format!("compaction failed: {error:#}"))
                ));
            }
        } else if compact::should_soft_mask(
            self.context_used,
            model.context_window,
            model.max_tokens,
        ) {
            self.soft_mask();
        }
        self.turn_start = self.messages.len();
        let mut tool_calls = 0usize;
        let completed = self.run_turn(user, images, &cancel, &mut tool_calls);
        if self.budget.is_some() && !matches!(completed, Ok(true)) {
            crate::agents::report(
                if completed.is_err() {
                    "failed"
                } else {
                    "stopped"
                },
                self.spent.cost,
                completed
                    .as_ref()
                    .err()
                    .map(|e| format!("{e:#}"))
                    .as_deref(),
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
        let secs = started.elapsed().as_secs_f64();
        if matches!(completed, Ok(false)) {
            let footer = format_interrupted_footer(
                secs,
                tool_calls,
                &term::retry_link(),
                ui::width(),
                ui::color(),
            );
            term::note(&footer);
        } else if completed.is_ok() {
            let model = self.llm.model();
            let priced = models::priced(model);
            let used = self.spent.since(&before).summary(priced);
            let footer = format_turn_footer(secs, tool_calls, &used, ui::width(), ui::color());
            term::note(&footer);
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
        tool_calls: &mut usize,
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
        let mut gate = VerifyGate::default();
        let mut repeats = RepeatGuard::default();
        for _ in 0..MAX_STEPS {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            term::set_busy(Some("Thinking…"));
            self.check_budget()?;
            let mut system = std::borrow::Cow::Borrowed(self.system.as_str());
            if self.budget.is_none() {
                system.to_mut().push_str(compact::PROGRESS_GUIDANCE);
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
            // A delegated agent that has spent most of its budget must report, not keep working.
            let wrap_up = self
                .budget
                .is_some_and(|limit| budget_phase(self.spent.cost, limit) == Phase::WrapUp);
            if wrap_up {
                system.to_mut().push_str(WRAP_UP_NOTE);
            }
            let tools = if wrap_up { &[][..] } else { &self.tools[..] };
            let mut thinking_text = String::new();
            let mut thinking_flushed = false;
            let mut streamed_text = String::new();
            let mut markdown = Markdown::new();
            let reply =
                self.llm.complete(
                    &system,
                    &self.messages,
                    tools,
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
                    if !wrap_up && gate.should_nudge() {
                        self.messages
                            .push(json!({ "role": "user", "content": VERIFY_NUDGE }));
                        continue;
                    }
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

            // A reply made only of read-only calls runs them concurrently; the loop below then
            // reports each result in order, exactly as for serial calls.
            let mut pre = if self.budget.is_none() {
                run_read_only_batch(&calls, cancel)
            } else {
                Vec::new()
            };
            let mut results = Vec::with_capacity(calls.len());
            for (idx, call) in calls.iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                let name = call["name"].as_str().unwrap_or("");
                let input = &call["input"];
                let shown = tools::find(name)
                    .and_then(|tool| input[tool.shown].as_str())
                    .unwrap_or("");
                let pre_snapshot = if matches!(name, "agents" | "spawn") {
                    crate::agents::snapshot()
                } else {
                    Vec::new()
                };
                if self.budget.is_some() && repeats.hit(name, input) {
                    bail!("stopped: the same `{name}` call repeated {REPEAT_LIMIT} times in a row");
                }
                let busy_label = busy_tool_label(name, input, &pre_snapshot);
                term::set_busy(Some(busy_label.trim()));
                if self.budget.is_some() {
                    crate::agents::report_activity(self.spent.cost, Some(busy_label.trim()));
                }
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
                let mut ran_ms = None;
                let outcome = if let Some((outcome, ms)) = pre.get_mut(idx).and_then(Option::take) {
                    ran_ms = Some(ms);
                    outcome
                } else if self.budget.is_some() {
                    self.child_tool(name, input, cancel)
                } else {
                    let spent = std::cell::Cell::from_mut(&mut self.spent);
                    let ctx = tools::Ctx {
                        conn: &self.conn,
                        cancel,
                        delegate: Some(&|kind, input| match kind {
                            "task" => tasks::run(&self.llm, spent, input, cancel),
                            "critique" => {
                                let (task, patch) = crate::agents::critique_material(input)?;
                                tasks::critique(&self.llm, spent, &task, &patch, cancel)
                            }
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
                *tool_calls += 1;
                gate.record(name, input, outcome.is_ok());
                self.log.append_tool(
                    name,
                    shown,
                    ran_ms.unwrap_or_else(|| tool_started.elapsed().as_millis() as u64),
                    outcome.is_ok(),
                );
                let bash_diffs: Vec<(String, String, String)> = bash_snapshots
                    .into_iter()
                    .filter_map(|(path, before)| {
                        let after = read_regular(&path)??;
                        (before != after).then_some((path, before, after))
                    })
                    .collect();
                let mut agent_snapshot = pre_snapshot;
                if matches!(name, "agents" | "spawn") {
                    for row in crate::agents::snapshot() {
                        if !agent_snapshot.iter().any(|r| r["id"] == row["id"]) {
                            agent_snapshot.push(row);
                        }
                    }
                }
                emit_tool_row(name, input, &outcome, &bash_diffs, &agent_snapshot);
                results.push(tool_result(call, &outcome));
            }
            // Launch the whole batch before waiting so independent children run concurrently.
            for (call, result) in calls.iter().zip(&mut results) {
                if cancel.is_cancelled() {
                    break;
                }
                if call["name"] != "spawn"
                    || call["input"]["background"] == true
                    || result["is_error"] == true
                {
                    continue;
                }
                let Some(id) = result["content"].as_str() else {
                    continue;
                };
                term::set_busy(Some("Waiting for agents…"));
                let handoff = crate::agents::handoff(id, cancel)
                    .unwrap_or_else(|e| format!("Agent {id} started. Collection failed: {e:#}"));
                result["content"] = Value::String(handoff);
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

    /// Where cleared tool output is kept. Delegated agents work in the user's tree or a
    /// checkout whose diff becomes a patch, so only the top-level agent writes there.
    fn spill_root(&self) -> Option<PathBuf> {
        self.budget.is_none().then(|| PathBuf::from(self.log.cwd()))
    }

    /// Early stage: past 70% of the window, clear old tool output (no model call) when that is
    /// worth a prompt-cache break.
    fn soft_mask(&mut self) {
        let spill = self.spill_root();
        let cleared = compact::mask_old_results(
            &mut self.messages,
            compact::KEEP_TOOL_STEPS,
            spill.as_deref(),
            compact::MIN_MASK_BYTES,
        );
        if cleared > 0 {
            self.context_used = self.context_used.saturating_sub(cleared as u64 / 4);
            term::note(&format!(
                "  {}\n",
                ui::dim("↯ Cleared old tool output (context past 70%)")
            ));
        }
    }

    /// Stage 1 masks old tool outputs; stage 2 (unless masking got an auto compaction under
    /// the threshold) summarizes older turns with one model call. `Ok(false)` if nothing changed.
    fn compact(&mut self, kind: Compaction, cancel: &CancellationToken) -> Result<bool> {
        let root = PathBuf::from(self.log.cwd());
        let spill = self.spill_root();
        let cleared = compact::mask_old_results(
            &mut self.messages,
            compact::KEEP_TOOL_STEPS,
            spill.as_deref(),
            compact::MIN_MASK_BYTES,
        );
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
            json!({ "role": "user", "content": format!("{}{}", compact::recent_header(&self.messages[..split]), compact::cap(compact::transcript(&self.messages[..split]), model.context_window)) }),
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
        let progress = compact::read_progress(&root);
        self.messages = compact::rebuild(&summary, &prompts, progress.as_deref(), tail);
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

/// Tools that only read, so a reply made of nothing else can run them concurrently.
fn is_read_only(name: &str) -> bool {
    matches!(name, "memory_search" | "web_search")
}

/// Runs `job(0..n)` on scoped threads; results come back in input order.
fn run_ordered<T: Send>(n: usize, job: impl Fn(usize) -> T + Sync) -> Vec<T> {
    std::thread::scope(|scope| {
        let job = &job;
        let handles: Vec<_> = (0..n).map(|i| scope.spawn(move || job(i))).collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// Outcome and milliseconds per call when every call in the reply is read-only and there are
/// at least two; empty otherwise (the caller then runs calls one by one). Each thread opens its
/// own database connection, since a connection is not shared across threads.
fn run_read_only_batch(
    calls: &[Value],
    cancel: &CancellationToken,
) -> Vec<Option<(Result<String>, u64)>> {
    let read_only = |c: &Value| is_read_only(c["name"].as_str().unwrap_or(""));
    if calls.len() < 2 || !calls.iter().all(read_only) || cancel.is_cancelled() {
        return Vec::new();
    }
    term::set_busy(Some(&format!("Running {} searches…", calls.len())));
    run_ordered(calls.len(), |i| {
        let name = calls[i]["name"].as_str().unwrap_or("");
        let started = Instant::now();
        let outcome = store::open().and_then(|conn| {
            let ctx = tools::Ctx {
                conn: &conn,
                cancel,
                delegate: None,
            };
            tools::run(&ctx, name, &calls[i]["input"])
        });
        Some((outcome, started.elapsed().as_millis() as u64))
    })
}

/// Consecutive identical tool calls a delegated agent may make before it is stopped.
const REPEAT_LIMIT: usize = 3;

/// Counts consecutive identical (name, input) tool calls.
#[derive(Default)]
struct RepeatGuard {
    last: Option<(String, String)>,
    count: usize,
}

impl RepeatGuard {
    /// True when this call is the `REPEAT_LIMIT`th identical one in a row.
    fn hit(&mut self, name: &str, input: &Value) -> bool {
        let key = (name.to_owned(), input.to_string());
        if self.last.as_ref() == Some(&key) {
            self.count += 1;
        } else {
            self.last = Some(key);
            self.count = 1;
        }
        self.count >= REPEAT_LIMIT
    }
}

#[derive(Debug, PartialEq)]
enum Phase {
    Working,
    /// 80% of the budget is spent: finish with a report.
    WrapUp,
    Exhausted,
}

fn budget_phase(spent: f64, limit: f64) -> Phase {
    if spent >= limit {
        Phase::Exhausted
    } else if spent >= limit * 0.8 {
        Phase::WrapUp
    } else {
        Phase::Working
    }
}

const WRAP_UP_NOTE: &str = "\nBudget nearly spent: do not call any more tools. Write your final \
report now from what you have, and say what remains undone.";

/// Sent once per turn when the model is about to finish after changing files without running
/// anything since.
const VERIFY_NUDGE: &str = "[harness note] You changed files this turn but have not run any \
command since the last change. Run the project's tests, build or check now and report the \
result, or say plainly that you could not.";

/// Completion gate: has this turn edited files and not run a command since?
#[derive(Default)]
struct VerifyGate {
    edited: bool,
    verified: bool,
    nudged: bool,
}

impl VerifyGate {
    /// Call after each tool call, in order. An `edit_file`/`create_file` or a bash heredoc write
    /// is an edit; any other `bash` call after it counts as verification.
    fn record(&mut self, name: &str, input: &Value, ok: bool) {
        if !ok {
            return;
        }
        let writes = name == "bash"
            && input["command"]
                .as_str()
                .is_some_and(|c| !extract_bash_writes(c).is_empty());
        if matches!(name, "edit_file" | "create_file") || writes {
            self.edited = true;
            self.verified = false;
        } else if name == "bash" {
            self.verified = true;
        }
    }

    /// True at most once: the first time the turn would end with unverified edits.
    fn should_nudge(&mut self) -> bool {
        let nudge = self.edited && !self.verified && !self.nudged;
        self.nudged |= nudge;
        nudge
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

fn format_duration(secs: f64) -> String {
    if secs >= 60.0 {
        let total = secs.round() as u64;
        format!("{}m {:02}s", total / 60, total % 60)
    } else {
        format!("{secs:.1}s")
    }
}

fn format_turn_footer(
    secs: f64,
    tool_calls: usize,
    usage_summary: &str,
    width: usize,
    color: bool,
) -> String {
    let dur = format_duration(secs);
    let tools = if tool_calls > 0 {
        format!(
            " · {tool_calls} tool{}",
            if tool_calls == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    let text = ui::fit(
        &format!("─ {dur}{tools}{usage_summary}"),
        width.saturating_sub(2).max(16),
    );
    format!("\n  {}\n", term::fg_rgb_if(color, 104, 114, 132, &text))
}

fn format_interrupted_footer(
    secs: f64,
    tool_calls: usize,
    retry_link: &str,
    width: usize,
    color: bool,
) -> String {
    let dur = format_duration(secs);
    let tools = if tool_calls > 0 {
        format!(
            " · {tool_calls} tool{}",
            if tool_calls == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    let meta = format!("· {dur}{tools}");
    let head = if color {
        format!(
            "{} {}",
            term::fg_rgb_if(true, 251, 191, 36, "■ Interrupted"),
            term::fg_rgb_if(
                true,
                104,
                114,
                132,
                &ui::fit(&meta, width.saturating_sub(24).max(8))
            )
        )
    } else {
        ui::fit(
            &format!("■ Interrupted {meta}"),
            width.saturating_sub(2).max(16),
        )
    };
    if retry_link.is_empty() {
        format!("\n  {head}\n")
    } else {
        format!("\n  {head}  {retry_link}\n")
    }
}

fn flush_thinking(thinking: &str) {
    term::set_thinking(None);
    let id = next_card_id();
    let Some((meta, collapsed, expanded)) =
        format_thinking_block(&id, thinking, ui::width(), ui::color())
    else {
        return;
    };
    term::emit_card(&id, "thinking", "Thinking", &meta, "ok", thinking.trim());
    // Thinking starts collapsed by default; Ctrl-O or clicking the card link expands it.
    term::collapsible(id, collapsed, expanded, term::expanded());
}

fn format_thinking_block(
    id: &str,
    thinking: &str,
    width: usize,
    color: bool,
) -> Option<(String, String, String)> {
    let lines: Vec<&str> = thinking.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    let meta = count(lines.len());
    let link_target = format!("xctx://card/{id}");
    let wrap_link = |label: String| {
        if term::in_xctx() {
            term::action_link(&link_target, &label)
        } else {
            label
        }
    };
    let expanded_label = if color {
        format!(
            "{} {} {}",
            term::fg_rgb_if(true, 108, 118, 138, "▾"),
            term::fg_rgb_if(true, 156, 163, 176, "Thinking"),
            term::fg_rgb_if(true, 104, 114, 132, &format!("· {meta}")),
        )
    } else {
        format!("▾ Thinking · {meta}")
    };
    let expanded_header = format!("  {}\n", wrap_link(expanded_label));

    let body_w = width.saturating_sub(6).max(16);
    let rail = if color {
        term::fg_rgb_if(true, 52, 58, 72, "│")
    } else {
        "|".to_owned()
    };
    let mut body = String::new();
    for line in &lines {
        for wrapped in term::wrap_plain(&sanitize(line), body_w) {
            let styled = if color {
                term::fg_rgb_if(true, 132, 142, 162, &wrapped)
            } else {
                wrapped
            };
            body.push_str(&format!("  {rail} {styled}\n"));
        }
    }

    let prefix_w = ui::display_width(&format!("▸ Thinking · {meta}"));
    let preview_budget = width.saturating_sub(prefix_w + 6);
    let preview = if preview_budget >= 8 {
        format!(" · {}", ui::fit(sanitize(lines[0]).trim(), preview_budget))
    } else {
        String::new()
    };
    let collapsed_label = if color {
        format!(
            "{} {} {}{}",
            term::fg_rgb_if(true, 108, 118, 138, "▸"),
            term::fg_rgb_if(true, 156, 163, 176, "Thinking"),
            term::fg_rgb_if(true, 104, 114, 132, &format!("· {meta}")),
            term::fg_rgb_if(true, 104, 114, 132, &preview),
        )
    } else {
        format!("▸ Thinking · {meta}{preview}")
    };
    let collapsed = format!("  {}\n", wrap_link(collapsed_label));
    Some((meta, collapsed, format!("{expanded_header}{body}")))
}

fn agent_action(input: &Value) -> &str {
    input["action"]
        .as_str()
        .unwrap_or(if input["id"].is_string() {
            "report"
        } else {
            "list"
        })
}

fn resolve_agent_name(
    id: &str,
    outcome: Option<&Result<String>>,
    snapshot: &[Value],
) -> Option<String> {
    if let Some(Ok(text)) = outcome {
        if let Ok(val) = serde_json::from_str::<Value>(text)
            && let Some(name) = val["name"].as_str().filter(|s| !s.is_empty())
        {
            return Some(name.to_owned());
        }
        if let Some(rest) = text.trim().strip_prefix("Finished @")
            && let Some(name) = rest.split_whitespace().next().filter(|s| !s.is_empty())
        {
            return Some(name.to_owned());
        }
    }
    snapshot
        .iter()
        .find(|row| row["id"].as_str() == Some(id))
        .and_then(|row| row["name"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn agent_target_label(
    id: Option<&str>,
    outcome: Option<&Result<String>>,
    snapshot: &[Value],
) -> String {
    let Some(id) = id.filter(|s| !s.is_empty()) else {
        return "agent".to_owned();
    };
    if let Some(name) = resolve_agent_name(id, outcome, snapshot) {
        format!("@{name}")
    } else {
        // Never dump a full 36-char UUID into the transcript.
        format!("#{}", &id[..id.len().min(6)])
    }
}

fn busy_tool_label(name: &str, input: &Value, snapshot: &[Value]) -> String {
    match name {
        "agents" => {
            let action = agent_action(input);
            let target = agent_target_label(input["id"].as_str(), None, snapshot);
            match action {
                "list" => "Checking agents".to_owned(),
                "wait" => format!("Waiting on {target}"),
                "report" => format!("Reading {target} report"),
                "review" => format!("Reviewing {target} changes"),
                "apply" => format!("Applying {target} edits"),
                "finish" => format!("Finishing {target}"),
                other => format!("Agents {other} {target}"),
            }
        }
        "spawn" => {
            let kind = if input["coding"].as_bool().unwrap_or(false) {
                "coding agent"
            } else {
                "agent"
            };
            let task = ui::fit(
                input["task"]
                    .as_str()
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or(""),
                32,
            );
            if task.is_empty() {
                format!("Starting {kind}")
            } else {
                format!("Starting {kind} · {task}")
            }
        }
        _ => {
            let shown = tools::find(name)
                .and_then(|tool| input[tool.shown].as_str())
                .unwrap_or("");
            format!(
                "Running {} {}",
                label(name).to_lowercase(),
                ui::fit(shown.lines().next().unwrap_or(""), 40)
            )
        }
    }
}

fn tool_display_arg(
    name: &str,
    input: &Value,
    outcome: &Result<String>,
    snapshot: &[Value],
) -> String {
    match name {
        "agents" => {
            let action = agent_action(input);
            if action == "list" {
                return "list".to_owned();
            }
            let target = agent_target_label(input["id"].as_str(), Some(outcome), snapshot);
            match action {
                "apply" => match input["files"].as_str().filter(|s| !s.is_empty()) {
                    Some(files) => format!("apply {target} ({files})"),
                    None => format!("apply {target}"),
                },
                other => format!("{other} {target}"),
            }
        }
        "spawn" => {
            let task = sanitize(
                input["task"]
                    .as_str()
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or(""),
            );
            if input["coding"].as_bool().unwrap_or(false) {
                format!("[code] {task}")
            } else {
                task
            }
        }
        _ => {
            let raw = match tools::find(name) {
                Some(tool) => input[tool.shown].as_str().unwrap_or("").to_owned(),
                None => input.to_string(),
            };
            sanitize(raw.lines().next().unwrap_or(""))
        }
    }
}

fn parse_review_stats(text: &str) -> (usize, usize, usize) {
    let mut files = 0usize;
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("+++ ") || trimmed.starts_with("diff --git ") {
            // Count file headers once (`+++ ` covers unified diffs).
            if trimmed.starts_with("+++ ") {
                files += 1;
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed += 1;
        }
    }
    (files, added, removed)
}

fn extract_spawn_target(text: &str, snapshot: &[Value]) -> Option<String> {
    let trimmed = text.trim();
    if let Some(name) = resolve_agent_name(trimmed, None, snapshot) {
        return Some(format!("@{name}"));
    }
    // Check if any token in the output is a known agent UUID or @name.
    for tok in trimmed.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | ':')) {
        if tok.starts_with('@') && tok.len() > 1 {
            return Some(tok.to_owned());
        }
        if uuid::Uuid::parse_str(tok).is_ok()
            && let Some(name) = resolve_agent_name(tok, None, snapshot)
        {
            return Some(format!("@{name}"));
        }
    }
    None
}

fn emit_tool_row(
    name: &str,
    input: &Value,
    outcome: &Result<String>,
    bash_diffs: &[(String, String, String)],
    snapshot: &[Value],
) {
    let id = next_card_id();
    let first_arg = tool_display_arg(name, input, outcome, snapshot);
    let card_status = if outcome.is_err() { "err" } else { "ok" };
    let card_body = format_card_body(name, input, outcome, snapshot);
    term::emit_card(
        &id,
        "tool",
        label(name),
        &first_arg,
        card_status,
        &card_body,
    );

    let (collapsed, expanded, open) = format_tool_row(
        &id,
        name,
        input,
        outcome,
        bash_diffs,
        snapshot,
        ui::width(),
        ui::color(),
        term::in_xctx(),
        term::expanded(),
    );
    term::collapsible(id, collapsed, expanded, open);
}

fn format_card_body(
    name: &str,
    input: &Value,
    outcome: &Result<String>,
    snapshot: &[Value],
) -> String {
    if name == "edit_file" {
        let old = input["old"].as_str().unwrap_or("");
        let new = input["new"].as_str().unwrap_or("");
        let mut diff_text = changed_lines(old, new)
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
        return diff_text;
    }
    if name == "agents" {
        return match outcome {
            Ok(text) => summarize_agents_plain_body(input, text, snapshot),
            Err(err) => format!("{err:#}"),
        };
    }
    match outcome {
        Ok(text) => text.clone(),
        Err(err) => format!("{err:#}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn format_tool_row(
    id: &str,
    name: &str,
    input: &Value,
    outcome: &Result<String>,
    bash_diffs: &[(String, String, String)],
    snapshot: &[Value],
    width: usize,
    color: bool,
    in_xctx: bool,
    global_expanded: bool,
) -> (String, String, bool) {
    let link_target = format!("xctx://card/{id}");
    let arg = |key: &str| input[key].as_str().unwrap_or("");
    let first_arg = tool_display_arg(name, input, outcome, snapshot);

    let (mut summary_plain, mut summary_styled) =
        short_summary_pair(name, input, outcome, snapshot, color);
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
        let diff_plain = format!("+{added} -{removed}");
        summary_plain = format!("{diff_plain} {summary_plain}");
        summary_styled = if color {
            format!(
                "{} {} {summary_styled}",
                term::fg_rgb_if(true, 74, 222, 128, &format!("+{added}")),
                term::fg_rgb_if(true, 248, 113, 113, &format!("-{removed}")),
            )
        } else {
            summary_plain.clone()
        };
    }

    let is_path = name == "edit_file" && !first_arg.is_empty();
    let is_err = outcome.is_err();
    let wrap_link = |text: String| {
        if in_xctx {
            term::action_link(&link_target, &text)
        } else {
            text
        }
    };

    let build_header = |chevron: &str| {
        // Reserve space for `  ` + chevron(1) + ` ` + label(6) + ` ` + summary + ` `
        let summary_w = ui::display_width(&summary_plain);
        let arg_cols = width.saturating_sub(13 + summary_w).max(10);
        let fitted_arg = ui::fit(&first_arg, arg_cols);

        let chevron_styled = if color {
            let rgb = if is_err {
                (248, 113, 113)
            } else {
                (46, 168, 255)
            };
            term::fg_rgb_if(true, rgb.0, rgb.1, rgb.2, chevron)
        } else {
            chevron.to_owned()
        };
        let label_padded = ui::pad(label(name), 6);
        let label_styled = if color {
            format!("\x1b[1;38;2;226;232;240m{label_padded}\x1b[0m")
        } else {
            label_padded
        };
        let arg_styled = if color {
            term::fg_rgb_if(true, 164, 174, 192, &fitted_arg)
        } else {
            fitted_arg.clone()
        };
        let arg_part = if is_path && in_xctx {
            let underlined = if color {
                format!("\x1b[4m{arg_styled}\x1b[24m")
            } else {
                arg_styled
            };
            term::file_link(&first_arg, &underlined)
        } else {
            wrap_link(arg_styled)
        };

        let left = wrap_link(format!("{chevron_styled} {label_styled}"));
        let right = wrap_link(summary_styled.clone());
        if fitted_arg.is_empty() {
            format!("  {left} {right}\n")
        } else {
            format!("  {left} {arg_part} {right}\n")
        }
    };

    let expanded_header = build_header("▾");
    let collapsed = build_header("▸");

    let mut expanded_body = String::new();
    let rail = if color {
        term::fg_rgb_if(true, 52, 58, 72, "│")
    } else {
        "|".to_owned()
    };
    if name == "edit_file" {
        expanded_body.push_str(&diff_preview_with(arg("old"), arg("new"), width, color));
    } else if !bash_diffs.is_empty() {
        for (path, before, after) in bash_diffs {
            let shown_path = if color {
                term::fg_rgb_if(true, 164, 174, 192, path)
            } else {
                path.clone()
            };
            let path_part = if in_xctx {
                term::file_link(path, &shown_path)
            } else {
                shown_path
            };
            expanded_body.push_str(&format!("  {rail} {path_part}\n"));
            expanded_body.push_str(&diff_preview_with(before, after, width, color));
        }
    }
    expanded_body.push_str(&summarize_with(
        name, input, outcome, snapshot, width, color,
    ));

    // Auto-open errors and diffs so failures and edits are immediately legible; other tools start compact.
    let open = is_err || name == "edit_file" || !bash_diffs.is_empty() || global_expanded;
    (collapsed, format!("{expanded_header}{expanded_body}"), open)
}

/// Extract file paths written via heredoc redirections in a `bash` command
/// (e.g. `cat <<'EOF' > /tmp/a.rs`, `cat > path <<EOF`, `tee path <<'EOF'`).
pub(crate) fn extract_bash_writes(cmd: &str) -> Vec<String> {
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

fn short_summary_pair(
    name: &str,
    input: &Value,
    outcome: &Result<String>,
    snapshot: &[Value],
    color: bool,
) -> (String, String) {
    let dim_s = |s: &str| term::fg_rgb_if(color, 114, 124, 144, s);
    let green_s = |s: &str| term::fg_rgb_if(color, 74, 222, 128, s);
    let red_s = |s: &str| term::fg_rgb_if(color, 248, 113, 113, s);
    let yellow_s = |s: &str| term::fg_rgb_if(color, 251, 191, 36, s);
    let blue_s = |s: &str| term::fg_rgb_if(color, 46, 168, 255, s);

    match outcome {
        Err(error) => {
            let msg = format!("{error:#}");
            let first = sanitize(msg.lines().next().unwrap_or("error"));
            let plain = format!("· {}", ui::fit(&first, 32));
            let styled = red_s(&plain);
            (plain, styled)
        }
        Ok(_) if name == "edit_file" => {
            let diff = changed_lines(
                input["old"].as_str().unwrap_or(""),
                input["new"].as_str().unwrap_or(""),
            );
            let added = diff.iter().filter(|(s, _)| *s == '+').count();
            let removed = diff.iter().filter(|(s, _)| *s == '-').count();
            let plain = format!("+{added} -{removed}");
            let styled = format!(
                "{} {}",
                green_s(&format!("+{added}")),
                red_s(&format!("-{removed}"))
            );
            (plain, styled)
        }
        Ok(text) if name == "agents" => summarize_agents_short(
            input, text, color, &dim_s, &green_s, &red_s, &yellow_s, &blue_s,
        ),
        Ok(text) if name == "spawn" => {
            let plain = match extract_spawn_target(text, snapshot) {
                Some(target) => format!("· started {target}"),
                None => "· started".to_owned(),
            };
            let styled = green_s(&plain);
            (plain, styled)
        }
        Ok(text) if name == "bash" => {
            let (body, status) = bash_status(text);
            let lines = body.lines().filter(|l| !l.trim().is_empty()).count();
            let plain = format!("· {status} · {}", count(lines));
            let status_styled = if status == "exit 0" {
                green_s(&status)
            } else {
                red_s(&status)
            };
            let styled = format!(
                "{} {status_styled} {}",
                dim_s("·"),
                dim_s(&format!("· {}", count(lines)))
            );
            (plain, styled)
        }
        Ok(text) => {
            let plain = format!("· {}", count(text.lines().count()));
            let styled = dim_s(&plain);
            (plain, styled)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn summarize_agents_short(
    input: &Value,
    text: &str,
    color: bool,
    dim_s: &dyn Fn(&str) -> String,
    green_s: &dyn Fn(&str) -> String,
    red_s: &dyn Fn(&str) -> String,
    yellow_s: &dyn Fn(&str) -> String,
    blue_s: &dyn Fn(&str) -> String,
) -> (String, String) {
    match agent_action(input) {
        "list" => {
            if let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(text) {
                if rows.is_empty() {
                    let p = "· no agents".to_owned();
                    return (p.clone(), dim_s(&p));
                }
                let mut running = 0usize;
                let mut needs = 0usize;
                let mut done = 0usize;
                let mut failed = 0usize;
                for row in &rows {
                    match row["state"].as_str().unwrap_or("") {
                        "running" => running += 1,
                        "needs-you" => needs += 1,
                        "done" => done += 1,
                        "failed" => failed += 1,
                        _ => {}
                    }
                }
                let mut bits = Vec::new();
                if running > 0 {
                    bits.push(format!("{running} running"));
                }
                if needs > 0 {
                    bits.push(format!("{needs} needs-you"));
                }
                if done > 0 {
                    bits.push(format!("{done} done"));
                }
                if failed > 0 {
                    bits.push(format!("{failed} failed"));
                }
                let n = rows.len();
                let noun = if n == 1 { "agent" } else { "agents" };
                let p = if bits.is_empty() {
                    format!("· {n} {noun}")
                } else {
                    format!("· {n} {noun} ({})", bits.join(", "))
                };
                return (p.clone(), dim_s(&p));
            }
            let p = format!("· {}", count(text.lines().count()));
            (p.clone(), dim_s(&p))
        }
        "wait" | "report" => {
            if let Ok(val) = serde_json::from_str::<Value>(text) {
                let state = val["state"].as_str().unwrap_or("unknown");
                let coding = val["coding"].as_bool().unwrap_or(false);
                let report_lines = val["report"]
                    .as_str()
                    .map(|r| r.lines().filter(|l| !l.trim().is_empty()).count())
                    .unwrap_or(0);
                let mut suffix = String::new();
                if coding {
                    suffix.push_str(" · code");
                }
                if report_lines > 0 {
                    suffix.push_str(&format!(" · {}", count(report_lines)));
                }
                let plain = format!("· {state}{suffix}");
                let state_styled = match state {
                    "done" => green_s(state),
                    "running" => blue_s(state),
                    "needs-you" => yellow_s(state),
                    "failed" => red_s(state),
                    _ => dim_s(state),
                };
                let styled = format!("{} {state_styled}{}", dim_s("·"), dim_s(&suffix));
                return (plain, styled);
            }
            let p = format!("· {}", count(text.lines().count()));
            (p.clone(), dim_s(&p))
        }
        "review" => {
            if text.trim().eq_ignore_ascii_case("No pending changes") {
                let p = "· no changes".to_owned();
                return (p.clone(), dim_s(&p));
            }
            let (files, added, removed) = parse_review_stats(text);
            if files > 0 || added > 0 || removed > 0 {
                let file_part = if files > 0 {
                    format!("{files} file{} ", if files == 1 { "" } else { "s" })
                } else {
                    String::new()
                };
                let plain = format!("· {file_part}+{added} -{removed}");
                let styled = if color {
                    format!(
                        "{} {}{} {}",
                        dim_s("·"),
                        dim_s(&file_part),
                        green_s(&format!("+{added}")),
                        red_s(&format!("-{removed}"))
                    )
                } else {
                    plain.clone()
                };
                return (plain, styled);
            }
            let p = "· patch ready".to_owned();
            (p.clone(), dim_s(&p))
        }
        "apply" => {
            let first = sanitize(text.lines().next().unwrap_or("applied"));
            let short = first.split('.').next().unwrap_or(&first).trim();
            let plain = format!("· {}", ui::fit(short, 28));
            let styled = green_s(&plain);
            (plain, styled)
        }
        "finish" => {
            let plain = "· retired".to_owned();
            let styled = green_s(&plain);
            (plain, styled)
        }
        _ => {
            let p = format!("· {}", count(text.lines().count()));
            (p.clone(), dim_s(&p))
        }
    }
}

/// Human-readable plain text body for `agents` tool cards (no raw JSON / UUIDs).
fn summarize_agents_plain_body(input: &Value, text: &str, _snapshot: &[Value]) -> String {
    match agent_action(input) {
        "list" => {
            if let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(text) {
                if rows.is_empty() {
                    return "No active agents.".to_owned();
                }
                return rows
                    .iter()
                    .map(|row| {
                        let name = sanitize(row["name"].as_str().unwrap_or("agent"));
                        let state = sanitize(row["state"].as_str().unwrap_or("unknown"));
                        let tag = if row["coding"].as_bool().unwrap_or(false) {
                            " [code]"
                        } else {
                            ""
                        };
                        let cost = row["cost"].as_f64().unwrap_or(0.0);
                        let cost_s = if cost > 0.0 {
                            format!(" · {}", models::money(cost))
                        } else {
                            String::new()
                        };
                        let task = sanitize(row["task"].as_str().unwrap_or("")).replace('\n', " ");
                        format!("@{name}{tag} · {state}{cost_s} · {task}")
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            text.to_owned()
        }
        "wait" | "report" => {
            if let Ok(val) = serde_json::from_str::<Value>(text) {
                let name = sanitize(val["name"].as_str().unwrap_or("agent"));
                let state = sanitize(val["state"].as_str().unwrap_or("unknown"));
                let coding = if val["coding"].as_bool().unwrap_or(false) {
                    " [code]"
                } else {
                    ""
                };
                match val["report"].as_str().filter(|r| !r.trim().is_empty()) {
                    Some(report) => format!("@{name}{coding} · {state}\n\n{report}"),
                    None => format!("@{name}{coding} · {state} (no report yet)"),
                }
            } else {
                text.to_owned()
            }
        }
        _ => text.to_owned(),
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

#[cfg(test)]
fn diff_preview(old: &str, new: &str) -> String {
    diff_preview_with(old, new, ui::width(), ui::color())
}

fn diff_preview_with(old: &str, new: &str, total_width: usize, color: bool) -> String {
    let width = total_width.saturating_sub(10).max(16);
    let rail = if color {
        term::fg_rgb_if(true, 52, 58, 72, "│")
    } else {
        "|".to_owned()
    };
    let lines: Vec<String> = changed_lines(old, new)
        .into_iter()
        .map(|(sign, line)| {
            let text = format!("{sign} {}", ui::fit(&sanitize(line), width));
            if !color {
                text
            } else if sign == '-' {
                term::fg_rgb_if(true, 248, 113, 113, &text)
            } else {
                term::fg_rgb_if(true, 74, 222, 128, &text)
            }
        })
        .collect();
    let mut out: String = lines
        .iter()
        .take(PREVIEW_LINES)
        .map(|line| format!("  {rail} {line}\n"))
        .collect();
    if lines.len() > PREVIEW_LINES {
        let hidden = lines.len() - PREVIEW_LINES;
        let more = format!("… {hidden} more lines");
        out.push_str(&format!(
            "  {rail} {}\n",
            term::fg_rgb_if(color, 114, 124, 144, &more)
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

/// Expanded tool body: clean rail with multi-line errors, agent summaries, diffs, or command output.
fn summarize_with(
    name: &str,
    input: &Value,
    outcome: &Result<String>,
    snapshot: &[Value],
    total_width: usize,
    color: bool,
) -> String {
    let width = total_width.saturating_sub(8).max(16);
    let rail = if color {
        term::fg_rgb_if(true, 52, 58, 72, "│")
    } else {
        "|".to_owned()
    };
    let err_rail = if color {
        term::fg_rgb_if(true, 248, 113, 113, "│")
    } else {
        "!".to_owned()
    };
    let text = match outcome {
        Err(error) => {
            let message = format!("{error:#}");
            let lines: Vec<&str> = message.lines().filter(|l| !l.trim().is_empty()).collect();
            if lines.is_empty() {
                return format!(
                    "  {err_rail} {}\n",
                    term::fg_rgb_if(color, 248, 113, 113, "error")
                );
            }
            let mut out = String::new();
            for line in lines.iter().take(PREVIEW_LINES) {
                let fitted = ui::fit(&sanitize(line), width);
                out.push_str(&format!(
                    "  {err_rail} {}\n",
                    term::fg_rgb_if(color, 248, 113, 113, &fitted)
                ));
            }
            if lines.len() > PREVIEW_LINES {
                let more = format!("… {} more", count(lines.len() - PREVIEW_LINES));
                out.push_str(&format!(
                    "  {err_rail} {}\n",
                    term::fg_rgb_if(color, 114, 124, 144, &more)
                ));
            }
            return out;
        }
        Ok(text) => text,
    };

    if name == "agents" {
        return summarize_agents_body(input, text, snapshot, width, color, &rail);
    }

    if name == "spawn" {
        let line = match extract_spawn_target(text, snapshot) {
            Some(target) => format!("Started {target}"),
            None => "Agent started".to_owned(),
        };
        return format!(
            "  {rail} {}\n",
            term::fg_rgb_if(color, 132, 142, 162, &ui::fit(&line, width))
        );
    }

    if name != "bash" {
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.is_empty() {
            return format!(
                "  {rail} {}\n",
                term::fg_rgb_if(color, 114, 124, 144, "no output")
            );
        }
        let mut out = String::new();
        for line in lines.iter().take(PREVIEW_LINES) {
            out.push_str(&format!(
                "  {rail} {}\n",
                term::fg_rgb_if(color, 132, 142, 162, &ui::fit(&sanitize(line), width))
            ));
        }
        if lines.len() > PREVIEW_LINES {
            let more = format!("… {} more", count(lines.len() - PREVIEW_LINES));
            out.push_str(&format!(
                "  {rail} {}\n",
                term::fg_rgb_if(color, 114, 124, 144, &more)
            ));
        }
        return out;
    }

    let (body, status) = bash_status(text);
    let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
    let status_styled = if status == "exit 0" {
        term::fg_rgb_if(color, 74, 222, 128, &status)
    } else {
        term::fg_rgb_if(color, 248, 113, 113, &status)
    };
    let mut out = format!(
        "  {rail} {status_styled} {}\n",
        term::fg_rgb_if(color, 114, 124, 144, &format!("· {}", count(lines.len())))
    );
    let tail_max = PREVIEW_LINES / 2;
    let start = lines.len().saturating_sub(tail_max);
    if start > 0 {
        let skipped = format!("… {start} earlier lines");
        out.push_str(&format!(
            "  {rail} {}\n",
            term::fg_rgb_if(color, 104, 114, 132, &skipped)
        ));
    }
    for line in &lines[start..] {
        out.push_str(&format!(
            "  {rail} {}\n",
            term::fg_rgb_if(color, 132, 142, 162, &ui::fit(&sanitize(line), width))
        ));
    }
    out
}

fn summarize_agents_body(
    input: &Value,
    text: &str,
    snapshot: &[Value],
    width: usize,
    color: bool,
    rail: &str,
) -> String {
    match agent_action(input) {
        "list" => {
            let plain = summarize_agents_plain_body(input, text, snapshot);
            let mut out = String::new();
            for line in plain.lines().take(PREVIEW_LINES) {
                out.push_str(&format!(
                    "  {rail} {}\n",
                    term::fg_rgb_if(color, 148, 158, 178, &ui::fit(line, width))
                ));
            }
            out
        }
        "wait" | "report" => {
            if let Ok(val) = serde_json::from_str::<Value>(text) {
                let name = sanitize(val["name"].as_str().unwrap_or("agent"));
                let state = sanitize(val["state"].as_str().unwrap_or("unknown"));
                let coding = if val["coding"].as_bool().unwrap_or(false) {
                    " [code]"
                } else {
                    ""
                };
                if let Some(report) = val["report"].as_str().filter(|r| !r.trim().is_empty()) {
                    let lines: Vec<&str> =
                        report.lines().filter(|l| !l.trim().is_empty()).collect();
                    let mut out = String::new();
                    for line in lines.iter().take(PREVIEW_LINES) {
                        out.push_str(&format!(
                            "  {rail} {}\n",
                            term::fg_rgb_if(color, 148, 158, 178, &ui::fit(&sanitize(line), width))
                        ));
                    }
                    if lines.len() > PREVIEW_LINES {
                        let more = format!("… {} more", count(lines.len() - PREVIEW_LINES));
                        out.push_str(&format!(
                            "  {rail} {}\n",
                            term::fg_rgb_if(color, 114, 124, 144, &more)
                        ));
                    }
                    return out;
                }
                let line = format!("@{name}{coding} · {state} (no report yet)");
                return format!(
                    "  {rail} {}\n",
                    term::fg_rgb_if(color, 132, 142, 162, &ui::fit(&line, width))
                );
            }
            format!(
                "  {rail} {}\n",
                term::fg_rgb_if(color, 132, 142, 162, &ui::fit(&sanitize(text), width))
            )
        }
        "review" => {
            if text.trim().eq_ignore_ascii_case("No pending changes") {
                return format!(
                    "  {rail} {}\n",
                    term::fg_rgb_if(color, 114, 124, 144, "no pending changes")
                );
            }
            let diff_lines: Vec<&str> = text
                .lines()
                .filter(|l| {
                    !l.starts_with("review:")
                        && !l.starts_with("Untrusted file changes:")
                        && !l.trim().is_empty()
                })
                .collect();
            let mut out = String::new();
            for line in diff_lines.iter().take(PREVIEW_LINES) {
                let fitted = ui::fit(&sanitize(line), width);
                let styled = if !color {
                    fitted
                } else if line.starts_with('+') && !line.starts_with("+++") {
                    term::fg_rgb_if(true, 74, 222, 128, &fitted)
                } else if line.starts_with('-') && !line.starts_with("---") {
                    term::fg_rgb_if(true, 248, 113, 113, &fitted)
                } else if line.starts_with("@@") {
                    term::fg_rgb_if(true, 103, 210, 232, &fitted)
                } else {
                    term::fg_rgb_if(true, 148, 158, 178, &fitted)
                };
                out.push_str(&format!("  {rail} {styled}\n"));
            }
            if diff_lines.len() > PREVIEW_LINES {
                let more = format!("… {} more lines", diff_lines.len() - PREVIEW_LINES);
                out.push_str(&format!(
                    "  {rail} {}\n",
                    term::fg_rgb_if(color, 114, 124, 144, &more)
                ));
            }
            out
        }
        _ => {
            let line = sanitize(text.lines().next().unwrap_or(text));
            format!(
                "  {rail} {}\n",
                term::fg_rgb_if(color, 148, 158, 178, &ui::fit(&line, width))
            )
        }
    }
}

fn count(lines: usize) -> String {
    format!("{lines} line{}", if lines == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::{
        Phase, RepeatGuard, VerifyGate, bash_status, budget_phase, cancel_remaining, changed_lines,
        diff_preview, extract_bash_writes, read_regular, salvage, sanitize, tool_result,
    };

    #[test]
    fn read_only_batches_run_concurrently_and_keep_input_order() {
        use std::time::{Duration, Instant};
        // Fake tools: later calls finish first; two 150 ms sleeps in parallel take well under 300 ms.
        let started = Instant::now();
        let out = super::run_ordered(2, |i| {
            std::thread::sleep(Duration::from_millis(if i == 0 { 150 } else { 20 }));
            format!("result {i}")
        });
        assert_eq!(out, ["result 0", "result 1"]);
        let started_four = Instant::now();
        let out = super::run_ordered(4, |i| {
            std::thread::sleep(Duration::from_millis(150 - 40 * i as u64));
            i
        });
        assert_eq!(out, [0, 1, 2, 3]);
        assert!(
            started_four.elapsed() < Duration::from_millis(400),
            "ran serially"
        );
        assert!(started.elapsed() < Duration::from_millis(700));
    }

    #[test]
    fn only_all_read_only_replies_are_batched() {
        assert!(super::is_read_only("memory_search") && super::is_read_only("web_search"));
        for name in [
            "bash",
            "edit_file",
            "spawn",
            "agents",
            "ui",
            "browser",
            "task",
            "job",
        ] {
            assert!(!super::is_read_only(name), "{name}");
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let call = |name: &str| json!({ "id": "1", "name": name, "input": {} });
        // Mixed batches and single calls stay on the serial path.
        assert!(
            super::run_read_only_batch(&[call("web_search"), call("bash")], &cancel).is_empty()
        );
        assert!(super::run_read_only_batch(&[call("web_search")], &cancel).is_empty());
        cancel.cancel();
        assert!(
            super::run_read_only_batch(&[call("web_search"), call("web_search")], &cancel)
                .is_empty()
        );
    }

    #[test]
    fn repeat_guard_trips_on_the_third_identical_call_in_a_row() {
        let a = json!({ "path": "x" });
        let mut g = RepeatGuard::default();
        assert!(!g.hit("inspect", &a));
        assert!(!g.hit("inspect", &a));
        assert!(g.hit("inspect", &a));
        // A different call or input resets the count.
        let mut g = RepeatGuard::default();
        assert!(!g.hit("inspect", &a));
        assert!(!g.hit("inspect", &a));
        assert!(!g.hit("inspect", &json!({ "path": "y" })));
        assert!(!g.hit("bash", &a));
        assert!(!g.hit("inspect", &a));
        assert!(!g.hit("inspect", &a));
    }

    #[test]
    fn budget_phases_wrap_up_at_eighty_percent() {
        assert_eq!(budget_phase(0.79, 1.0), Phase::Working);
        assert_eq!(budget_phase(0.8, 1.0), Phase::WrapUp);
        assert_eq!(budget_phase(0.99, 1.0), Phase::WrapUp);
        assert_eq!(budget_phase(1.0, 1.0), Phase::Exhausted);
    }

    #[test]
    fn gate_nudges_once_after_unverified_edits() {
        let edit = json!({ "path": "a.rs" });
        let run = json!({ "command": "cargo test" });
        let write = json!({ "command": "cat > a.rs <<EOF\nx\nEOF" });
        // Nothing edited: never nudge (a read-only or bash-only turn).
        let mut g = VerifyGate::default();
        g.record("bash", &run, true);
        assert!(!g.should_nudge());
        // Edit then finish: nudge once, not twice.
        let mut g = VerifyGate::default();
        g.record("edit_file", &edit, true);
        assert!(g.should_nudge());
        assert!(!g.should_nudge());
        // Edit then a bash run: verified.
        let mut g = VerifyGate::default();
        g.record("edit_file", &edit, true);
        g.record("bash", &run, true);
        assert!(!g.should_nudge());
        // A later edit un-verifies; a bash heredoc write is an edit, not a verification.
        g.record("edit_file", &edit, true);
        assert!(g.should_nudge());
        let mut g = VerifyGate::default();
        g.record("bash", &run, true);
        g.record("bash", &write, true);
        assert!(g.should_nudge());
        // A failed edit changed nothing.
        let mut g = VerifyGate::default();
        g.record("edit_file", &edit, false);
        assert!(!g.should_nudge());
    }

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

    #[test]
    fn agents_tool_summarizes_all_actions_without_raw_json_or_uuids() {
        let uuid = "123e4567-e89b-12d3-a456-426614174000";
        let snap = vec![json!({
            "id": uuid,
            "name": "mint",
            "state": "done",
            "coding": true,
            "cost": 0.015,
            "task": "add parser tests"
        })];

        // list
        let list_out = Ok(serde_json::to_string(&snap).unwrap());
        let (collapsed, expanded, open) = super::format_tool_row(
            "c1",
            "agents",
            &json!({"action": "list"}),
            &list_out,
            &[],
            &snap,
            80,
            false,
            false,
            false,
        );
        assert!(!open);
        assert!(
            collapsed.contains("list") && collapsed.contains("1 agent (1 done)"),
            "{collapsed}"
        );
        assert!(
            expanded.contains("@mint [code]") && expanded.contains("add parser tests"),
            "{expanded}"
        );
        assert!(
            !expanded.contains(uuid) && !expanded.contains("[{"),
            "{expanded}"
        );

        // wait / report
        let report_out = Ok(json!({
            "name": "mint",
            "state": "done",
            "coding": true,
            "report": "Added 3 parser tests.\nAll passing."
        })
        .to_string());
        let (collapsed, expanded, _) = super::format_tool_row(
            "c2",
            "agents",
            &json!({"action": "wait", "id": uuid}),
            &report_out,
            &[],
            &snap,
            80,
            false,
            false,
            false,
        );
        assert!(
            collapsed.contains("wait @mint") && collapsed.contains("done · code · 2 lines"),
            "{collapsed}"
        );
        assert!(!collapsed.contains(uuid), "{collapsed}");
        assert!(
            expanded.contains("Added 3 parser tests.") && !expanded.contains("\"report\""),
            "{expanded}"
        );

        // review
        let review_out = Ok(
            "review: rev-abc\nUntrusted file changes:\n1. src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
                .into(),
        );
        let (collapsed, expanded, _) = super::format_tool_row(
            "c3",
            "agents",
            &json!({"action": "review", "id": uuid}),
            &review_out,
            &[],
            &snap,
            80,
            false,
            false,
            false,
        );
        assert!(
            collapsed.contains("review @mint") && collapsed.contains("1 file +1 -1"),
            "{collapsed}"
        );
        assert!(
            !expanded.contains("review: rev-abc") && expanded.contains("+new"),
            "{expanded}"
        );

        // apply
        let apply_out =
            Ok("Applied 1 file(s) unstaged. Verify in the parent before finishing.".into());
        let (collapsed, _, _) = super::format_tool_row(
            "c4",
            "agents",
            &json!({"action": "apply", "id": uuid, "review": "rev-abc", "files": "1"}),
            &apply_out,
            &[],
            &snap,
            80,
            false,
            false,
            false,
        );
        assert!(
            collapsed.contains("apply @mint (1)")
                && collapsed.contains("Applied 1 file(s) unstaged"),
            "{collapsed}"
        );
        assert!(!collapsed.contains(uuid), "{collapsed}");

        // finish
        let finish_out = Ok("Finished @mint".into());
        let (collapsed, _, _) = super::format_tool_row(
            "c5",
            "agents",
            &json!({"action": "finish", "id": uuid}),
            &finish_out,
            &[],
            &snap,
            80,
            false,
            false,
            false,
        );
        assert!(
            collapsed.contains("finish @mint") && collapsed.contains("retired"),
            "{collapsed}"
        );
        assert!(!collapsed.contains(uuid), "{collapsed}");

        // busy label
        assert_eq!(
            super::busy_tool_label("agents", &json!({"action": "wait", "id": uuid}), &snap),
            "Waiting on @mint"
        );
    }

    #[test]
    fn errors_auto_expand_with_multiline_details_and_preserve_xctx_links() {
        let err: anyhow::Result<String> = Err(anyhow::anyhow!("command failed\nline two detail"));
        let (collapsed, expanded, open) = super::format_tool_row(
            "c9",
            "bash",
            &json!({"command": "cargo test"}),
            &err,
            &[],
            &[],
            60,
            false,
            true,
            false,
        );
        assert!(open, "errors should auto-expand");
        assert!(collapsed.contains("xctx://card/c9"), "{collapsed}");
        assert!(
            expanded.contains("command failed") && expanded.contains("line two detail"),
            "{expanded}"
        );
    }

    #[test]
    fn thinking_block_and_turn_footer_support_plain_fallback_and_narrow_width() {
        let (meta, collapsed, expanded) =
            super::format_thinking_block("c1", "first thought\nsecond thought", 40, false).unwrap();
        assert_eq!(meta, "2 lines");
        assert!(!collapsed.contains("\x1b[") && !expanded.contains("\x1b["));
        assert!(collapsed.contains("▸ Thinking · 2 lines"), "{collapsed}");
        assert!(expanded.contains("| first thought"), "{expanded}");

        let footer = super::format_turn_footer(65.0, 2, " · 1k in", 60, false);
        assert!(!footer.contains("\x1b["));
        assert!(footer.contains("1m 05s · 2 tools · 1k in"), "{footer}");

        let interrupted = super::format_interrupted_footer(4.2, 1, "RETRY", 60, false);
        assert!(
            interrupted.contains("■ Interrupted · 4.2s · 1 tool  RETRY"),
            "{interrupted}"
        );
    }
}
