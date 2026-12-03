mod agent;
mod connect;
mod interrupt;
mod llm;
mod providers;
mod render;
mod session;
mod term;
mod tools;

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
    ui,
};
use llm::Llm;
use session::SessionLog;
use std::{
    fmt::Write,
    io::{IsTerminal, Read},
    os::unix::fs::PermissionsExt,
    path::Path,
};
use term::Submit;

const REPL_HELP: &str = "/help   show this help
/login  sign in with a provider account (for example Cursor)
/key    add an API key (for example Anthropic)
/model  show the model, or `/model <name>` to switch
/clear  forget the conversation
/exit   quit (also Ctrl-D)

While the agent works:
Enter   steer: the message joins the current turn at its next step
Tab     queue: the message runs as a new prompt after the turn
Esc     interrupt the model or the running command (also Ctrl-C)

At the prompt: arrows for history, Tab completes a command, Ctrl-J adds a line,
Ctrl-A/E start/end, Ctrl-U/W delete to start/word, Ctrl-C clears (twice quits).";

/// Commands Tab can complete.
const COMMANDS: &[&str] = &[
    "/help", "/login", "/key", "/model", "/clear", "/exit", "/quit",
];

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
        eprintln!("{}", ui::failure(&format!("{error:#}")));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Login { provider }) => {
            providers::login(&provider, tokio_util::sync::CancellationToken::new())?;
            eprintln!("{}", ui::success(&format!("Signed in to {provider}")));
            return Ok(());
        }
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

    let interactive = prompt.is_empty();
    if interactive && !std::io::stdout().is_terminal() {
        bail!("an interactive session needs a terminal; pass a prompt instead");
    }
    let mut conn = store::open()?;
    let mut memory = "sync skipped".to_owned();
    if !cli.no_sync {
        let mut spinner = ui::Spinner::start("Indexing recent sessions…");
        let records = parse::collect(Local::now().date_naive() - Days::new(SYNC_DAYS - 1));
        let changed = store::store(&mut conn, &records)?;
        spinner.stop();
        memory = format!("{changed} new records indexed");
        if !interactive {
            eprintln!("{}", ui::dim(&format!("hypomnema: {memory}")));
        }
    }
    let cwd = std::env::current_dir()?;
    let system = system_prompt(&conn, &cwd)?;
    let mut agent = Agent::new(llm, system, conn, SessionLog::new(&cwd));

    if !interactive {
        if !agent.turn(&prompt)? {
            std::process::exit(130);
        }
        return Ok(());
    }
    eprintln!();
    eprintln!(
        "  {}  {} {}",
        ui::accent(&ui::bold("◆ harness")),
        ui::bold(&agent.llm.name()),
        ui::dim(&format!(
            "· {} · session {}",
            ui::tilde(&cwd.to_string_lossy()),
            ui::short_id(&agent.log.id)
        ))
    );
    eprintln!(
        "  {}",
        ui::dim(&format!("{memory} · /help for commands and keys"))
    );
    if agent.llm.check().is_err() {
        eprintln!(
            "  {} {}",
            ui::yellow(&format!("Not signed in to {}.", agent.llm.provider())),
            ui::dim("Type /login to sign in with an account, or /key to add an API key.")
        );
    }
    repl(&mut agent, &registry)
}

/// The slash command in `line`, if it is one. `/tmp/x is broken` is a prompt, not a command.
fn slash_command(line: &str) -> Option<&str> {
    let word = line.split_whitespace().next()?;
    (word.starts_with('/') && !word[1..].contains('/')).then_some(word)
}

fn repl(agent: &mut Agent, registry: &pi_ai::ModelRegistry) -> Result<()> {
    let history_path = store::data_dir().join("history");
    let prompts = term::start(load_history(&history_path), COMMANDS)?;
    loop {
        if term::exiting() {
            break;
        }
        // Prompts queued with Tab, or steering an interrupt left unused, run first.
        let line = match term::next_queued() {
            Some(line) => line,
            None => match prompts.recv() {
                Ok(Submit::Prompt(line)) => line,
                Ok(Submit::Exit) | Err(_) => break,
            },
        };
        term::note(&format!(
            "\n{} {}\n",
            ui::accent("❯"),
            ui::bold(&mask_key(&line))
        ));
        let say = |text: &str| term::note(&format!("{text}\n"));
        let arg = line.split_once(' ').map_or("", |(_, rest)| rest.trim());
        let report = |result: Result<()>| {
            if let Err(error) = result {
                say(&ui::failure(&format!("{error:#}")));
            }
        };
        match slash_command(&line) {
            Some("/exit" | "/quit") => break,
            Some("/clear") => {
                agent.clear();
                say(&ui::dim("conversation cleared"));
            }
            Some("/login") => report(connect::login(agent, registry, arg)),
            Some("/key") => report(connect::key(agent, registry, arg)),
            Some("/model") => report(connect::model(agent, registry, arg)),
            Some("/help") => {
                for help in REPL_HELP.lines() {
                    say(&format!("  {}", ui::dim(help)));
                }
            }
            Some(other) => say(&ui::failure(&format!("unknown command {other}; try /help"))),
            None => {
                if let Err(error) = agent.turn(&line) {
                    say(&ui::failure(&format!("{error:#}")));
                }
                term::requeue_steer();
            }
        }
    }
    let history = term::stop();
    save_history(&history_path, &history);
    Ok(())
}

/// `/key <provider> <key>` with the key hidden, for the echo line.
pub fn mask_key(line: &str) -> String {
    match line.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["/key", provider, _, ..] => format!("/key {provider} ••••••••"),
        _ => line.to_owned(),
    }
}

/// One prompt per line, newlines inside a prompt stored as `\\n`. Also reads rustyline's
/// older format, whose first line is `#V2`.
fn load_history(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty() && *line != "#V2")
        .map(|line| line.replace("\\n", "\n"))
        .collect()
}

fn save_history(path: &Path, history: &[String]) {
    // ponytail: unbounded history file; trim to the last N prompts if it ever matters.
    let text: String = history
        .iter()
        .map(|prompt| format!("{}\n", prompt.replace('\n', "\\n")))
        .collect();
    if std::fs::write(path, text).is_ok() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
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

#[cfg(test)]
mod tests {
    use super::{mask_key, slash_command};

    #[test]
    fn inline_keys_are_masked() {
        assert_eq!(
            mask_key("/key anthropic sk-secret"),
            "/key anthropic ••••••••"
        );
        assert_eq!(mask_key("/key anthropic"), "/key anthropic");
        assert_eq!(mask_key("/key"), "/key");
        assert_eq!(mask_key("fix the /key handler"), "fix the /key handler");
    }

    #[test]
    fn slash_commands_are_not_paths() {
        assert_eq!(slash_command("/clear"), Some("/clear"));
        assert_eq!(slash_command("/help me"), Some("/help"));
        assert_eq!(slash_command("/tmp/x is broken"), None);
        assert_eq!(slash_command("fix /clear"), None);
    }
}
