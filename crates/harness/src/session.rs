//! Append-only transcript of this session. hypomnema indexes these files as
//! the `Harness` source, so every session becomes searchable memory.
//! Line format: `{"timestamp": RFC3339, "role": "user"|"assistant", "cwd": ..., "text": ...}`.

use anyhow::Result;
use hypo_core::store;
use serde_json::json;
use std::{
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
        let id = uuid::Uuid::new_v4().to_string();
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
