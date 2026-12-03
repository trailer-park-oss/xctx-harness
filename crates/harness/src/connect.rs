//! Signing in from the chat: `/login` (browser or device login), `/key` (API key), and
//! `/model`. Each asks for anything missing, then switches to a model that can run.

use crate::{agent::Agent, interrupt, llm::Llm, providers, term};
use anyhow::Result;
use hypo_core::ui;
use pi_ai::ModelRegistry;

/// `/login [provider]`.
pub fn login(agent: &mut Agent, registry: &ModelRegistry, arg: &str) -> Result<()> {
    let choices = providers::login_providers();
    let Some(provider) = pick(arg, "Sign in with which provider?", &choices) else {
        return Ok(());
    };
    let name = choices
        .iter()
        .find(|(id, _)| *id == provider)
        .map_or(provider.clone(), |(_, name)| name.clone());
    let cancel = interrupt::begin();
    term::set_busy(Some(&format!("Waiting for {name} sign-in…")));
    let result = providers::login(&provider, cancel.clone());
    term::set_busy(None);
    interrupt::end();
    term::requeue_steer();
    match result {
        Ok(()) => use_provider(agent, registry, &provider, &format!("Signed in to {name}")),
        Err(_) if cancel.is_cancelled() => {
            say(&ui::dim("  Sign-in cancelled."));
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// `/key [provider] [key]`. A key typed into the prompt is masked and kept out of history.
pub fn key(agent: &mut Agent, registry: &ModelRegistry, arg: &str) -> Result<()> {
    let (provider, key) = arg.split_once(' ').unwrap_or((arg, ""));
    let choices = providers::key_providers(registry);
    let Some(provider) = pick(provider, "Add an API key for which provider?", &choices) else {
        return Ok(());
    };
    let key = match key.trim() {
        "" => match term::ask(&format!("Paste the {provider} API key (hidden)"), true) {
            Some(key) if !key.is_empty() => key,
            _ => {
                say(&ui::dim("  No key saved."));
                return Ok(());
            }
        },
        key => key.to_owned(),
    };
    providers::save_key(&provider, &key)?;
    use_provider(
        agent,
        registry,
        &provider,
        &format!("Saved the {provider} key"),
    )
}

/// `/model [name]`.
pub fn model(agent: &mut Agent, registry: &ModelRegistry, arg: &str) -> Result<()> {
    if arg.is_empty() {
        let status = match agent.llm.check() {
            Ok(()) => ui::green("ready"),
            Err(_) => ui::yellow("not signed in · /login or /key"),
        };
        say(&format!("  {} {status}", ui::bold(&agent.llm.name())));
        say(&ui::dim(
            "  `/model <name>` switches; names match `provider/id` or part of an id.",
        ));
        return Ok(());
    }
    agent.llm = Llm::new(
        providers::select_model(registry, arg)?,
        providers::resolver(registry),
    )?;
    let ready = agent.llm.check().is_ok();
    let note = if ready {
        String::new()
    } else {
        format!(" · {}", ui::yellow("not signed in, try /login or /key"))
    };
    say(&format!(
        "  {}{note}",
        ui::success(&format!("Using {}", ui::bold(&agent.llm.name())))
    ));
    Ok(())
}

/// After signing in to `provider`: keep the current model if it works, otherwise move to
/// `provider`'s default model so the next prompt runs.
fn use_provider(
    agent: &mut Agent,
    registry: &ModelRegistry,
    provider: &str,
    done: &str,
) -> Result<()> {
    if agent.llm.provider() != provider
        && agent.llm.check().is_err()
        && let Some(model) = default_model(registry, provider)
    {
        agent.llm = Llm::new(model.clone(), providers::resolver(registry))?;
    }
    let now = match agent.llm.check() {
        Ok(()) => format!("using {}", ui::bold(&agent.llm.name())),
        Err(_) => format!("{} still needs a sign-in", agent.llm.name()),
    };
    say(&format!(
        "  {} {}",
        ui::success(done),
        ui::dim(&format!("· {now}"))
    ));
    Ok(())
}

/// ponytail: copied from pi-coding-agent's `DEFAULT_MODEL_PER_PROVIDER` for the common
/// providers; other providers fall back to the catalog's first match. Depend on that crate,
/// or move the table into pi-ai, if more are needed.
const DEFAULT_MODELS: &[(&str, &str)] = &[
    ("anthropic", "claude-opus-4-8"),
    ("openai", "gpt-6.2-sol"),
    ("openai-codex", "gpt-6.2-sol"),
    ("cursor", "claude-opus-5"),
    ("github-copilot", "gpt-6.1-sol"),
    ("google", "gemini-3.1-pro-preview"),
    ("xai", "grok-4.7"),
    ("openrouter", "moonshotai/kimi-k2.6"),
    ("deepseek", "deepseek-v4-pro"),
    ("mistral", "devstral-medium-latest"),
    ("kimi-coding", "kimi-for-coding"),
    ("meta", "muse-spark-1.3"),
    ("radius", "balanced"),
];

fn default_model<'a>(registry: &'a ModelRegistry, provider: &str) -> Option<&'a pi_ai::Model> {
    DEFAULT_MODELS
        .iter()
        .find(|(id, _)| *id == provider)
        .and_then(|(_, model)| registry.find(provider, model))
        .or_else(|| registry.resolve(&format!("{provider}/"), None))
}

/// `arg` if given, else a numbered list to choose from. Accepts a number, an id, or a
/// unique id prefix. `None` when the user cancels.
fn pick(arg: &str, question: &str, choices: &[(String, String)]) -> Option<String> {
    if choices.iter().any(|(id, _)| id == arg) {
        return Some(arg.to_owned());
    }
    if !arg.is_empty() {
        say(&ui::dim(&format!("  Unknown provider `{arg}`. Pick one:")));
    }
    let id_cols = choices
        .iter()
        .map(|(id, _)| ui::display_width(id))
        .max()
        .unwrap_or(0);
    say("");
    for (index, (id, about)) in choices.iter().enumerate() {
        let status = if providers::connected(id) {
            ui::green("✓ connected")
        } else {
            String::new()
        };
        say(&format!(
            "  {} {} {}  {status}",
            ui::dim(&format!("{:>2}.", index + 1)),
            ui::pad(id, id_cols),
            ui::dim(about),
        ));
    }
    loop {
        let answer = term::ask(&format!("{question} (number or name)"), false)?;
        if let Ok(n) = answer.parse::<usize>()
            && (1..=choices.len()).contains(&n)
        {
            return Some(choices[n - 1].0.clone());
        }
        let matches: Vec<&String> = choices
            .iter()
            .map(|(id, _)| id)
            .filter(|id| id.starts_with(answer.as_str()))
            .collect();
        match matches.as_slice() {
            [id] => return Some((*id).clone()),
            _ if choices.iter().any(|(id, _)| *id == answer) => return Some(answer),
            _ => say(&ui::dim(&format!(
                "  Type a number from 1 to {}, or a name from the list.",
                choices.len()
            ))),
        }
    }
}

fn say(text: &str) {
    term::note(&format!("{text}\n"));
}
