//! Catalog, logins, and credentials come from pi-ai. Nothing here names a provider.

use std::sync::Arc;

use crate::term;
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::FutureExt;
use hypo_core::store::data_dir;
use hypo_core::ui;
use pi_ai::auth::oauth::{builtin_oauth, builtin_oauth_providers, open_browser};
use pi_ai::auth::resolve::AuthResolver;
use pi_ai::auth::store::FileCredentialStore;
use pi_ai::auth::{
    ApiKeyCredential, AuthError, AuthEvent, AuthInteraction, AuthPrompt, AuthResult, Credential,
    CredentialStore, LoginOptions, UpdateFn,
};
use pi_ai::{Model, ModelRegistry};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;

pub fn runtime() -> Result<Runtime> {
    Ok(Builder::new_multi_thread().enable_all().build()?)
}

pub fn registry() -> ModelRegistry {
    let (registry, error) = ModelRegistry::load_lenient(&data_dir().join("models.json"));
    if let Some(error) = error {
        eprintln!("warning: {error}");
    }
    registry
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
    let runtime = runtime()?;
    let credential = runtime.block_on(oauth.login(&Prompter, &LoginOptions::default(), cancel))?;
    save(&runtime, provider, Credential::OAuth(credential))
}

/// Save an API key for `provider` in `auth.json`.
pub fn save_key(provider: &str, key: &str) -> Result<()> {
    let credential = Credential::ApiKey(ApiKeyCredential {
        key: Some(key.to_owned()),
        env: None,
    });
    save(&runtime()?, provider, credential)
}

fn save(runtime: &Runtime, provider: &str, credential: Credential) -> Result<()> {
    let update: UpdateFn =
        Box::new(move |_| async move { Ok::<_, AuthError>(Some(credential)) }.boxed());
    runtime.block_on(credentials().update(provider, update))?;
    Ok(())
}

/// Whether `provider` has a saved credential or an API key in the environment.
pub fn connected(provider: &str) -> bool {
    let saved = runtime()
        .ok()
        .and_then(|runtime| runtime.block_on(credentials().read(provider)).ok())
        .flatten()
        .is_some();
    saved || pi_ai::get_env_api_key(provider).is_some()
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
        let (question, secret, options) = match prompt {
            AuthPrompt::Select { message, options } => {
                for (index, option) in options.iter().enumerate() {
                    term::note(&format!(
                        "    {} {}\n",
                        ui::dim(&format!("{}.", index + 1)),
                        option.label
                    ));
                }
                (format!("{message} [1-{}]", options.len()), false, options)
            }
            AuthPrompt::Secret {
                message,
                placeholder,
            } => (with_hint(message, placeholder), true, Vec::new()),
            AuthPrompt::Text {
                message,
                placeholder,
            }
            | AuthPrompt::ManualCode {
                message,
                placeholder,
            } => (with_hint(message, placeholder), false, Vec::new()),
        };
        loop {
            // A callback (for example the browser redirect) can win the race; then withdraw the question.
            let asked = question.clone();
            let answer = tokio::select! {
                answer = tokio::task::spawn_blocking(move || term::ask(&asked, secret)) => answer.ok().flatten(),
                () = cancel.cancelled() => {
                    term::cancel_ask();
                    return Err(AuthError::Cancelled);
                }
            };
            let answer = answer.ok_or(AuthError::Cancelled)?;
            if options.is_empty() {
                return Ok(answer);
            }
            match answer.parse::<usize>() {
                Ok(n) if (1..=options.len()).contains(&n) => return Ok(options[n - 1].id.clone()),
                _ => term::note(&format!(
                    "  {}\n",
                    ui::dim(&format!("Type a number from 1 to {}.", options.len()))
                )),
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
