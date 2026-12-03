//! Catalog, logins, and credentials come from pi-ai. Nothing here names a provider.

use std::io::BufRead;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::FutureExt;
use hypo_core::store::data_dir;
use pi_ai::auth::oauth::builtin_oauth;
use pi_ai::auth::resolve::AuthResolver;
use pi_ai::auth::store::FileCredentialStore;
use pi_ai::auth::{
    AuthError, AuthEvent, AuthInteraction, AuthPrompt, AuthResult, Credential, CredentialStore,
    LoginOptions, UpdateFn,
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

pub fn login(provider: &str) -> Result<()> {
    let oauth = builtin_oauth(provider)
        .with_context(|| format!("no login flow for provider `{provider}`"))?;
    let runtime = runtime()?;
    let credential = runtime.block_on(oauth.login(
        &Terminal,
        &LoginOptions::default(),
        CancellationToken::new(),
    ))?;
    let store = credentials();
    let update: UpdateFn = Box::new(move |_| {
        let stored = Credential::OAuth(credential);
        async move { Ok::<_, AuthError>(Some(stored)) }.boxed()
    });
    runtime.block_on(store.update(provider, update))?;
    eprintln!("Saved {provider} login to {}", store.path().display());
    Ok(())
}

struct Terminal;

#[async_trait]
impl AuthInteraction for Terminal {
    async fn prompt(&self, prompt: AuthPrompt, _cancel: CancellationToken) -> AuthResult<String> {
        match prompt {
            AuthPrompt::Select { message, options } => {
                eprintln!("{message}");
                for (index, option) in options.iter().enumerate() {
                    eprintln!("  {}. {}", index + 1, option.label);
                }
                let line = read_line(&format!("Enter number (1-{}): ", options.len()))?;
                let choice = line
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|number| (1..=options.len()).contains(number))
                    .ok_or_else(|| AuthError::other("Invalid selection"))?;
                Ok(options[choice - 1].id.clone())
            }
            AuthPrompt::Text {
                message,
                placeholder,
            }
            | AuthPrompt::Secret {
                message,
                placeholder,
            }
            | AuthPrompt::ManualCode {
                message,
                placeholder,
            } => {
                let hint = placeholder
                    .map(|hint| format!(" ({hint})"))
                    .unwrap_or_default();
                read_line(&format!("{message}{hint}: "))
            }
        }
    }

    fn notify(&self, event: AuthEvent) {
        match event {
            AuthEvent::AuthUrl { url, instructions } => {
                eprintln!("Open this URL in your browser:\n{url}");
                if let Some(instructions) = instructions {
                    eprintln!("{instructions}");
                }
            }
            AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                ..
            } => {
                eprintln!("Open {verification_uri} and enter code {user_code}");
            }
            AuthEvent::Info { message, .. } | AuthEvent::Progress { message } => {
                eprintln!("{message}")
            }
        }
    }
}

fn read_line(prompt: &str) -> AuthResult<String> {
    eprint!("{prompt}");
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|error| AuthError::other(error.to_string()))?;
    if line.is_empty() {
        return Err(AuthError::Cancelled);
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}
