//! Append-only transcript of this session. hypomnema indexes these files as
//! the `Harness` source, so every session becomes searchable memory.
//! Line format: `{"timestamp": RFC3339, "role": "user"|"assistant", "cwd": ..., "text": ...}`.

use anyhow::{Context, Result, bail, ensure};
use hypo_core::store;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub struct SessionLog {
    pub id: String,
    path: PathBuf,
    cwd: String,
    file: Option<File>,
}

impl SessionLog {
    pub fn new(cwd: &Path) -> Self {
        Self::with_id(uuid::Uuid::new_v4().to_string(), cwd)
    }

    /// Continue an earlier session's transcript under its own id.
    pub fn with_id(id: String, cwd: &Path) -> Self {
        let path = store::data_dir()
            .join("harness-sessions")
            .join(format!("{id}.jsonl"));
        Self {
            id,
            path,
            cwd: cwd.to_string_lossy().into_owned(),
            file: None,
        }
    }

    pub fn cwd(&self) -> String {
        self.cwd.clone()
    }

    /// Logging must never break the session: failures are reported and dropped.
    pub fn append(&mut self, role: &str, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let line = json!({
            "timestamp": chrono::Local::now().to_rfc3339(),
            "role": role,
            "cwd": self.cwd,
            "text": text,
        });
        if let Err(error) = self.write_line(&line) {
            eprintln!("warning: session log: {error}");
        }
    }

    /// Record a tool call and its timing. Ignored by hypomnema search, useful for debugging.
    pub fn append_tool(&mut self, tool: &str, arg: &str, ms: u64, ok: bool) {
        let line = json!({
            "timestamp": chrono::Local::now().to_rfc3339(),
            "role": "tool",
            "cwd": self.cwd,
            "tool": tool,
            "arg": arg,
            "ms": ms,
            "ok": ok,
        });
        if let Err(error) = self.write_line(&line) {
            eprintln!("warning: session log: {error}");
        }
    }

    fn write_line(&mut self, line: &serde_json::Value) -> Result<()> {
        if self.file.is_none() {
            fs::create_dir_all(self.path.parent().expect("path has a parent"))?;
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .open(&self.path)?,
            );
        }
        writeln!(self.file.as_mut().expect("opened above"), "{line}")?;
        Ok(())
    }
}

/// A saved conversation: what `--resume` needs to pick a session back up.
#[derive(Debug)]
pub struct Saved {
    pub id: String,
    pub model: String,
    pub thinking: String,
    pub messages: Vec<Value>,
}

fn dir() -> PathBuf {
    store::data_dir().join("harness-sessions")
}

/// The transcript log is text for search; the full message history (tool calls and results)
/// lives beside it in `<id>.state.json` so a session can resume exactly where it stopped.
pub fn save(id: &str, cwd: &str, model: &str, thinking: &str, messages: &[Value]) {
    save_in(&dir(), id, cwd, model, thinking, messages);
}

fn save_in(dir: &Path, id: &str, cwd: &str, model: &str, thinking: &str, messages: &[Value]) {
    let state = json!({
        "version": 1, "cwd": cwd, "model": model, "thinking": thinking,
        "messages": messages.iter().map(without_images).collect::<Vec<_>>(),
    });
    let write = || -> Result<()> {
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!("{id}.state.tmp"));
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        serde_json::to_writer(&mut file, &state)?;
        file.flush()?;
        // Rename last, so a crash mid-write never leaves a half-written state file.
        fs::rename(&tmp, dir.join(format!("{id}.state.json")))?;
        Ok(())
    };
    if let Err(error) = write() {
        eprintln!("warning: could not save the session: {error}");
    }
}

/// Image data would bloat the file; the model is told one was there.
fn without_images(message: &Value) -> Value {
    let mut message = message.clone();
    let placeholder = json!({ "type": "text", "text": "[image omitted from saved session]" });
    if let Some(blocks) = message["content"].as_array_mut() {
        for block in blocks {
            if block["type"] == "image" {
                *block = placeholder.clone();
            }
            // A tool result may carry screenshots of its own.
            for inner in block["content"].as_array_mut().into_iter().flatten() {
                if inner["type"] == "image" {
                    *inner = placeholder.clone();
                }
            }
        }
    }
    message
}

/// Load the session whose id starts with `which`, or the most recent one for `cwd`.
/// Refuses anything whose history is missing or broken rather than guessing.
pub fn load(which: Option<&str>, cwd: &Path) -> Result<Saved> {
    load_in(&dir(), which, cwd)
}

fn load_in(dir: &Path, which: Option<&str>, cwd: &Path) -> Result<Saved> {
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".state.json"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    let wanted = which.filter(|w| !w.is_empty());
    let mut matches = Vec::new();
    for (_, path) in found {
        let id = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".state.json"))
            .unwrap_or("")
            .to_owned();
        match wanted {
            Some(prefix) if id.starts_with(prefix) => matches.push((id, path)),
            None => {
                let state = read_state(&path)?;
                if state["cwd"].as_str() == Some(&cwd.to_string_lossy()) {
                    matches.push((id, path));
                    break;
                }
            }
            _ => {}
        }
    }
    let (id, path) = match (matches.len(), wanted) {
        (1, _) => matches.remove(0),
        (0, Some(prefix)) => {
            let hint = if dir.join(format!("{prefix}.jsonl")).exists() {
                " (only its text transcript exists; the full history was never saved)"
            } else {
                ""
            };
            bail!("no saved session starts with `{prefix}`{hint}")
        }
        (0, None) => bail!("no saved session for this folder"),
        (n, _) => bail!("that id matches {n} sessions; give more of it"),
    };
    let state = read_state(&path)?;
    let messages = state["messages"].as_array().cloned().unwrap_or_default();
    validate(&messages).with_context(|| format!("refusing to resume session {id}"))?;
    Ok(Saved {
        id,
        model: state["model"].as_str().unwrap_or("").to_owned(),
        thinking: state["thinking"].as_str().unwrap_or("").to_owned(),
        messages,
    })
}

fn read_state(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("{} is not valid session state", path.display()))
}

/// The provider rejects histories where a tool call has no result or a result has no call.
fn validate(messages: &[Value]) -> Result<()> {
    ensure!(!messages.is_empty(), "its history is empty");
    let ids = |message: &Value, kind: &str, key: &str| -> HashSet<String> {
        message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == kind)
            .filter_map(|block| block[key].as_str().map(str::to_owned))
            .collect()
    };
    let mut open = HashSet::new();
    for message in messages {
        if message["role"] == "assistant" {
            ensure!(open.is_empty(), "a tool call has no result");
            open = ids(message, "tool_use", "id");
        } else {
            let answered = ids(message, "tool_result", "tool_use_id");
            ensure!(
                answered.is_subset(&open),
                "a tool result has no matching call"
            );
            open.retain(|id| !answered.contains(id));
            ensure!(open.is_empty(), "a tool call has no result");
        }
    }
    ensure!(open.is_empty(), "the last tool call has no result");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{load_in, save_in, validate};
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn a_saved_session_resumes_by_id_prefix_or_as_the_folders_latest() {
        let dir = std::env::temp_dir().join(format!("harness-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let history = vec![
            json!({ "role": "user", "content": "go" }),
            call("1"),
            result("1"),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "done" }] }),
        ];
        save_in(&dir, "abc123", "/work", "p/m", "high", &history);
        save_in(&dir, "abd999", "/other", "p/m", "off", &history);

        let by_id = load_in(&dir, Some("abc"), Path::new("/x")).unwrap();
        assert_eq!(
            (
                by_id.id.as_str(),
                by_id.model.as_str(),
                by_id.messages.len()
            ),
            ("abc123", "p/m", 4)
        );
        assert_eq!(
            load_in(&dir, None, Path::new("/other")).unwrap().id,
            "abd999"
        );
        assert!(
            load_in(&dir, Some("ab"), Path::new("/x"))
                .unwrap_err()
                .to_string()
                .contains("2 sessions")
        );
        assert!(load_in(&dir, Some("zzz"), Path::new("/x")).is_err());
        assert!(load_in(&dir, None, Path::new("/nowhere")).is_err());

        // History that would be rejected by the provider is refused, not loaded.
        save_in(&dir, "broken", "/work", "p/m", "off", &history[..2]);
        let refused = load_in(&dir, Some("broken"), Path::new("/x")).unwrap_err();
        assert!(format!("{refused:#}").contains("no result"), "{refused:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn call(id: &str) -> serde_json::Value {
        json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": id }] })
    }
    fn result(id: &str) -> serde_json::Value {
        json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id }] })
    }

    #[test]
    fn complete_tool_exchanges_validate_and_broken_ones_are_refused() {
        let user = json!({ "role": "user", "content": "go" });
        assert!(validate(&[user.clone(), call("1"), result("1")]).is_ok());
        assert!(validate(&[]).is_err());
        assert!(
            validate(&[user.clone(), call("1")]).is_err(),
            "dangling call"
        );
        assert!(
            validate(&[user.clone(), result("1")]).is_err(),
            "orphan result"
        );
        assert!(
            validate(&[user, call("1"), result("2")]).is_err(),
            "wrong result"
        );
    }
}
