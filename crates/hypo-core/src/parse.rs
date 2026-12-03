//! Transcript parsers. Port of `parse_file` in `hypomnema.py`, plus the
//! `Harness` source (this repo's own session logs).

use crate::{expand_home, record::Record, store};
use chrono::{DateTime, Days, Local, NaiveDate, NaiveDateTime, TimeZone};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::Path,
    sync::LazyLock,
};

const MAX_TEXT_CHARS: usize = 4_000;

static SESSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap()
});
static CURSOR_TIMESTAMP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<timestamp>(.*?)</timestamp>").unwrap());
static CURSOR_NOISE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<timestamp>.*?</timestamp>|</?user_query>").unwrap());

/// (source name, glob pattern). Names are stored in the database, keep them stable.
pub fn sources() -> Vec<(&'static str, String)> {
    let copilot = std::env::var("COPILOT_HOME").unwrap_or_else(|_| "~/.copilot".into());
    vec![
        ("Cursor", "~/.cursor/projects/**/agent-transcripts/**/*.jsonl".into()),
        ("Claude", "~/.claude/projects/**/*.jsonl".into()),
        (
            "Claude UI",
            "~/Library/Application Support/Claude/local-agent-mode-sessions/**/.claude/projects/**/*.jsonl".into(),
        ),
        ("Codex", "~/.codex/sessions/**/*.jsonl".into()),
        ("Copilot", format!("{copilot}/session-state/**/events.jsonl")),
        ("Harness", format!("{}/harness-sessions/*.jsonl", store::data_dir().display())),
    ]
}

/// Parse every known transcript with activity on or after `min_day`.
pub fn collect(min_day: NaiveDate) -> Vec<Record> {
    // A file's mtime is never older than its newest message, so older files can be skipped unread.
    let stale_before = min_day - Days::new(1);
    let mut records = Vec::new();
    for (source, pattern) in sources() {
        let pattern = expand_home(&pattern);
        let Ok(paths) = glob::glob(&pattern.to_string_lossy()) else {
            continue;
        };
        for path in paths.flatten() {
            if path.to_string_lossy().contains("hypomnema-summary") {
                continue;
            }
            if file_day(&path).is_some_and(|day| day < stale_before) {
                continue;
            }
            records.extend(parse_file(source, &path, min_day));
        }
    }
    records
}

pub fn parse_file(source: &str, path: &Path, min_day: NaiveDate) -> Vec<Record> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut session = session_from_path(path);
    // A Codex rollout can embed `session_meta` of the session it was forked from; only trust our own.
    let mut own_session = session.clone();
    let mut session_project = String::new();
    // Old Cursor turns carry no timestamp; the file mtime is the only fallback.
    let mut cursor_day = if source == "Cursor" {
        file_day(path)
    } else {
        None
    };
    let mut resolved: HashMap<String, String> = HashMap::new();
    let recent = |day: Option<NaiveDate>| day.filter(|day| *day >= min_day);
    let mut line = Vec::new();

    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(data) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let mut role = pick(&[
            data.get("role"),
            data.pointer("/message/role"),
            data.pointer("/payload/role"),
        ]);
        let day: NaiveDate;
        let mut text: String;

        match source {
            "Cursor" => {
                let content = data.pointer("/message/content");
                cursor_day = cursor_timestamp_day(content).or(cursor_day);
                let Some(d) = recent(cursor_day) else {
                    continue;
                };
                day = d;
                let raw = text_content(content);
                text = CURSOR_NOISE.replace_all(raw.trim(), "").trim().to_string();
            }
            "Claude" | "Claude UI" => {
                if session.is_empty() {
                    session = str_field(&data, "sessionId").to_string();
                }
                let Some(d) = recent(timestamp_day(data.get("timestamp"))) else {
                    continue;
                };
                if !matches!(str_field(&data, "type"), "user" | "assistant") {
                    continue;
                }
                day = d;
                text = text_content(data.pointer("/message/content"))
                    .trim()
                    .to_string();
            }
            "Codex" => {
                let payload = &data["payload"];
                if str_field(&data, "type") == "session_meta" {
                    let meta_id = str_field(payload, "id");
                    if own_session.is_empty() || meta_id == own_session {
                        if let Some(cwd) = payload["cwd"].as_str().filter(|c| !c.is_empty()) {
                            session_project = cwd.to_string();
                        }
                        if !meta_id.is_empty() {
                            session = meta_id.to_string();
                        }
                        own_session = session.clone();
                    }
                    continue;
                }
                let kind = str_field(payload, "type");
                let Some(d) = recent(timestamp_day(data.get("timestamp"))) else {
                    continue;
                };
                if str_field(&data, "type") != "event_msg"
                    || !matches!(kind, "user_message" | "agent_message")
                {
                    continue;
                }
                role = if kind == "user_message" {
                    "user"
                } else {
                    "assistant"
                };
                day = d;
                text = text_content(payload.get("message")).trim().to_string();
                if role == "user" && text.starts_with("The following is the Codex agent history") {
                    continue;
                }
            }
            "Copilot" => {
                let kind = str_field(&data, "type");
                if matches!(kind, "session.start" | "session.context_changed") {
                    let payload = &data["data"];
                    let context = payload
                        .get("context")
                        .filter(|c| c.is_object())
                        .unwrap_or(payload);
                    let cwd = pick(&[context.get("cwd"), context.get("gitRoot")]);
                    if !cwd.is_empty() {
                        session_project = cwd.to_string();
                    }
                    if session.is_empty() {
                        session = str_field(payload, "sessionId").to_string();
                    }
                    continue;
                }
                let Some(d) = recent(timestamp_day(data.get("timestamp"))) else {
                    continue;
                };
                if !matches!(kind, "user.message" | "assistant.message") {
                    continue;
                }
                role = if kind == "user.message" {
                    "user"
                } else {
                    "assistant"
                };
                day = d;
                text = text_content(data.pointer("/data/content"))
                    .trim()
                    .to_string();
            }
            "Harness" => {
                let Some(d) = recent(timestamp_day(data.get("timestamp"))) else {
                    continue;
                };
                day = d;
                text = text_content(data.get("text")).trim().to_string();
            }
            _ => continue,
        }

        if !matches!(role, "user" | "assistant") || text.is_empty() {
            continue;
        }
        if let Some((end, _)) = text.char_indices().nth(MAX_TEXT_CHARS) {
            text.truncate(end);
        }
        let project = if session_project.is_empty() {
            project_from(path, &data)
        } else {
            base_name(&session_project).to_string()
        };
        records.push(Record {
            source: source.to_string(),
            project,
            folder: folder_from(path, &data, &session_project, &mut resolved),
            role: role.to_string(),
            text,
            day: day.to_string(),
            session: session.clone(),
        });
    }
    records
}

/// First non-empty string among the candidates (Python's `a or b or c`).
fn pick<'a>(candidates: &[Option<&'a Value>]) -> &'a str {
    candidates
        .iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn text_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter(|item| {
                matches!(
                    str_field(item, "type"),
                    "text" | "input_text" | "output_text"
                )
            })
            .map(|item| str_field(item, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn timestamp_day(value: Option<&Value>) -> Option<NaiveDate> {
    match value? {
        Value::Number(n) => {
            let secs = n.as_f64()?;
            let secs = if secs > 10_000_000_000.0 {
                secs / 1000.0
            } else {
                secs
            };
            Local
                .timestamp_opt(secs as i64, 0)
                .single()
                .map(|d| d.date_naive())
        }
        Value::String(s) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Local).date_naive()),
        _ => None,
    }
}

/// Cursor embeds `<timestamp>Thursday, Dec 3, 2026, 1:59 PM (UTC)</timestamp>` in user turns.
fn cursor_timestamp_day(content: Option<&Value>) -> Option<NaiveDate> {
    let text = text_content(content);
    let stamp = CURSOR_TIMESTAMP.captures(&text)?;
    let stamp = stamp[1].split(" (UTC").next()?;
    NaiveDateTime::parse_from_str(stamp, "%A, %b %d, %Y, %I:%M %p")
        .ok()
        .map(|d| d.date())
}

fn file_day(path: &Path) -> Option<NaiveDate> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Local>::from(modified).date_naive())
}

fn session_from_path(path: &Path) -> String {
    SESSION_RE
        .find_iter(&path.to_string_lossy())
        .last()
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

fn base_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
}

fn cwd_of(data: &Value) -> &str {
    pick(&[data.get("cwd"), data.pointer("/payload/cwd")])
}

/// Name of the directory above `marker` (Cursor stores `.../<project>/agent-transcripts/...`).
fn dir_before<'a>(path: &'a Path, marker: &str) -> Option<&'a str> {
    let parts: Vec<_> = path
        .components()
        .map(|c| c.as_os_str().to_str().unwrap_or(""))
        .collect();
    let index = parts.iter().position(|p| *p == marker)?;
    parts.get(index.checked_sub(1)?).copied()
}

fn parent_name(path: &Path) -> String {
    path.parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_copilot_events(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "events.jsonl")
        && path.components().any(|c| c.as_os_str() == "session-state")
}

fn project_from(path: &Path, data: &Value) -> String {
    let cwd = cwd_of(data);
    if !cwd.is_empty() {
        return Some(base_name(cwd))
            .filter(|n| !n.is_empty())
            .unwrap_or(cwd)
            .to_string();
    }
    if let Some(dir) = dir_before(path, "agent-transcripts") {
        return dir.rsplit('-').next().unwrap_or(dir).to_string();
    }
    parent_name(path)
}

fn folder_from(
    path: &Path,
    data: &Value,
    session_project: &str,
    resolved: &mut HashMap<String, String>,
) -> String {
    let cwd = if session_project.is_empty() {
        cwd_of(data)
    } else {
        session_project
    };
    if !cwd.is_empty() {
        if let Some(known) = resolved.get(cwd) {
            return known.clone();
        }
        let expanded = expand_home(cwd);
        let real = fs::canonicalize(&expanded)
            .unwrap_or(expanded)
            .to_string_lossy()
            .into_owned();
        resolved.insert(cwd.to_string(), real.clone());
        return real;
    }
    // Cursor has no real cwd; its slugified project directory name stands in.
    if let Some(dir) = dir_before(path, "agent-transcripts") {
        return dir.to_string();
    }
    if is_copilot_events(path) {
        return parent_name(path);
    }
    parent_name(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_timestamp_accepts_unpadded_day_and_hour() {
        let content =
            Value::String("<timestamp>Thursday, Dec 3, 2026, 1:59 PM (UTC)</timestamp>hi".into());
        assert_eq!(
            cursor_timestamp_day(Some(&content)),
            NaiveDate::from_ymd_opt(2026, 12, 3)
        );
    }
}
