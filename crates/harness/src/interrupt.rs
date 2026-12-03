//! Ctrl-C. During a turn it cancels that turn and the REPL carries on; at the prompt it exits.
//! The terminal also sends SIGINT to a running command, so it stops too.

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
