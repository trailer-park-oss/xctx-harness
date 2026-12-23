//! Conversation compaction: older turns become one model-written summary, recent turns stay
//! verbatim. Pure helpers live here; `Agent::compact` makes the model call.

use serde_json::Value;
use std::path::Path;

/// Turns kept verbatim after a compaction.
pub const KEEP_TURNS: usize = 2;

/// Longest tool result or text block copied into the summary transcript.
const MAX_BLOCK_CHARS: usize = 4_000;

pub const SUMMARY_SYSTEM: &str = "You compact a coding agent's conversation history into a \
summary another instance of the agent continues from. Use exactly these sections, in order, and \
write \"none\" for an empty one:\n\
1. Goal and constraints: what the user wants and every rule or preference they stated.\n\
2. Decisions and why: choices made and the reason for each.\n\
3. Files: one line per path as \"path - what was done\", marked read or edited; include every \
file in the transcript header's recently edited and read lists.\n\
4. Commands and test/check state: commands run, and the latest test/build/check result with \
whether it passed.\n\
5. Open bugs and problems: anything unresolved, failing or suspected.\n\
6. Next step: what to do immediately next.\n\
If the transcript begins with a PREVIOUS SUMMARY (carry forward), update it: keep every detail \
that still holds, fold in what happened since, and do not restate it from scratch or drop detail. \
Files and paths may since have changed or been deleted, so describe what they contained and what \
was done to them rather than quoting them; do not reproduce attachments or images, only describe \
them. Reply with the summary only.";

/// Appended to the system prompt: durable notes that outlive compaction.
pub const PROGRESS_GUIDANCE: &str = "\nLong multi-step tasks: keep goals, status per item (mark \
done only after verifying) and decisions in .harness/progress.md in the project root. Read it at \
the start of a session and after a compaction if it exists.";

/// Added after a compaction summary.
const PROGRESS_NOTE: &str =
    "\n\nIf .harness/progress.md exists in the project root, re-read it before continuing.";

/// Recent files to name to the summarizer, per list (edited, read).
const RECENT_FILES: usize = 15;

fn push_path(list: &mut Vec<String>, path: String) {
    if !list.contains(&path) && list.len() < RECENT_FILES {
        list.push(path);
    }
}

/// Paths a bash command reads with the usual viewers (`cat`, `head`, `tail`, `sed -n`, ...).
/// Heuristic and cheap: only the first word of each pipeline stage, and only path-looking args.
fn bash_reads(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    for stage in cmd.split(['|', ';', '&', '\n']) {
        let mut words = stage.split_whitespace();
        if stage.contains('>') || stage.contains("<<") {
            continue; // a write or heredoc, not a read
        }
        if !matches!(
            words.next(),
            Some("cat" | "head" | "tail" | "less" | "bat" | "nl" | "sed")
        ) {
            continue;
        }
        for w in words {
            let w = w.trim_matches(['\'', '"']);
            let looks_like_path = (w.contains('/') || w.contains('.'))
                && !w.starts_with(['-', '$'])
                && !w.ends_with("/p")
                && !w.contains(['<', '>', '*', '=', ',']);
            if looks_like_path {
                out.push(w.to_owned());
            }
        }
    }
    out
}

/// Files in `messages`, newest first: (edited, read). Edits come from `edit_file` and bash
/// heredoc writes; reads only from bash viewers, since `edit_file` reads are not logged.
pub fn recent_files(messages: &[Value]) -> (Vec<String>, Vec<String>) {
    let (mut edited, mut read) = (Vec::new(), Vec::new());
    for b in messages
        .iter()
        .rev()
        .flat_map(|m| m["content"].as_array().into_iter().flatten().rev())
    {
        if b["type"] != "tool_use" {
            continue;
        }
        match b["name"].as_str() {
            Some("edit_file") => {
                if let Some(path) = b["input"]["path"].as_str() {
                    push_path(&mut edited, path.to_owned());
                }
            }
            Some("bash") => {
                if let Some(cmd) = b["input"]["command"].as_str() {
                    for path in crate::agent::extract_bash_writes(cmd) {
                        push_path(&mut edited, path);
                    }
                    for path in bash_reads(cmd) {
                        push_path(&mut read, path);
                    }
                }
            }
            _ => {}
        }
    }
    read.retain(|p| !edited.contains(p));
    (edited, read)
}

/// Transcript header naming the recent files, or nothing.
pub fn recent_header(messages: &[Value]) -> String {
    let (edited, read) = recent_files(messages);
    let mut out = String::new();
    if !edited.is_empty() {
        out.push_str(&format!(
            "Recently edited files (newest first): {}\n",
            edited.join(", ")
        ));
    }
    if !read.is_empty() {
        out.push_str(&format!(
            "Recently read files (newest first): {}\n",
            read.join(", ")
        ));
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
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

/// A text block for the transcript. An earlier compaction summary is the only record of the
/// work it covers, so it is carried whole (minus the parts `rebuild` re-adds) and never clipped.
fn labelled(role: &str, text: &str) -> String {
    if role == "user" && text.starts_with(SUMMARY_HEADER) {
        format!("PREVIOUS SUMMARY (carry forward):\n{}", summary_body(text))
    } else {
        format!("{role}: {}", clip(text))
    }
}

/// The model-written part of a rebuilt summary message, without the header line, progress
/// notes and verbatim prompts (`rebuild` attaches those again).
fn summary_body(message: &str) -> &str {
    let start = message.find("\n\n").map_or(0, |at| at + 2);
    let end = [PROGRESS_NOTE, PROGRESS_HEADER, VERBATIM_HEADER]
        .iter()
        .filter_map(|marker| message[start..].find(marker))
        .min()
        .map_or(message.len(), |at| start + at);
    &message[start..end]
}

/// Plain-text transcript of `messages` for the summarizer. Images and thinking are dropped.
pub fn transcript(messages: &[Value]) -> String {
    let mut out = String::new();
    for message in messages {
        let role = message["role"].as_str().unwrap_or("?");
        let blocks = match &message["content"] {
            Value::String(text) => vec![labelled(role, text)],
            Value::Array(blocks) => blocks
                .iter()
                .filter_map(|b| match b["type"].as_str() {
                    Some("text") => Some(labelled(role, b["text"].as_str()?)),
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
pub const KEEP_TOOL_STEPS: usize = 6;

/// Masking rewrites old messages and so breaks the provider's prompt cache; it is only worth
/// it when it frees at least this much (about 5k tokens at 4 bytes each).
pub const MIN_MASK_BYTES: usize = 20_000;

/// Prompt tokens above which a turn masks old tool output without summarizing: 70% of the window.
pub fn soft_threshold(context_window: u64) -> u64 {
    context_window / 10 * 7
}

/// Whether the last measured prompt size calls for the cheap masking stage alone: past the soft
/// threshold but not yet at the hard one (which compacts, and masks first anyway).
pub fn should_soft_mask(context_used: u64, context_window: u64, max_tokens: u64) -> bool {
    context_window > 0
        && context_used > soft_threshold(context_window)
        && !should_auto_compact(context_used, context_window, max_tokens)
}

/// Where cleared tool output is kept so the model can read it again.
const CACHE_DIR: &str = ".harness/cache";

/// Saves `text` as `<root>/.harness/cache/<id>.txt` (the directory ignores itself in git) and
/// returns the path relative to `root`, or `None` if it could not be written.
fn spill(root: &Path, id: &str, text: &str) -> Option<String> {
    let name: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    if name.is_empty() {
        return None;
    }
    let dir = root.join(CACHE_DIR);
    std::fs::create_dir_all(&dir).ok()?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(&ignore, "*\n").ok()?;
    }
    std::fs::write(dir.join(format!("{name}.txt")), text).ok()?;
    Some(format!("{CACHE_DIR}/{name}.txt"))
}

/// Stage 1: replaces tool outputs older than the last `keep_steps` tool-result batches with a
/// short placeholder, keeping every `tool_use`/`tool_result` pair. With a `root`, the original
/// text is first written under `<root>/.harness/cache/` and the placeholder names the file.
/// Error results and `edit_file` results are kept, and nothing at all changes unless it frees
/// at least `min_bytes`. Returns bytes cleared.
pub fn mask_old_results(
    messages: &mut [Value],
    keep_steps: usize,
    root: Option<&Path>,
    min_bytes: usize,
) -> usize {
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
                let name = b["name"].as_str().unwrap_or("tool");
                calls.insert(b["id"].to_string(), (name, format!("{name} {arg}")));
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
    // (message, block, original text, call label, tool_use_id)
    let mut targets = Vec::new();
    for &i in &batches[..old] {
        for (j, b) in messages[i]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if b["type"] != "tool_result" || b["is_error"] == true {
                continue;
            }
            let (name, label) = calls
                .get(&b["tool_use_id"].to_string())
                .map_or(("tool", "tool"), |(n, l)| (n, l.as_str()));
            // A result with screenshots keeps only its text, which is where most of the weight was.
            let text = tool_text(&b["content"]);
            if name == "edit_file" || text.starts_with("[output cleared:") {
                continue;
            }
            let id = b["tool_use_id"].as_str().unwrap_or("").to_owned();
            targets.push((i, j, text, label.trim().to_owned(), id));
        }
    }
    let placeholder = |label: &str, len: usize, path: Option<&str>| match path {
        Some(path) => format!("[output cleared: {label}, {len} bytes; full text in {path}]"),
        None => format!("[output cleared: {label}, {len} bytes]"),
    };
    let saved = |len: usize, label: &str| {
        len.saturating_sub(
            placeholder(
                label,
                len,
                Some(&format!("{CACHE_DIR}/{}.txt", "x".repeat(32))),
            )
            .len(),
        )
    };
    if targets
        .iter()
        .map(|t| saved(t.2.len(), &t.3))
        .sum::<usize>()
        < min_bytes.max(1)
    {
        return 0;
    }
    let mut cleared = 0;
    for (i, j, text, label, id) in targets {
        let path = root.and_then(|root| spill(root, &id, &text));
        let new = placeholder(&label, text.len(), path.as_deref());
        cleared += text.len().saturating_sub(new.len());
        messages[i]["content"][j]["content"] = Value::String(new);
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

const PROGRESS_HEADER: &str = "\n\nProject notes, current contents of .harness/progress.md (re-read the file for any later changes):\n";
/// Cap on injected progress notes: about 2k tokens.
const MAX_PROGRESS_BYTES: usize = 8_192;

/// Contents of `<root>/.harness/progress.md`, capped at `MAX_PROGRESS_BYTES`; `None` when the
/// file is missing or blank.
pub fn read_progress(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(".harness/progress.md")).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.len() <= MAX_PROGRESS_BYTES {
        return Some(text.to_owned());
    }
    let mut end = MAX_PROGRESS_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!(
        "{}\n[… truncated; read .harness/progress.md for the rest]",
        &text[..end]
    ))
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
/// `progress` is the current `.harness/progress.md` text, if any; without it the summary only
/// carries a hint to re-read the file.
pub fn rebuild(
    summary: &str,
    prompts: &[String],
    progress: Option<&str>,
    tail: Vec<Value>,
) -> Vec<Value> {
    let mut content =
        format!("[Summary of the earlier conversation, compacted to save context]\n\n{summary}");
    match progress {
        Some(text) => content.push_str(&format!("{PROGRESS_HEADER}{text}")),
        None => content.push_str(PROGRESS_NOTE),
    }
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
    fn recent_files_split_edits_from_reads_newest_first() {
        let call = |name: &str, input: Value| json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "x", "name": name, "input": input }] });
        let messages = vec![
            call("edit_file", json!({ "path": "/a.rs" })),
            call("bash", json!({ "command": "cat > /b.rs <<EOF\nx\nEOF" })),
            call("edit_file", json!({ "path": "/a.rs" })),
            call("memory_search", json!({ "query": "/z" })),
            call(
                "bash",
                json!({ "command": "cat src/lib.rs | head -5 && sed -n '1,40p' src/main.rs; grep -n x /b.rs" }),
            ),
            call(
                "bash",
                json!({ "command": "sed -n '/foo/p' notes.txt; head -3 /a.rs" }),
            ),
        ];
        let (edited, read) = recent_files(&messages);
        assert_eq!(edited, vec!["/a.rs", "/b.rs"]);
        assert_eq!(read, vec!["notes.txt", "src/lib.rs", "src/main.rs"]);
        let header = recent_header(&messages);
        assert!(header.starts_with("Recently edited files (newest first): /a.rs, /b.rs\n"));
        assert!(
            header
                .contains("Recently read files (newest first): notes.txt, src/lib.rs, src/main.rs")
        );
        assert_eq!(recent_header(&[]), "");
        // Up to RECENT_FILES per list.
        let many: Vec<Value> = (0..40)
            .map(|i| call("edit_file", json!({ "path": format!("/f{i}.rs") })))
            .collect();
        assert_eq!(recent_files(&many).0.len(), RECENT_FILES);
        assert_eq!(recent_files(&many).0[0], "/f39.rs");
        assert!(
            rebuild("s", &[], None, Vec::new())[0]["content"]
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
            None,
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
        let second = rebuild("sum2", &prompts, None, Vec::new());
        assert_eq!(user_prompts(&second), prompts);
    }

    #[test]
    fn rebuild_alternates_roles() {
        let messages = history();
        let prompts = user_prompts(&messages[..6]);
        assert_eq!(prompts, vec!["look at this", "run it"]);
        let rebuilt = rebuild("sum", &prompts, None, messages[6..].to_vec());
        assert!(rebuilt[0]["content"].as_str().unwrap().contains("> run it"));
        assert_eq!(rebuilt[0]["role"], "user");
        assert_eq!(rebuilt[1]["role"], "assistant");
        assert_eq!(rebuilt[2]["content"], "next");
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("harness-compact-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn masking_clears_old_outputs_and_keeps_pairs() {
        let mut messages = history();
        messages[4]["content"][0]["content"] = json!("x".repeat(500));
        let cleared = mask_old_results(&mut messages, 1, None, 0);
        assert!(cleared > 400);
        let masked = messages[4]["content"][0]["content"].as_str().unwrap();
        assert_eq!(masked, "[output cleared: bash, 500 bytes]");
        assert_eq!(messages[4]["content"][0]["tool_use_id"], "1");
        assert_eq!(messages[8]["content"][0]["content"], "out");
        // Idempotent; nothing cleared when every step is kept.
        assert_eq!(mask_old_results(&mut messages, 1, None, 0), 0);
        assert_eq!(mask_old_results(&mut history(), 3, None, 0), 0);
    }

    #[test]
    fn masking_spills_original_text_and_names_the_file() {
        let root = scratch("spill");
        let mut messages = history();
        let big = "line of output\n".repeat(100);
        messages[4]["content"][0]["content"] = json!(big.clone());
        let cleared = mask_old_results(&mut messages, 1, Some(&root), 0);
        assert!(cleared > 1000);
        let masked = messages[4]["content"][0]["content"].as_str().unwrap();
        assert!(
            masked.contains("full text in .harness/cache/1.txt"),
            "{masked}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".harness/cache/1.txt")).unwrap(),
            big
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".harness/cache/.gitignore")).unwrap(),
            "*\n"
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn masking_keeps_errors_and_edit_results_and_skips_small_savings() {
        let big = "y".repeat(30_000);
        let mut messages = vec![
            json!({ "role": "user", "content": "go" }),
            json!({ "role": "assistant", "content": [
                { "type": "tool_use", "id": "a", "name": "edit_file", "input": { "path": "/f" } },
                { "type": "tool_use", "id": "b", "name": "bash", "input": { "command": "false" } },
                { "type": "tool_use", "id": "c", "name": "bash", "input": { "command": "ls" } },
            ] }),
            json!({ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "a", "content": big.clone() },
                { "type": "tool_result", "tool_use_id": "b", "content": big.clone(), "is_error": true },
                { "type": "tool_result", "tool_use_id": "c", "content": big.clone() },
            ] }),
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "d", "name": "bash", "input": {} }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "d", "content": "ok" }] }),
        ];
        // Only "c" qualifies: not an edit, not an error, and 30k is above the minimum.
        let cleared = mask_old_results(&mut messages, 1, None, MIN_MASK_BYTES);
        assert!(cleared > 29_000);
        assert_eq!(messages[2]["content"][0]["content"], json!(big));
        assert_eq!(messages[2]["content"][1]["content"], json!(big));
        assert!(
            messages[2]["content"][2]["content"]
                .as_str()
                .unwrap()
                .starts_with("[output cleared: bash ls")
        );
        // A saving below the minimum leaves everything untouched.
        let mut small = history();
        small[4]["content"][0]["content"] = json!("x".repeat(5_000));
        assert_eq!(mask_old_results(&mut small, 1, None, MIN_MASK_BYTES), 0);
        assert_eq!(
            small[4]["content"][0]["content"].as_str().unwrap().len(),
            5_000
        );
    }

    #[test]
    fn soft_threshold_masks_before_the_hard_one_compacts() {
        assert_eq!(soft_threshold(200_000), 140_000);
        assert!(!should_soft_mask(140_000, 200_000, 64_000));
        assert!(should_soft_mask(140_001, 200_000, 64_000));
        // Past the hard threshold (150k) compaction takes over; it masks first itself.
        assert!(should_soft_mask(150_000, 200_000, 64_000));
        assert!(!should_soft_mask(150_001, 200_000, 64_000));
        assert!(!should_soft_mask(10, 0, 0));
    }

    #[test]
    fn previous_summary_is_carried_whole_on_recompaction() {
        let long = format!(
            "{}END-OF-OLD-SUMMARY",
            "detail line that must survive. ".repeat(500)
        );
        assert!(long.len() > MAX_BLOCK_CHARS * 3);
        let prompts = vec!["keep it small".to_owned()];
        let first = rebuild(
            &long,
            &prompts,
            Some("- [ ] item"),
            vec![json!({ "role": "user", "content": "more" })],
        );
        let text = transcript(&first);
        assert!(text.starts_with("PREVIOUS SUMMARY (carry forward):\n"));
        assert!(text.contains("END-OF-OLD-SUMMARY"), "summary was clipped");
        assert!(
            !text.contains("keep it small"),
            "verbatim prompts are re-added by rebuild, not repeated"
        );
        assert!(!text.contains("- [ ] item"));
        // A plain long user message is still clipped.
        let plain =
            transcript(&[json!({ "role": "user", "content": "z".repeat(MAX_BLOCK_CHARS + 50) })]);
        assert!(plain.contains("[… truncated]"));
    }

    #[test]
    fn progress_file_is_injected_capped_and_falls_back_to_the_hint() {
        let root = scratch("progress");
        assert_eq!(read_progress(&root), None);
        std::fs::create_dir_all(root.join(".harness")).unwrap();
        std::fs::write(root.join(".harness/progress.md"), "  \n").unwrap();
        assert_eq!(read_progress(&root), None);
        std::fs::write(
            root.join(".harness/progress.md"),
            "- [x] parser\n- [ ] fixtures",
        )
        .unwrap();
        let notes = read_progress(&root).unwrap();
        let rebuilt = rebuild("sum", &[], Some(&notes), Vec::new());
        let content = rebuilt[0]["content"].as_str().unwrap();
        assert!(content.contains("- [ ] fixtures"));
        assert!(!content.contains("re-read it before continuing"));
        std::fs::write(root.join(".harness/progress.md"), "é".repeat(20_000)).unwrap();
        let capped = read_progress(&root).unwrap();
        assert!(capped.len() < MAX_PROGRESS_BYTES + 100 && capped.contains("truncated"));
        std::fs::remove_dir_all(root).ok();
    }

    /// Compaction probe: facts a conversation must not forget survive the deterministic half of
    /// compaction (masking, header, transcript, rebuild) with no model call. The model-written
    /// summary is stubbed; the README describes the live probe.
    #[test]
    fn probe_fixed_facts_survive_two_compactions() {
        let root = scratch("probe");
        std::fs::create_dir_all(root.join(".harness")).unwrap();
        std::fs::write(
            root.join(".harness/progress.md"),
            "PROGRESS-NOTE: parser done, fixtures pending",
        )
        .unwrap();
        let constraint = "CONSTRAINT: never touch the vendor/ directory";
        let mut messages = vec![json!({ "role": "user", "content": constraint })];
        for i in 0..30 {
            messages.push(json!({ "role": "assistant", "content": [
                { "type": "tool_use", "id": format!("t{i}"), "name": "bash", "input": { "command": format!("cat src/file{i}.rs") } },
            ] }));
            messages.push(json!({ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": format!("t{i}"), "content": "noise ".repeat(2_000) },
            ] }));
        }
        messages.push(json!({ "role": "assistant", "content": [
            { "type": "tool_use", "id": "e", "name": "edit_file", "input": { "path": "src/last_edited.rs" } },
        ] }));
        messages.push(json!({ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "e", "content": "edited" },
        ] }));
        messages.push(json!({ "role": "user", "content": "second request" }));
        messages
            .push(json!({ "role": "assistant", "content": [{ "type": "text", "text": "ok" }] }));
        messages.push(json!({ "role": "user", "content": "latest request" }));

        let cleared = mask_old_results(&mut messages, KEEP_TOOL_STEPS, Some(&root), MIN_MASK_BYTES);
        assert!(cleared > 200_000, "old outputs are cleared");
        assert!(
            root.join(".harness/cache/t0.txt").exists(),
            "and kept on disk"
        );

        let split = split_point(&messages, KEEP_TURNS).expect("older turns to summarize");
        let header = recent_header(&messages[..split]);
        assert!(header.contains("src/last_edited.rs"));
        assert!(header.contains("src/file29.rs"));
        let request = cap(
            format!("{header}{}", transcript(&messages[..split])),
            200_000,
        );
        assert!(request.contains("src/last_edited.rs") && request.contains(constraint));

        let stub =
            "1. Goal and constraints: refactor parser\n3. Files: src/last_edited.rs - edited";
        let progress = read_progress(&root);
        let prompts = user_prompts(&messages[..split]);
        let tail = messages.split_off(split);
        let mut messages = rebuild(stub, &prompts, progress.as_deref(), tail);
        for _ in 0..2 {
            let all = messages[0]["content"].as_str().unwrap();
            assert!(all.contains(constraint), "user constraint survives");
            assert!(
                all.contains("src/last_edited.rs"),
                "last edited path survives"
            );
            assert!(all.contains("PROGRESS-NOTE"), "progress note survives");
            // Next round: the previous summary reaches the summarizer whole.
            assert!(transcript(&messages).contains("PREVIOUS SUMMARY (carry forward)"));
            let prompts = user_prompts(&messages);
            messages = rebuild(stub, &prompts, progress.as_deref(), messages.split_off(2));
        }
        std::fs::remove_dir_all(root).ok();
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
