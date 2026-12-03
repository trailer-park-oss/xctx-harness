//! Interrupts. Ctrl-C (SIGINT, one-shot mode) or Esc/Ctrl-C at the pinned prompt cancels the
//! running turn; with no turn running, SIGINT exits. A running `bash` command is killed with it.

use anyhow::{Context as _, Result};
use std::sync::{Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;

/// The running turn's token, or `None` while the REPL waits for input.
static TURN: Mutex<Option<CancellationToken>> = Mutex::new(None);

fn turn() -> MutexGuard<'static, Option<CancellationToken>> {
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn install() -> Result<()> {
    ctrlc::set_handler(|| match turn().as_ref() {
        Some(token) => token.cancel(),
        None => std::process::exit(130),
    })
    .context("could not install the Ctrl-C handler")
}

pub fn begin() -> CancellationToken {
    let token = CancellationToken::new();
    *turn() = Some(token.clone());
    token
}

pub fn end() {
    *turn() = None;
}

/// Cancel the running turn, if any.
pub fn cancel() {
    if let Some(token) = turn().as_ref() {
        token.cancel();
    }
}
