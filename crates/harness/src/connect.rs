//! Signing in from the chat: `/login` (browser or device login), `/key` (API key), and
//! `/model`. Each opens a picker for anything missing, then switches to a model that can run.

use crate::{
    agent::Agent,
    interrupt,
    llm::{self, Llm},
    models, providers, term,
};
use anyhow::{Result, bail};
use hypo_core::ui;
use pi_ai::ModelRegistry;

/// `/login [provider]`.
pub fn login(agent: &mut Agent, registry: &mut ModelRegistry, arg: &str) -> Result<()> {
    let choices = providers::login_providers();
    let Some(provider) = pick(arg, "Sign in with", &choices) else {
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
        Ok(()) => {
            providers::refresh_provider(registry, &provider);
            use_provider(agent, registry, &provider, &format!("Signed in to {name}"))
        }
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
    let Some(provider) = pick(provider, "Add an API key for", &choices) else {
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

/// `/model [name]`: switch directly, or pick from the models of every connected provider.
pub fn model(agent: &mut Agent, registry: &ModelRegistry, arg: &str) -> Result<()> {
    let model = if arg.is_empty() {
        let (choices, initial) = model_choices(agent, registry);
        let Some(id) = term::select(MODEL_TITLE, choices, initial, "") else {
            return Ok(());
        };
        providers::select_model(registry, &id)?
    } else {
        providers::select_model(registry, arg)?
    };
    let thinking = agent.llm.thinking();
    agent.llm = Llm::new(model, providers::resolver(registry));
    agent.llm.set_thinking(thinking);
    providers::remember_model(&agent.llm.name());
    agent.sync_status();
    let note = match agent.llm.check() {
        Ok(()) => String::new(),
        Err(_) => format!(" · {}", ui::yellow("not signed in, try /login or /key")),
    };
    say(&format!(
        "  {}{note}",
        ui::success(&format!("Using {}", ui::bold(&agent.llm.name())))
    ));
    Ok(())
}

const MODEL_TITLE: &str = "Select model";
const THINK_TITLE: &str = "Thinking level";

/// The `/model` picker: the whole catalog, connected providers first; picking one that is
/// not signed in switches to it and says so.
fn model_choices(agent: &Agent, registry: &ModelRegistry) -> (Vec<term::Choice>, usize) {
    let connected = providers::connected(registry.providers().iter().map(String::as_str));
    let current = agent.llm.name();
    let mut all = registry.models();
    all.sort_by_key(|model| !connected.contains(&model.provider));
    let choices: Vec<term::Choice> = all
        .into_iter()
        .map(|model| {
            let id = format!("{}/{}", model.provider, model.id);
            let note = models::note(model, connected.contains(&model.provider), id == current);
            term::Choice {
                label: id.clone(),
                id,
                note,
            }
        })
        .collect();
    let initial = choices.iter().position(|c| c.id == current).unwrap_or(0);
    (choices, initial)
}

/// The `/think` picker: every level with what it is for, the current one marked.
fn think_choices(agent: &Agent) -> (Vec<term::Choice>, usize) {
    let current = agent.llm.thinking();
    let choices = llm::THINKING_LEVELS
        .iter()
        .map(|&(lvl, name, desc)| term::Choice {
            id: name.to_owned(),
            label: name.to_owned(),
            note: if lvl == current {
                format!("{desc} · current")
            } else {
                desc.to_owned()
            },
        })
        .collect();
    let initial = llm::THINKING_LEVELS
        .iter()
        .position(|&(lvl, _, _)| lvl == current)
        .unwrap_or(3);
    (choices, initial)
}

/// Capture both pickers so they can open mid-turn, while the agent holds the session.
pub fn capture_live_pickers(agent: &Agent, registry: &ModelRegistry) {
    let (choices, initial) = model_choices(agent, registry);
    term::set_live_picker("/model", MODEL_TITLE, choices, initial);
    let (choices, initial) = think_choices(agent);
    term::set_live_picker("/think", THINK_TITLE, choices, initial);
}

/// `/think [level]`: pick a reasoning effort level, or set it directly.
pub fn think(agent: &mut Agent, arg: &str) -> Result<()> {
    let current = agent.llm.thinking();
    let level = if arg.is_empty() {
        let (choices, initial) = think_choices(agent);
        let Some(id) = term::select(THINK_TITLE, choices, initial, "") else {
            return Ok(());
        };
        llm::parse_thinking(&id).unwrap_or(current)
    } else {
        match llm::parse_thinking(arg) {
            Some(lvl) => lvl,
            None => bail!(
                "unknown thinking level `{arg}`; expected one of: off, minimal, low, medium, high, xhigh, max"
            ),
        }
    };
    agent.llm.set_thinking(level);
    let name = llm::thinking_name(level);
    providers::remember_thinking(name);
    agent.sync_status();
    let note = if !agent.llm.model().reasoning {
        format!(
            " · {}",
            ui::dim("current model does not advertise reasoning")
        )
    } else {
        String::new()
    };
    say(&format!(
        "  {}{note}",
        ui::success(&format!("Thinking set to {}", ui::bold(name)))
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
        let thinking = agent.llm.thinking();
        agent.llm = Llm::new(model.clone(), providers::resolver(registry));
        agent.llm.set_thinking(thinking);
        providers::remember_model(&agent.llm.name());
        agent.sync_status();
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

/// `arg` when it names a choice (or uniquely starts one), else a picker filtered by `arg`.
/// Connected providers are listed first. `None` when the user cancels.
fn pick(arg: &str, title: &str, choices: &[(String, String)]) -> Option<String> {
    let starting: Vec<&String> = choices
        .iter()
        .map(|(id, _)| id)
        .filter(|id| id.starts_with(arg))
        .collect();
    match starting.as_slice() {
        _ if choices.iter().any(|(id, _)| id == arg) => return Some(arg.to_owned()),
        [id] if !arg.is_empty() => return Some((*id).clone()),
        _ => {}
    }
    let connected = providers::connected(choices.iter().map(|(id, _)| id.as_str()));
    let mut rows: Vec<term::Choice> = choices
        .iter()
        .map(|(id, about)| term::Choice {
            id: id.clone(),
            label: id.clone(),
            note: if connected.contains(id) {
                format!("{about} · ✓ connected")
            } else {
                about.clone()
            },
        })
        .collect();
    rows.sort_by_key(|row| !connected.contains(&row.id));
    term::select(title, rows, 0, arg)
}

fn say(text: &str) {
    term::note(&format!("{text}\n"));
}
