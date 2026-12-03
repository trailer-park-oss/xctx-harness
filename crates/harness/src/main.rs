mod agent;
mod interrupt;
mod llm;
mod providers;
mod session;
mod tools;

use agent::Agent;
use anyhow::Result;
use chrono::{Days, Local};
use clap::{Parser, Subcommand};
use hypo_core::{
    parse,
    redact::redact,
    search,
    store::{self, Connection},
};
use llm::Llm;
use session::SessionLog;
use std::{fmt::Write, io::BufRead, path::Path};

const BASE_PROMPT: &str = "You are a coding agent running in the user's terminal. \
Use the tools to inspect and change files in the working directory. Be concise. \
You have a local memory of the user's past coding sessions (Cursor, Claude, Codex, Copilot and this harness): \
call memory_search when earlier decisions or context would help.

Work like a lazy senior developer: lazy means efficient, not careless. The best code is the code never written. \
Before writing code, stop at the first rung that holds:
1. Does this need to be built at all? (YAGNI)
2. Does it already exist in this codebase? Reuse it.
3. Does the standard library do it? Use it.
4. Does a native platform feature cover it? Use it.
5. Does an installed dependency solve it? Use it.
6. Can it be one line? Make it one line.
7. Only then: the minimum code that works.
Read the task and the code it touches, and trace the real flow, before climbing the ladder. \
Fix root causes: grep every caller of a function you change and fix the shared code once. \
No abstractions nobody asked for, no new dependency unless needed, no boilerplate, deletion over addition. \
Never cut input validation at trust boundaries, error handling that prevents data loss, security, accessibility, \
or anything explicitly requested. \
Mark an intentional simplification with a `ponytail:` comment that names its known ceiling and upgrade path.";

/// Days of history indexed at startup.
const SYNC_DAYS: u64 = 7;

const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-5-5";

#[derive(Parser)]
#[command(
    name = "harness",
    version,
    about = "Minimal coding harness with hypomnema memory",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Model: `provider/id`, an id, or a substring of either. Any provider in the catalog works.
    #[arg(long, env = "HARNESS_MODEL", default_value = DEFAULT_MODEL)]
    model: String,
    /// Run write/edit/bash tools without asking.
    #[arg(long)]
    yes: bool,
    /// Skip indexing recent sessions at startup.
    #[arg(long)]
    no_sync: bool,
    /// One-shot prompt; omit for an interactive session.
    prompt: Vec<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in to a provider account, for example `cursor` or `anthropic`.
    Login { provider: String },
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    interrupt::install()?;
    if let Some(Command::Login { provider }) = cli.command {
        return providers::login(&provider);
    }
    let registry = providers::registry();
    let model = providers::select_model(&registry, &cli.model)?;
    let llm = Llm::new(model, providers::resolver(&registry))?;

    let mut conn = store::open()?;
    if !cli.no_sync {
        let records = parse::collect(Local::now().date_naive() - Days::new(SYNC_DAYS - 1));
        let changed = store::store(&mut conn, &records)?;
        eprintln!("hypomnema: {changed} new records indexed");
    }
    let cwd = std::env::current_dir()?;
    let system = system_prompt(&conn, &cwd)?;
    let mut agent = Agent::new(llm, system, conn, cli.yes, SessionLog::new(&cwd));

    if !cli.prompt.is_empty() {
        if !agent.turn(&cli.prompt.join(" "))? {
            std::process::exit(130);
        }
        return Ok(());
    }
    eprintln!("session {} (/exit or Ctrl-D to quit)", agent.log.id);
    let stdin = std::io::stdin();
    loop {
        eprint!("> ");
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            return Ok(());
        }
        match line.trim() {
            "" => {}
            "/exit" => return Ok(()),
            prompt => {
                if let Err(error) = agent.turn(prompt) {
                    eprintln!("error: {error:#}");
                }
            }
        }
    }
}

/// Base prompt plus the latest sessions recorded in this folder, so the model starts with context.
fn system_prompt(conn: &Connection, cwd: &Path) -> Result<String> {
    let mut prompt = format!("{BASE_PROMPT}\n\nWorking directory: {}\n", cwd.display());
    let records = store::load_folder(conn, &cwd.to_string_lossy())?;
    let recent = search::search(&records, "", 5);
    if !recent.is_empty() {
        prompt.push_str("\nRecent sessions in this folder (local history, may be stale):\n");
        for hit in recent {
            writeln!(
                prompt,
                "- {} [{}] {}",
                hit.day,
                hit.source,
                redact(&hit.title).0
            )?;
        }
    }
    Ok(prompt)
}
