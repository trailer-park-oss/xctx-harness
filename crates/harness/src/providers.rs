//! Catalog, logins, and credentials come from pi-ai. Nothing here names a provider.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use crate::term;
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::FutureExt;
use hypo_core::store::data_dir;
use hypo_core::ui;
use pi_ai::auth::oauth::{builtin_oauth, builtin_oauth_providers, open_browser};
use pi_ai::auth::resolve::{AuthOverrides, AuthResolver};
use pi_ai::auth::store::FileCredentialStore;
use pi_ai::auth::{
    ApiKeyCredential, AuthError, AuthEvent, AuthInteraction, AuthPrompt, AuthResult, Credential,
    CredentialStore, LoginOptions, UpdateFn,
};
use pi_ai::model_lists::{AccountModelList, ModelListContext, Personalized};
use pi_ai::{Model, ModelRegistry};
use std::time::Duration;
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;

/// One runtime for the process: pooled HTTP connections outlive each call.
pub fn runtime() -> &'static Runtime {
    static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
        Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime starts")
    });
    &RUNTIME
}

pub fn registry() -> ModelRegistry {
    let (mut registry, error) = ModelRegistry::load_lenient(&data_dir().join("models.json"));
    if let Some(error) = error {
        eprintln!("warning: {error}");
    }
    refresh_connected(&mut registry);
    ensure_cursor_auto(&mut registry);
    registry
}

/// Fetch live account model lists (for example Cursor's full model list) for connected providers.
/// Failures and timeouts are ignored so offline or slow networks fall back to the bundled catalog.
pub fn refresh_connected(registry: &mut ModelRegistry) {
    let providers: Vec<String> = connected(registry.providers().iter().map(String::as_str))
        .into_iter()
        .filter(|p| AccountModelList::for_provider(p).is_some())
        .collect();
    for provider in providers {
        refresh_provider(registry, &provider);
    }
}

pub fn refresh_provider(registry: &mut ModelRegistry, provider: &str) {
    let Some(list) = AccountModelList::for_provider(provider) else {
        return;
    };
    let catalog = registry.provider_models(provider);
    let Some(sample_id) = catalog.first().map(|m| m.id.clone()) else {
        return;
    };
    let resolver = resolver(registry);
    let fetched = runtime().block_on(async {
        let auth = resolver
            .resolve_for_model(provider, &sample_id, &AuthOverrides::default())
            .await
            .ok()??;
        let mut ctx = ModelListContext::new(auth.auth.api_key);
        ctx.base_url = auth.auth.base_url;
        tokio::time::timeout(Duration::from_secs(5), list.personalize(catalog, &ctx))
            .await
            .ok()?
            .ok()
    });
    if let Some(Personalized::Models(models)) = fetched
        && !models.is_empty()
    {
        registry.replace_provider_models(provider, models);
    }
    if provider == "cursor" {
        ensure_cursor_auto(registry);
    }
}

/// Cursor's "auto" router is selectable on every Cursor account; ensure it is always in the catalog.
fn ensure_cursor_auto(registry: &mut ModelRegistry) {
    if registry.find("cursor", "auto").is_some() {
        return;
    }
    let Some(template) = registry.provider_models("cursor").into_iter().next() else {
        return;
    };
    registry.upsert(Model {
        id: "auto".into(),
        name: "Auto".into(),
        reasoning: true,
        input: vec!["text".into(), "image".into()],
        context_window: 200_000,
        max_tokens: 64_000,
        compat: Some(serde_json::json!({
            "cursorModel": "default",
            "cursorSlug": "default"
        })),
        ..template
    });
}

/// The model the user last switched to (`provider/id`), so a restart resumes it.
pub fn last_model() -> Option<String> {
    let text = std::fs::read_to_string(data_dir().join("last-model")).ok()?;
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub fn remember_model(name: &str) {
    if let Err(error) = std::fs::write(data_dir().join("last-model"), format!("{name}\n")) {
        eprintln!("warning: could not save the model choice: {error}");
    }
}

/// The thinking level the user last picked (`off`, `low`, `medium`, `high`, …).
pub fn last_thinking() -> Option<String> {
    let text = std::fs::read_to_string(data_dir().join("last-thinking")).ok()?;
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub fn remember_thinking(name: &str) {
    if let Err(error) = std::fs::write(data_dir().join("last-thinking"), format!("{name}\n")) {
        eprintln!("warning: could not save the thinking level: {error}");
    }
}

/// `pattern` is `provider/id`, an exact model id, or a substring of an id or name.
pub fn select_model(registry: &ModelRegistry, pattern: &str) -> Result<Model> {
    registry
        .resolve(pattern, None)
        .cloned()
        .with_context(|| format!("unknown model `{pattern}`"))
}

fn credentials() -> Arc<FileCredentialStore> {
    Arc::new(FileCredentialStore::new(data_dir().join("auth.json")))
}

pub fn resolver(registry: &ModelRegistry) -> AuthResolver {
    let resolver = AuthResolver::new(credentials(), Arc::new(|id: &str| builtin_oauth(id)));
    resolver.set_provider_configs(registry.auth_configs());
    resolver
}

/// Run `provider`'s browser or device login and save the credential. Prompts go through
/// the chat prompt when it is running, stdin otherwise. Cancelling `cancel` aborts.
pub fn login(provider: &str, cancel: CancellationToken) -> Result<()> {
    let oauth = builtin_oauth(provider)
        .with_context(|| format!("no login flow for provider `{provider}`"))?;
    let runtime = runtime();
    let credential = runtime.block_on(oauth.login(&Prompter, &LoginOptions::default(), cancel))?;
    save(runtime, provider, Credential::OAuth(credential))
}

/// Save an API key for `provider` in `auth.json`.
pub fn save_key(provider: &str, key: &str) -> Result<()> {
    let credential = Credential::ApiKey(ApiKeyCredential {
        key: Some(key.to_owned()),
        env: None,
    });
    save(runtime(), provider, credential)
}

fn save(runtime: &Runtime, provider: &str, credential: Credential) -> Result<()> {
    let update: UpdateFn =
        Box::new(move |_| async move { Ok::<_, AuthError>(Some(credential)) }.boxed());
    runtime.block_on(credentials().update(provider, update))?;
    Ok(())
}

/// The `providers` that have a saved credential or an API key in the environment.
pub fn connected<'a>(providers: impl IntoIterator<Item = &'a str>) -> HashSet<String> {
    let store = credentials();
    providers
        .into_iter()
        .filter(|id| {
            pi_ai::get_env_api_key(id).is_some()
                || matches!(runtime().block_on(store.read(id)), Ok(Some(_)))
        })
        .map(str::to_owned)
        .collect()
}

/// Providers with a browser or device login: `(id, display name)`.
pub fn login_providers() -> Vec<(String, String)> {
    builtin_oauth_providers()
        .into_iter()
        .map(|(id, oauth)| (id, oauth.name().to_owned()))
        .collect()
}

/// Providers that take an API key: `(id, environment variable it is usually read from)`.
pub fn key_providers(registry: &ModelRegistry) -> Vec<(String, String)> {
    registry
        .providers()
        .into_iter()
        .filter_map(|id| {
            let env = pi_ai::env::api_key_env_vars(&id).last()?;
            Some((id, (*env).to_owned()))
        })
        .collect()
}

/// Login UI on top of `term`: questions in the prompt, links opened in the browser.
struct Prompter;

#[async_trait]
impl AuthInteraction for Prompter {
    async fn prompt(&self, prompt: AuthPrompt, cancel: CancellationToken) -> AuthResult<String> {
        // A callback (for example the browser redirect) can win the race; then withdraw the question.
        let answer = tokio::task::spawn_blocking(move || match prompt {
            AuthPrompt::Select { message, options } => {
                let choices = options
                    .into_iter()
                    .map(|option| term::Choice {
                        id: option.id,
                        label: option.label,
                        note: String::new(),
                    })
                    .collect();
                term::select(&message, choices, 0, "")
            }
            AuthPrompt::Secret {
                message,
                placeholder,
            } => term::ask(&with_hint(message, placeholder), true),
            AuthPrompt::Text {
                message,
                placeholder,
            }
            | AuthPrompt::ManualCode {
                message,
                placeholder,
            } => term::ask(&with_hint(message, placeholder), false),
        });
        tokio::select! {
            answer = answer => answer.ok().flatten().ok_or(AuthError::Cancelled),
            () = cancel.cancelled() => {
                term::cancel_ask();
                Err(AuthError::Cancelled)
            }
        }
    }

    fn notify(&self, event: AuthEvent) {
        let say = |text: String| term::note(&format!("  {text}\n"));
        match event {
            AuthEvent::AuthUrl { url, instructions } => {
                say(format!(
                    "Opening your browser to sign in. If it does not open, visit:\n  {}",
                    ui::cyan(&url)
                ));
                open_browser(&url);
                if let Some(instructions) = instructions {
                    say(ui::dim(&instructions));
                }
            }
            AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                ..
            } => {
                say(format!(
                    "Enter code {} at {}",
                    ui::bold(&user_code),
                    ui::cyan(&verification_uri)
                ));
                open_browser(&verification_uri);
            }
            AuthEvent::Info { message, .. } => say(message),
            AuthEvent::Progress { message } => say(ui::dim(&message)),
        }
    }
}

fn with_hint(message: String, placeholder: Option<String>) -> String {
    match placeholder {
        Some(hint) => format!("{message} ({hint})"),
        None => message,
    }
}
