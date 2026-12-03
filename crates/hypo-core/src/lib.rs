//! Local memory of AI coding sessions.
//!
//! Pipeline: `parse` (transcripts -> `Record`s) -> `store` (SQLite) -> `search` (sessions).
//! `redact` scrubs credentials before text leaves the process; `resume` maps a
//! session to the native harness command that continues it; `ui` renders
//! them in the terminal.

pub mod parse;
pub mod record;
pub mod redact;
pub mod resume;
pub mod search;
pub mod store;
pub mod ui;

use std::path::PathBuf;

/// `~` and `~/x` expand to `$HOME`; everything else is returned unchanged.
pub fn expand_home(path: &str) -> PathBuf {
    let home = || {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
    };
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if path == "~" => home(),
        None => PathBuf::from(path),
    }
}
