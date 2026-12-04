//! The interactive session: the prompt loop and slash commands. Help and Tab completion
//! are generated from `COMMANDS`, so a new command is one entry and one function.

use crate::{
    agent::Agent,
    connect, models, providers,
    term::{self, Submit},
};
use anyhow::Result;
use hypo_core::{store, ui};
use pi_ai::ModelRegistry;
use std::{os::unix::fs::PermissionsExt, path::Path};

/// What a command sees.
struct Session<'a> {
    agent: &'a mut Agent,
    registry: &'a ModelRegistry,
}

struct Command {
    name: &'static str,
    about: &'static str,
    /// `Ok(false)` ends the session.
    run: fn(&mut Session, &str) -> Result<bool>,
}

const COMMANDS: &[Command] = &[
    Command {
        name: "/help",
        about: "show this help",
        run: |_, _| help(),
    },
    Command {
        name: "/login",
        about: "sign in with a provider account (for example Cursor)",
        run: |s, arg| connect::login(s.agent, s.registry, arg).map(|()| true),
    },
    Command {
        name: "/key",
        about: "add an API key (for example Anthropic)",
        run: |s, arg| connect::key(s.agent, s.registry, arg).map(|()| true),
    },
    Command {
        name: "/model",
        about: "pick a model, or `/model <name>` to switch",
        run: |s, arg| connect::model(s.agent, s.registry, arg).map(|()| true),
    },
    Command {
        name: "/status",
        about: "show the model, its price, and what this session has used",
        run: |s, _| status(s.agent),
    },
    Command {
        name: "/clear",
        about: "forget the conversation",
        run: |s, _| {
            s.agent.clear();
            say(&ui::dim("  conversation cleared"));
            Ok(true)
        },
    },
    Command {
        name: "/exit",
        about: "quit (also Ctrl-D)",
        run: |_, _| Ok(false),
    },
];

const KEYS: &str = "While the agent works:
Enter   steer: the message joins the current turn at its next step
Tab     queue: the message runs as a new prompt after the turn
Esc     interrupt the model or the running command (also Ctrl-C)

At the prompt: arrows for history, Tab completes a command, Ctrl-J adds a line,
Ctrl-A/E start/end, Ctrl-U/W delete to start/word, Ctrl-C clears (twice quits).";

pub fn run(agent: &mut Agent, registry: &ModelRegistry) -> Result<()> {
    let history_path = store::data_dir().join("history");
    let names = COMMANDS.iter().map(|command| command.name).collect();
    let prompts = term::start(load_history(&history_path), names)?;
    let mut session = Session { agent, registry };
    while !term::exiting() {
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
        let result = match slash_command(&line) {
            Some(name) => match COMMANDS.iter().find(|command| command.name == name) {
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
            None => {
                let done = session.agent.turn(&line).map(|_| true);
                term::requeue_steer();
                done
            }
        };
        match result {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => say(&format!("  {}", ui::failure(&format!("{error:#}")))),
        }
    }
    save_history(&history_path, &term::stop());
    Ok(())
}

fn help() -> Result<bool> {
    for command in COMMANDS {
        say(&format!(
            "  {} {}",
            ui::accent(&ui::pad(command.name, 7)),
            ui::dim(command.about)
        ));
    }
    say("");
    for line in KEYS.lines() {
        say(&format!("  {}", ui::dim(line)));
    }
    Ok(true)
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
