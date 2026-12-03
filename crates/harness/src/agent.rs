//! The agent loop: call the model, run the tools it asks for, repeat until it answers.

use crate::{llm::Llm, session::SessionLog, tools};
use anyhow::{Result, bail};
use hypo_core::store::Connection;
use serde_json::{Value, json};
use std::io::{self, Write};

/// Upper bound on model calls per user message; stops runaway tool loops.
const MAX_STEPS: usize = 40;

pub struct Agent {
    pub log: SessionLog,
    llm: Llm,
    system: String,
    tools: Vec<Value>,
    messages: Vec<Value>,
    conn: Connection,
    yes: bool,
}

impl Agent {
    pub fn new(llm: Llm, system: String, conn: Connection, yes: bool, log: SessionLog) -> Self {
        Self {
            log,
            llm,
            system,
            tools: tools::definitions(),
            messages: Vec::new(),
            conn,
            yes,
        }
    }

    pub fn turn(&mut self, user: &str) -> Result<()> {
        self.log.append("user", user);
        self.messages
            .push(json!({ "role": "user", "content": user }));
        for _ in 0..MAX_STEPS {
            let mut streamed_text = String::new();
            let mut stdout = io::stdout().lock();
            let reply = self
                .llm
                .complete(&self.system, &self.messages, &self.tools, |delta| {
                    write!(stdout, "{delta}")?;
                    stdout.flush()?;
                    streamed_text.push_str(delta);
                    Ok(())
                });
            if !streamed_text.is_empty() {
                writeln!(stdout)?;
            }
            drop(stdout);
            let reply = reply?;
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
                return Ok(());
            }

            let mut results = Vec::with_capacity(calls.len());
            for call in &calls {
                let name = call["name"].as_str().unwrap_or("");
                eprintln!("→ {name} {}", brief(&call["input"]));
                let outcome = tools::run(&self.conn, self.yes, name, &call["input"]);
                results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call["id"],
                    "content": match &outcome { Ok(text) => text.clone(), Err(error) => format!("{error:#}") },
                    "is_error": outcome.is_err(),
                }));
            }
            self.messages
                .push(json!({ "role": "user", "content": results }));
        }
        bail!("stopped after {MAX_STEPS} model calls without a final answer")
    }
}

fn brief(input: &Value) -> String {
    let text = input.to_string();
    match text.char_indices().nth(120) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}
