//! Conversation compaction: older turns become one model-written summary, recent turns stay
//! verbatim. Pure helpers live here; `Agent::compact` makes the model call.

use serde_json::Value;

/// Turns kept verbatim after a compaction.
pub const KEEP_TURNS: usize = 2;

/// Longest tool result or text block copied into the summary transcript.
const MAX_BLOCK_CHARS: usize = 4_000;

pub const SUMMARY_SYSTEM: &str = "You compact a coding agent's conversation history. \
Write a concise summary another instance of the agent can continue from: the user's goals and \
requests, decisions made, work done (commands run, files created or edited and how), current \
state, open problems, and next steps. Files and paths referenced may since have changed or been \
deleted, so describe what they contained and what was done to them rather than quoting them; \
do not reproduce attachments or images, only describe them. Always keep decisions, unresolved \
bugs and open problems, and list the \"Recently touched files\" from the transcript header \
with what was done to each. Reply with the summary only.";

/// Appended to the system prompt: durable notes that outlive compaction.
pub const PROGRESS_GUIDANCE: &str = "\nLong multi-step tasks: keep goals, status per item (mark \
done only after verifying) and decisions in .harness/progress.md in the project root. Read it at \
the start of a session and after a compaction if it exists.";

/// Added after a compaction summary.
const PROGRESS_NOTE: &str =
    "\n\nIf .harness/progress.md exists in the project root, re-read it before continuing.";

/// Recent files to name to the summarizer.
const RECENT_FILES: usize = 5;

/// Up to `RECENT_FILES` paths from `edit_file`/`bash`-written files in `messages`, newest first.
pub fn recent_paths(messages: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for b in messages
        .iter()
        .rev()
        .flat_map(|m| m["content"].as_array().into_iter().flatten().rev())
    {
        if b["type"] != "tool_use" {
            continue;
        }
        let paths: Vec<String> = match b["name"].as_str() {
            Some("edit_file") => b["input"]["path"]
                .as_str()
                .map(str::to_owned)
                .into_iter()
                .collect(),
            Some("bash") => b["input"]["command"]
                .as_str()
                .map(crate::agent::extract_bash_writes)
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        for path in paths {
            if !out.contains(&path) && out.len() < RECENT_FILES {
                out.push(path);
            }
        }
    }
    out
}

/// Transcript header naming the recent files, or nothing.
pub fn recent_header(messages: &[Value]) -> String {
    let paths = recent_paths(messages);
    if paths.is_empty() {
        String::new()
    } else {
        format!(
            "Recently touched files (newest first): {}\n\n",
            paths.join(", ")
        )
    }
}

/// Prompt tokens above which a turn starts with a compaction: the window minus room for one
/// reply (the model's output limit, at least 16k, at most a quarter of the window).
pub fn threshold(context_window: u64, max_tokens: u64) -> u64 {
    let reserve = max_tokens.min(context_window / 4).max(16_384);
    context_window.saturating_sub(reserve)
}

/// Whether the last measured prompt size calls for compacting before the next turn.
pub fn should_auto_compact(context_used: u64, context_window: u64, max_tokens: u64) -> bool {
    context_window > 0 && context_used > threshold(context_window, max_tokens)
}

/// A turn starts at a user message the user typed (text or images), not a tool-result batch,
/// so cutting there never separates a `tool_use` from its `tool_result`.
fn starts_turn(message: &Value) -> bool {
    message["role"] == "user"
        && match &message["content"] {
            Value::Array(blocks) => !blocks.iter().any(|b| b["type"] == "tool_result"),
            _ => true,
        }
}

/// Index where the verbatim tail starts so it holds the last `keep_turns` turns, or `None`
/// when there is nothing older to summarize.
pub fn split_point(messages: &[Value], keep_turns: usize) -> Option<usize> {
    let starts: Vec<usize> = (0..messages.len())
        .filter(|&i| starts_turn(&messages[i]))
        .collect();
    let keep = keep_turns.max(1);
    if starts.len() <= keep {
        return None;
    }
    let split = starts[starts.len() - keep];
    (split > 0).then_some(split)
}

fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_BLOCK_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(MAX_BLOCK_CHARS).collect();
    format!("{head}\n[… truncated]")
}

/// A tool result's text: the string itself, or the text blocks of one that also carries screenshots.
fn tool_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Plain-text transcript of `messages` for the summarizer. Images and thinking are dropped.
pub fn transcript(messages: &[Value]) -> String {
    let mut out = String::new();
    for message in messages {
        let role = message["role"].as_str().unwrap_or("?");
        let blocks = match &message["content"] {
            Value::String(text) => vec![format!("{role}: {}", clip(text))],
            Value::Array(blocks) => blocks
                .iter()
                .filter_map(|b| match b["type"].as_str() {
                    Some("text") => Some(format!("{role}: {}", clip(b["text"].as_str()?))),
                    Some("image") => Some(format!("{role}: [image omitted]")),
                    Some("tool_use") => Some(format!(
                        "{role} called {}: {}",
                        b["name"].as_str()?,
                        clip(&b["input"].to_string())
                    )),
                    Some("tool_result") => Some(format!(
                        "tool result{}: {}",
                        if b["is_error"] == true {
                            " (error)"
                        } else {
                            ""
                        },
                        clip(&tool_text(&b["content"]))
                    )),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        for block in blocks {
            out.push_str(&block);
            out.push_str("\n\n");
        }
    }
    out
}

/// Keeps the newest part of `transcript` within `context_window / 2` tokens (about 4 chars
/// each), so the summary request itself fits. Cuts at a block boundary and marks the gap.
pub fn cap(transcript: String, context_window: u64) -> String {
    let budget = (context_window / 2).saturating_mul(4) as usize;
    if context_window == 0 || transcript.len() <= budget {
        return transcript;
    }
    let mut start = transcript.len() - budget;
    while !transcript.is_char_boundary(start) {
        start += 1;
    }
    let start = transcript[start..]
        .find("\n\n")
        .map_or(start, |at| start + at + 2);
    format!("[earlier history elided]\n\n{}", &transcript[start..])
}

/// Tool steps (tool-result batches) whose output survives masking.
pub const KEEP_TOOL_STEPS: usize = 3;

/// Stage 1: replaces tool outputs older than the last `keep_steps` tool-result batches with a
/// short placeholder, keeping every `tool_use`/`tool_result` pair. Returns bytes cleared.
pub fn mask_old_results(messages: &mut [Value], keep_steps: usize) -> usize {
    let mut calls = std::collections::HashMap::new();
    for message in messages.iter() {
        for b in message["content"].as_array().into_iter().flatten() {
            if b["type"] == "tool_use" {
                let input = b["input"]
                    .as_object()
                    .and_then(|o| o.values().find_map(Value::as_str))
                    .unwrap_or("");
                let arg: String = input
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(40)
                    .collect();
                calls.insert(
                    b["id"].to_string(),
                    format!("{} {arg}", b["name"].as_str().unwrap_or("tool")),
                );
            }
        }
    }
    let batches: Vec<usize> = (0..messages.len())
        .filter(|&i| {
            messages[i]["content"]
                .as_array()
                .is_some_and(|bs| bs.iter().any(|b| b["type"] == "tool_result"))
        })
        .collect();
    let old = batches.len().saturating_sub(keep_steps);
    let mut cleared = 0;
    for &i in &batches[..old] {
        for b in messages[i]["content"].as_array_mut().into_iter().flatten() {
            if b["type"] != "tool_result" {
                continue;
            }
            // A result with screenshots keeps only its text, which is where most of the weight was.
            let owned = tool_text(&b["content"]);
            let text = owned.as_str();
            if text.starts_with("[output cleared:") {
                continue;
            }
            let call = calls
                .get(&b["tool_use_id"].to_string())
                .map_or("tool", String::as_str);
            let placeholder = format!("[output cleared: {}, {} bytes]", call.trim(), text.len());
            cleared += text.len().saturating_sub(placeholder.len());
            b["content"] = Value::String(placeholder);
        }
    }
    cleared
}

/// Prompts the user typed, verbatim, so constraints survive summarization.
/// A previous summary message contributes the prompts it carried verbatim.
pub fn user_prompts(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| starts_turn(m))
        .filter_map(|m| match &m["content"] {
            Value::String(text) => Some(text.clone()),
            Value::Array(blocks) => {
                let text: Vec<&str> = blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect();
                (!text.is_empty()).then(|| text.join("\n"))
            }
            _ => None,
        })
        .flat_map(|t| {
            if t.starts_with(SUMMARY_HEADER) {
                carried_prompts(&t)
            } else {
                vec![t]
            }
        })
        .filter(|t| !t.trim().is_empty())
        .collect()
}

const SUMMARY_HEADER: &str = "[Summary of the earlier conversation";
const VERBATIM_HEADER: &str = "\n\nMy earlier messages, verbatim (their instructions still apply):";

/// Inverse of the quoting in `rebuild`: every newline inside a quoted prompt is followed by
/// "> ", so "\n\n> " only ever separates prompts.
fn carried_prompts(summary: &str) -> Vec<String> {
    let Some(at) = summary.rfind(VERBATIM_HEADER) else {
        return Vec::new();
    };
    summary[at + VERBATIM_HEADER.len()..]
        .split("\n\n> ")
        .skip(1)
        .map(|quoted| quoted.replace("\n> ", "\n"))
        .collect()
}

/// History after compaction: the summary plus the user's earlier prompts verbatim as a user
/// message, an assistant ack so roles alternate, then the verbatim tail (starts with a user message).
pub fn rebuild(summary: &str, prompts: &[String], tail: Vec<Value>) -> Vec<Value> {
    let mut content = format!(
        "[Summary of the earlier conversation, compacted to save context]\n\n{summary}{PROGRESS_NOTE}"
    );
    if !prompts.is_empty() {
        content.push_str(VERBATIM_HEADER);
        for prompt in prompts {
            content.push_str(&format!("\n\n> {}", prompt.replace('\n', "\n> ")));
        }
    }
    let mut messages = vec![
        serde_json::json!({ "role": "user", "content": content }),
        serde_json::json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "Understood; continuing from that summary." }],
        }),
    ];
    messages.extend(tail);
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn history() -> Vec<Value> {
        vec![
            json!({ "role": "user", "content": [
                { "type": "image", "data": "BASE64DATA", "mime_type": "image/png" },
                { "type": "text", "text": "look at this" },
            ] }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "ok" }] }),
            json!({ "role": "user", "content": "run it" }),
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "1", "name": "bash", "input": {} }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "1", "content": "out" }] }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "done" }] }),
            json!({ "role": "user", "content": "next" }),
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "2", "name": "bash", "input": {} }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "2", "content": "out" }] }),
        ]
    }

    #[test]
    fn split_keeps_recent_turns_and_tool_pairs() {
        let messages = history();
        assert_eq!(split_point(&messages, 1), Some(6));
        assert_eq!(split_point(&messages, 2), Some(2));
        assert_eq!(split_point(&messages, 3), None);
        // The tail never starts with a tool result, and each kept tool_use keeps its result.
        for keep in 1..=2 {
            let tail = &messages[split_point(&messages, keep).unwrap()..];
            assert!(starts_turn(&tail[0]));
        }
    }

    #[test]
    fn recent_paths_come_from_edits_and_bash_newest_first() {
        let call = |name: &str, input: Value| json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "x", "name": name, "input": input }] });
        let messages = vec![
            call("edit_file", json!({ "path": "/a.rs" })),
            call("bash", json!({ "command": "cat > /b.rs <<EOF\nx\nEOF" })),
            call("edit_file", json!({ "path": "/a.rs" })),
            call("memory_search", json!({ "query": "/z" })),
        ];
        assert_eq!(recent_paths(&messages), vec!["/a.rs", "/b.rs"]);
        assert!(recent_header(&messages).starts_with("Recently touched files"));
        assert_eq!(recent_header(&[]), "");
        assert!(
            rebuild("s", &[], Vec::new())[0]["content"]
                .as_str()
                .unwrap()
                .contains("progress.md")
        );
    }

    #[test]
    fn split_needs_an_older_turn() {
        let messages = &history()[6..];
        assert_eq!(split_point(messages, 1), None);
        assert_eq!(split_point(&[], 1), None);
    }

    #[test]
    fn transcript_drops_images() {
        let text = transcript(&history()[..split_point(&history(), 2).unwrap()]);
        assert!(text.contains("look at this"));
        assert!(text.contains("[image omitted]"));
        assert!(!text.contains("BASE64DATA"));
    }

    #[test]
    fn cap_keeps_the_newest_blocks_within_budget() {
        let text = "user: old\n\nuser: middle\n\nuser: new\n\n".to_owned();
        assert_eq!(cap(text.clone(), 0), text);
        assert_eq!(cap(text.clone(), 1000), text);
        let capped = cap(text, 8); // 16 chars
        assert_eq!(capped, "[earlier history elided]\n\nuser: new\n\n");
    }

    #[test]
    fn prompts_survive_repeated_compaction() {
        let messages = history();
        let first = rebuild(
            "sum1",
            &user_prompts(&messages[..6]),
            messages[6..].to_vec(),
        );
        let mut second_history = first;
        second_history
            .push(json!({ "role": "assistant", "content": [{ "type": "text", "text": "ok" }] }));
        second_history
            .push(json!({ "role": "user", "content": "line one\n\n> quoted\nline three" }));
        let prompts = user_prompts(&second_history);
        assert_eq!(
            prompts,
            vec![
                "look at this",
                "run it",
                "next",
                "line one\n\n> quoted\nline three"
            ]
        );
        let second = rebuild("sum2", &prompts, Vec::new());
        assert_eq!(user_prompts(&second), prompts);
    }

    #[test]
    fn rebuild_alternates_roles() {
        let messages = history();
        let prompts = user_prompts(&messages[..6]);
        assert_eq!(prompts, vec!["look at this", "run it"]);
        let rebuilt = rebuild("sum", &prompts, messages[6..].to_vec());
        assert!(rebuilt[0]["content"].as_str().unwrap().contains("> run it"));
        assert_eq!(rebuilt[0]["role"], "user");
        assert_eq!(rebuilt[1]["role"], "assistant");
        assert_eq!(rebuilt[2]["content"], "next");
    }

    #[test]
    fn masking_clears_old_outputs_and_keeps_pairs() {
        let mut messages = history();
        messages[4]["content"][0]["content"] = json!("x".repeat(500));
        let cleared = mask_old_results(&mut messages, 1);
        assert!(cleared > 400);
        let masked = messages[4]["content"][0]["content"].as_str().unwrap();
        assert_eq!(masked, "[output cleared: bash, 500 bytes]");
        assert_eq!(messages[4]["content"][0]["tool_use_id"], "1");
        assert_eq!(messages[8]["content"][0]["content"], "out");
        // Idempotent; nothing cleared when every step is kept.
        assert_eq!(mask_old_results(&mut messages, 1), 0);
        assert_eq!(mask_old_results(&mut history(), 3), 0);
    }

    #[test]
    fn auto_trigger_threshold() {
        // 200k window, 64k output limit: reserve is capped at a quarter of the window.
        assert_eq!(threshold(200_000, 64_000), 150_000);
        // Small output limit: reserve floors at 16k.
        assert_eq!(threshold(128_000, 4_096), 128_000 - 16_384);
        assert!(!should_auto_compact(150_000, 200_000, 64_000));
        assert!(should_auto_compact(150_001, 200_000, 64_000));
        assert!(!should_auto_compact(0, 200_000, 64_000));
        assert!(!should_auto_compact(10, 0, 0));
    }
}
