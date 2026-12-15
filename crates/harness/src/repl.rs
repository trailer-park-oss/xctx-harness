//! The interactive session: the prompt loop and slash commands. Help and Tab completion
//! are generated from `COMMANDS`, so a new command is one entry and one function.

use crate::{
    agent::Agent,
    connect, models, providers,
    term::{self, CommandInfo, Submit},
    widgets::{self, Store},
};
use anyhow::{Context, Result, bail};
use hypo_core::{store, ui};
use pi_ai::ModelRegistry;
use std::{os::unix::fs::PermissionsExt, path::Path};

/// What a command sees.
struct Session<'a> {
    agent: &'a mut Agent,
    registry: &'a mut ModelRegistry,
}

struct Command {
    name: &'static str,
    about: &'static str,
    /// `Ok(false)` ends the session.
    run: fn(&mut Session, &str) -> Result<bool>,
    /// Safe to run while the agent works, when the session is out of reach. `None` waits.
    live: Option<fn(&str)>,
}

const COMMANDS: &[Command] = &[
    Command {
        name: "/code",
        about: "edit in a private checkout: /code [--model <m>] [--think <lvl>] <task>",
        live: None,
        run: |s, arg| {
            let input = crate::deck::parse_spawn_args(arg, true)?;
            let id = s.agent.spawn(&input)?;
            say(&format!(
                "  {}  {id} · /agents diff {id}",
                ui::accent("Coding")
            ));
            Ok(true)
        },
    },
    Command {
        name: "/spawn",
        about: "start a read-only terminal: /spawn [--model <m>] [--think <lvl>] <task>",
        live: None,
        run: |s, arg| {
            let input = crate::deck::parse_spawn_args(arg, false)?;
            let id = s.agent.spawn(&input)?;
            say(&format!("  {}  {id} · /agents", ui::accent("Started")));
            Ok(true)
        },
    },
    Command {
        name: "/agents",
        about: "list agents · stop|show|diff|discard <name> · apply <name> <review> <1,3|all> · clean [prune]",
        live: Some(|arg| agent_notice(crate::deck::command(arg))),
        run: |_, arg| {
            agent_notice(crate::deck::command(arg));
            Ok(true)
        },
    },
    Command {
        name: "/help",
        about: "show this help",
        live: Some(|_| help_now()),
        run: |_, _| help(),
    },
    Command {
        name: "/login",
        about: "sign in with a provider account (for example Cursor)",
        live: None,
        run: |s, arg| connect::login(s.agent, s.registry, arg).map(|()| true),
    },
    Command {
        name: "/key",
        about: "add an API key (for example Anthropic)",
        live: None,
        run: |s, arg| connect::key(s.agent, s.registry, arg).map(|()| true),
    },
    Command {
        name: "/model",
        about: "pick a model, or `/model <name>` to switch",
        live: Some(|arg| pick_now("/model", arg)),
        run: |s, arg| connect::model(s.agent, s.registry, arg).map(|()| true),
    },
    Command {
        name: "/think",
        about: "set thinking level (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`)",
        live: Some(|arg| pick_now("/think", arg)),
        run: |s, arg| connect::think(s.agent, arg).map(|()| true),
    },
    Command {
        name: "/status",
        about: "show the model, its price, and what this session has used",
        live: Some(|_| status_now()),
        run: |s, _| status(s.agent),
    },
    Command {
        name: "/ui",
        about: "widgets: `/ui`, `hide`, `show`, `clear`, `check <id> <n>`, `rm <id>`, `detach`",
        live: Some(ui_command),
        run: |_, arg| {
            ui_command(arg);
            Ok(true)
        },
    },
    Command {
        name: "/clear",
        about: "forget the conversation",
        live: None,
        run: |s, _| {
            s.agent.clear();
            term::clear_transcript();
            say(&ui::dim("  conversation cleared"));
            Ok(true)
        },
    },
    Command {
        name: "/compact",
        about: "summarize older turns to free context",
        live: None,
        run: |s, _| {
            if !s.agent.compact_now()? {
                say(&ui::dim("  nothing to compact yet"));
            }
            Ok(true)
        },
    },
    Command {
        name: "/exit",
        about: "quit (also Ctrl-D)",
        live: None,
        run: |_, _| Ok(false),
    },
];

const KEYS: &[(&str, &str)] = &[
    (
        "Enter",
        "send; while the agent works, steer the current turn",
    ),
    (
        "Tab",
        "complete a command; while the agent works, queue the message",
    ),
    ("↑ ↓", "move through the command menu, or prompt history"),
    (
        "Esc, Ctrl-C",
        "interrupt the model or command; clear the prompt",
    ),
    ("Ctrl-O", "expand or collapse thinking and tool details"),
    ("Ctrl-V", "paste an image (or drop an image path)"),
    ("Ctrl-J", "add a line"),
    ("Ctrl-D", "quit"),
];

pub fn run(agent: &mut Agent, registry: &mut ModelRegistry, header: String) -> Result<()> {
    let child = agent.budget.is_some();
    let history_path = store::data_dir().join("history");
    let commands = COMMANDS
        .iter()
        .map(|command| CommandInfo {
            name: command.name,
            about: command.about,
            live: command.live.is_some(),
        })
        .collect();
    let prompts = term::start(
        if child {
            Vec::new()
        } else {
            load_history(&history_path)
        },
        commands,
        agent.status(),
        header,
    )?;
    let mut session = Session { agent, registry };
    if child {
        crate::agents::report("running", 0., None);
    }
    while !term::exiting() {
        // Prompts queued with Tab, or steering a failed turn left unused, run first.
        let (line, images) = match term::next_queued() {
            Some(line) => (line, Vec::new()),
            None => match prompts.recv() {
                Ok(Submit::Prompt(prompt)) => (prompt.text, prompt.images),
                Ok(Submit::Exit) | Err(_) => break,
            },
        };
        let result = match (images.is_empty(), slash_command(&line)) {
            (true, Some(name)) => match COMMANDS.iter().find(|command| command.name == name) {
                Some(command) => {
                    let arg = line.split_once(' ').map_or("", |(_, rest)| rest.trim());
                    (command.run)(&mut session, arg)
                }
                None => {
                    say(&format!(
                        "  {}",
                        ui::failure(&format!("unknown command {name}; try /help"))
                    ));
                    Ok(true)
                }
            },
            _ => {
                let echo = mask_key(&line);
                let badges: Vec<String> = images
                    .iter()
                    .enumerate()
                    .map(
                        |(i, img)| match img.saved_copy().filter(|_| term::in_xctx()) {
                            Some(path) => {
                                term::file_link(&path.to_string_lossy(), &img.badge(i + 1))
                            }
                            None => img.badge(i + 1),
                        },
                    )
                    .collect();
                term::note(&term::format_user_turn(&echo, &badges));
                connect::capture_live_pickers(session.agent, session.registry);
                let done = session.agent.turn(&line, images);
                if matches!(done, Ok(false)) {
                    term::hold_pending();
                } else {
                    term::requeue_steer();
                }
                done.map(|_| true)
            }
        };
        match result {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => say(&format!(
                "  {}  {}",
                ui::failure(&format!("{error:#}")),
                term::retry_link()
            )),
        }
    }
    let history = term::stop();
    if !child {
        save_history(&history_path, &history);
    }
    crate::tools::kill_jobs();
    Ok(())
}

fn help() -> Result<bool> {
    help_now();
    Ok(true)
}

/// A heading, then `rows` with the first column padded to a common width.
fn section(title: &str, rows: &[(String, String)]) {
    say(&format!("  {}", ui::bold(title)));
    let width = rows
        .iter()
        .map(|(k, _)| ui::display_width(k))
        .max()
        .unwrap_or(0);
    for (key, about) in rows {
        // Command names are clickable in xctx: a click runs the command.
        let shown = ui::accent(&ui::pad(key, width));
        let shown = if key.starts_with('/') {
            term::command_link(key, &shown)
        } else {
            shown
        };
        say(&format!("    {shown}  {}", ui::dim(about)));
    }
}

fn help_now() {
    let commands: Vec<_> = COMMANDS
        .iter()
        .map(|c| (c.name.to_owned(), c.about.to_owned()))
        .collect();
    say("");
    section("Commands", &commands);
    say("");
    let keys: Vec<_> = KEYS
        .iter()
        .map(|(k, a)| (k.to_string(), a.to_string()))
        .collect();
    section("Keys", &keys);
    say("");
}

/// A command typed while the agent works, run on its own thread. Only `live` commands get here.
pub fn run_live(line: &str) {
    if line.starts_with('@') {
        agent_notice(crate::deck::route(line));
        return;
    }
    let name = line.split_whitespace().next().unwrap_or("");
    let arg = line.split_once(' ').map_or("", |(_, rest)| rest.trim());
    if let Some(run) = COMMANDS
        .iter()
        .find(|c| c.name == name)
        .and_then(|c| c.live)
    {
        run(arg);
    }
}

/// `/model` or `/think` typed (or clicked) mid-turn: open its picker now from the snapshot
/// taken before the turn; the choice runs as `<command> <id>` once the session is free.
fn pick_now(command: &str, arg: &str) {
    let chosen = if arg.is_empty() {
        term::live_picker(command)
    } else {
        Some(arg.to_owned())
    };
    if let Some(id) = chosen {
        term::run_command(format!("{command} {id}"));
    }
}

/// `/status` while a turn is running: the status bar's numbers, since the session is busy.
fn status_now() {
    let Some(s) = term::status_snapshot() else {
        return;
    };
    say("");
    say(&format!(
        "  {} {}  {}",
        ui::accent("◆"),
        ui::bold(&s.model),
        ui::dim(&format!("thinking {}", s.thinking))
    ));
    if let Some(pct) = (s.context_used * 100).checked_div(s.context_window) {
        say(&format!(
            "  {}",
            ui::dim(&format!(
                "context {}k/{}k ({pct}%) · cost ${:.4}",
                s.context_used / 1000,
                s.context_window / 1000,
                s.cost
            ))
        ));
    }
    say("");
}

/// `/status`: the current model, its price, and the session's usage so far.
fn status(agent: &Agent) -> Result<bool> {
    let model = agent.llm.model();
    let connected = providers::connected([model.provider.as_str()]).contains(&model.provider);
    for line in models::view(model, connected, Some(&agent.spent)) {
        say(&line);
    }
    Ok(true)
}

/// `/ui`: look at and change the widgets of this folder.
fn ui_command(arg: &str) {
    let store = Store::for_folder(&std::env::current_dir().unwrap_or_default());
    let mut words = arg.split_whitespace();
    let result: Result<String> = (|| {
        Ok(match words.next() {
            None | Some("list") => {
                let widgets = store.list();
                if widgets.is_empty() {
                    "no widgets".into()
                } else {
                    widgets::digest(&widgets)
                }
            }
            Some("hide") => {
                term::set_widgets_hidden(true);
                "panel hidden (`/ui show` brings it back)".into()
            }
            Some("show") => {
                term::set_widgets_hidden(false);
                "panel shown".into()
            }
            Some("mouse") => match words.next() {
                Some("on") => {
                    term::set_mouse(true);
                    "mouse on: click items to cycle, titles to fold, ✕ to remove (the wheel and text selection go to the panel until /ui mouse off; hold Shift to select)".into()
                }
                Some("off") => {
                    term::set_mouse(false);
                    "mouse off".into()
                }
                _ => bail!("usage: /ui mouse on|off"),
            },
            Some("clear") => {
                store.clear();
                "removed all widgets".into()
            }
            Some("rm") => {
                let id = words.next().context("usage: /ui rm <id>")?;
                store.remove(id)?;
                format!("removed `{id}`")
            }
            Some("check") => {
                let (Some(id), Some(n)) = (words.next(), words.next()) else {
                    bail!("usage: /ui check <id> <n>");
                };
                let n: usize = n.parse().context("<n> is the item number, starting at 1")?;
                let widget = store.get(id)?;
                let current = n
                    .checked_sub(1)
                    .and_then(|i| widget.items.get(i))
                    .with_context(|| {
                        format!(
                            "`{id}` has {} items; there is no item {n}",
                            widget.items.len()
                        )
                    })?
                    .status;
                let widget = store.set_status(id, n, current.cycle(), "user")?;
                widgets::digest(&[widget])
            }
            Some("detach") => format!(
                "run in another pane:\n  HARNESS_WIDGETS={} harness ui watch",
                store.dir().display()
            ),
            Some(other) => bail!("unknown /ui option `{other}`"),
        })
    })();
    match result {
        Ok(text) => say(text.trim_end()),
        Err(e) => say(&ui::red(&format!("  {e}"))),
    }
    term::refresh_widgets();
}

pub fn agent_notice(result: Result<String>) {
    match result {
        Ok(message) => say(&message
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .collect::<String>()),
        Err(error) => say(&ui::failure(&error.to_string())),
    }
}

fn say(text: &str) {
    term::note(&format!("{text}\n"));
}

/// The slash command in `line`, if it is one. `/tmp/x is broken` is a prompt, not a command.
fn slash_command(line: &str) -> Option<&str> {
    let word = line.split_whitespace().next()?;
    (word.starts_with('/') && !word[1..].contains('/')).then_some(word)
}

/// `/key <provider> <key>` with the key hidden, for the echo line and the history.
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
