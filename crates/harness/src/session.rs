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
        if let Err(error) = self.write(role, text) {
            eprintln!("warning: session log: {error}");
        }
    }

    fn write(&mut self, role: &str, text: &str) -> Result<()> {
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
        let line = json!({
            "timestamp": chrono::Local::now().to_rfc3339(),
            "role": role,
            "cwd": self.cwd,
            "text": text,
        });
        writeln!(self.file.as_mut().expect("opened above"), "{line}")?;
        Ok(())
    }
}
