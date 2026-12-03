mod agent;
mod interrupt;
mod llm;
mod providers;
mod session;
mod tools;
mod ui;

use agent::Agent;
use anyhow::{Result, bail};
use chrono::{Days, Local};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use hypo_core::{
    parse,
    redact::redact,
    search,
    store::{self, Connection},
};
use llm::Llm;
use rustyline::{DefaultEditor, error::ReadlineError};
use session::SessionLog;
use std::{
    fmt::Write,
    io::{IsTerminal, Read},
    path::Path,
};

const REPL_HELP: &str = "/help   show this help\n\
/clear  forget the conversation\n\
/model  show the model in use\n\
/exit   quit (also Ctrl-D)\n\
Ctrl-C  stop the current turn, or clear the input line";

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
    /// One-shot prompt; omit for an interactive session. Piped stdin is appended to it.
    prompt: Vec<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in to a provider account, for example `cursor` or `anthropic`.
    Login { provider: String },
    /// Print a shell completion script, for example `harness completions zsh`.
    Completions { shell: Shell },
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{} {error:#}", ui::red("error:"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Login { provider }) => return providers::login(&provider),
        Some(Command::Completions { shell }) => {
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "harness",
                &mut std::io::stdout(),
            );
            return Ok(());
        }
        None => {}
    }
    interrupt::install()?;
    let mut prompt = cli.prompt.join(" ");
    if !std::io::stdin().is_terminal() {
        let mut piped = String::new();
        std::io::stdin().read_to_string(&mut piped)?;
        let piped = piped.trim();
        if !piped.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(piped);
        }
        if prompt.is_empty() {
            bail!("no prompt: stdin is not a terminal and it was empty");
        }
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

    if !prompt.is_empty() {
        if !agent.turn(&prompt)? {
            std::process::exit(130);
        }
        return Ok(());
    }
    repl(&mut agent, &cli.model)
}

/// The slash command in `line`, if it is one. `/tmp/x is broken` is a prompt, not a command.
fn slash_command(line: &str) -> Option<&str> {
    let word = line.split_whitespace().next()?;
    (word.starts_with('/') && !word[1..].contains('/')).then_some(word)
}

fn repl(agent: &mut Agent, model: &str) -> Result<()> {
    let history = store::data_dir().join("history");
    let mut editor = DefaultEditor::new()?;
    let _ = editor.load_history(&history);
    eprintln!(
        "session {} (/help for commands, Ctrl-D to quit)",
        agent.log.id
    );
    loop {
        let line = match editor.readline("> ") {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => continue,
            Err(ReadlineError::Eof) => break,
            Err(error) => return Err(error.into()),
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let _ = editor.add_history_entry(line);
        match slash_command(line) {
            Some("/exit" | "/quit") => break,
            Some("/clear") => {
                agent.clear();
                eprintln!("conversation cleared");
            }
            Some("/model") => eprintln!("{model}"),
            Some("/help") => eprintln!("{REPL_HELP}"),
            Some(other) => eprintln!("unknown command {other}; try /help"),
            None => {
                if let Err(error) = agent.turn(line) {
                    eprintln!("{} {error:#}", ui::red("error:"));
                }
            }
        }
    }
    let _ = editor.save_history(&history);
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::slash_command;

    #[test]
    fn slash_commands_are_not_paths() {
        assert_eq!(slash_command("/clear"), Some("/clear"));
        assert_eq!(slash_command("/help me"), Some("/help"));
        assert_eq!(slash_command("/tmp/x is broken"), None);
        assert_eq!(slash_command("fix /clear"), None);
    }
}
