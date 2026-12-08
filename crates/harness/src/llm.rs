//! Model backend: every provider goes through `pi_ai::stream`. Message conversion happens here.

use crate::providers;
use anyhow::{Context as _, Result, bail};
use futures::StreamExt;
use pi_ai::auth::ResolvedAuth;
use pi_ai::auth::resolve::{AuthOverrides, AuthResolver};
use pi_ai::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, Message, Model, StopReason,
    StreamOptions, ThinkingLevel, Tool, ToolCall, ToolResultMessage,
};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct Reply {
    pub content: Vec<Value>,
    pub usage: pi_ai::Usage,
}

pub struct Llm {
    runtime: &'static Runtime,
    resolver: AuthResolver,
    model: Model,
}

impl Llm {
    /// Credentials are looked up per request, so a session can start before signing in.
    pub fn new(model: Model, resolver: AuthResolver) -> Self {
        Self {
            runtime: providers::runtime(),
            resolver,
            model,
        }
    }

    /// Err with a sign-in hint when the model's provider has no credentials.
    pub fn check(&self) -> Result<()> {
        self.runtime.block_on(self.auth()).map(drop)
    }

    /// `provider/id`.
    pub fn name(&self) -> String {
        format!("{}/{}", self.model.provider, self.model.id)
    }

    pub fn provider(&self) -> &str {
        &self.model.provider
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    async fn auth(&self) -> Result<ResolvedAuth> {
        let (provider, id) = (&self.model.provider, &self.model.id);
        self.resolver
            .resolve_for_model(provider, id, &AuthOverrides::default())
            .await?
            .with_context(|| {
                format!(
                    "not signed in to `{provider}`: type /login or /key in the chat, \
                     or run `harness login {provider}`"
                )
            })
    }

    pub fn complete(
        &self,
        system: &str,
        messages: &[Value],
        tools: &[Value],
        cancel: &CancellationToken,
        mut on_text: impl FnMut(&str) -> Result<()>,
    ) -> Result<Reply> {
        let context = Context {
            system_prompt: Some(system.to_owned()),
            messages: to_messages(messages, &self.model),
            tools: tools.iter().map(to_tool).collect(),
        };
        let message: Result<AssistantMessage> = self.runtime.block_on(async {
            let auth = self.auth().await?;
            let mut model = self.model.clone();
            if let Some(base_url) = auth.auth.base_url {
                model.base_url = base_url;
            }
            let options = StreamOptions {
                api_key: auth.auth.api_key,
                cancel: cancel.clone(),
                headers: auth.auth.headers,
                env: auth.env.unwrap_or_default(),
                reasoning: self.model.reasoning.then_some(ThinkingLevel::Medium),
                ..StreamOptions::default()
            };
            let mut events = pi_ai::stream(&model, &context, options);
            while let Some(event) = events.next().await {
                if let AssistantMessageEvent::TextDelta { delta, .. } = &event {
                    on_text(delta)?;
                }
                if let Some(message) = event.final_message() {
                    return Ok(message.clone());
                }
            }
            bail!("provider stream ended without a final message")
        });
        let message = message?;
        if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
            bail!(
                "{}",
                message
                    .error_message
                    .as_deref()
                    .unwrap_or("model request failed")
            );
        }
        let content = message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(json!({ "type": "text", "text": text })),
                ContentBlock::Thinking {
                    thinking,
                    thinking_signature,
                    redacted,
                } => Some(json!({
                    "type": "thinking",
                    "thinking": thinking,
                    "thinking_signature": thinking_signature,
                    "redacted": redacted,
                })),
                ContentBlock::ToolCall(call) => {
                    Some(json!({ "type": "tool_use", "id": call.id, "name": call.name, "input": call.arguments }))
                }
                _ => None,
            })
            .collect();
        Ok(Reply {
            content,
            usage: message.usage,
        })
    }
}

fn to_tool(definition: &Value) -> Tool {
    Tool::new(
        definition["name"].as_str().unwrap_or_default(),
        definition["description"].as_str().unwrap_or_default(),
        definition["input_schema"].clone(),
    )
}

/// Converts the agent loop's Anthropic-shaped messages. A tool result takes its tool name from
/// the call it answers, since providers address results by name.
fn to_messages(messages: &[Value], model: &Model) -> Vec<Message> {
    let mut names = std::collections::HashMap::new();
    let mut converted = Vec::new();
    for message in messages {
        match message["role"].as_str() {
            Some("user") => match &message["content"] {
                Value::String(text) => converted.push(Message::user(text)),
                Value::Array(blocks) => {
                    // Tool results, then any text the user sent mid-turn (steering).
                    for block in blocks.iter().filter(|b| b["type"] != "text") {
                        let id = block["tool_use_id"].as_str().unwrap_or_default().to_owned();
                        converted.push(Message::ToolResult(ToolResultMessage {
                            tool_name: names.get(&id).cloned().unwrap_or_default(),
                            tool_call_id: id,
                            content: vec![ContentBlock::text(
                                block["content"].as_str().unwrap_or_default(),
                            )],
                            is_error: block["is_error"].as_bool().unwrap_or(false),
                            ..ToolResultMessage::default()
                        }));
                    }
                    for block in blocks.iter().filter(|b| b["type"] == "text") {
                        converted.push(Message::user(block["text"].as_str().unwrap_or_default()));
                    }
                }
                _ => {}
            },
            Some("assistant") => {
                let mut content = Vec::new();
                for block in message["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => content.push(ContentBlock::text(
                            block["text"].as_str().unwrap_or_default(),
                        )),
                        Some("thinking") => content.push(ContentBlock::Thinking {
                            thinking: block["thinking"].as_str().unwrap_or_default().to_owned(),
                            thinking_signature: block["thinking_signature"]
                                .as_str()
                                .map(str::to_owned),
                            redacted: block["redacted"].as_bool().unwrap_or(false),
                        }),
                        Some("tool_use") => {
                            let call = ToolCall {
                                id: block["id"].as_str().unwrap_or_default().to_owned(),
                                name: block["name"].as_str().unwrap_or_default().to_owned(),
                                arguments: block["input"].as_object().cloned().unwrap_or_default(),
                                ..ToolCall::default()
                            };
                            names.insert(call.id.clone(), call.name.clone());
                            content.push(ContentBlock::ToolCall(call));
                        }
                        _ => {}
                    }
                }
                converted.push(Message::Assistant(AssistantMessage {
                    content,
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    stop_reason: StopReason::Stop,
                    ..AssistantMessage::default()
                }));
            }
            _ => {}
        }
    }
    converted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_results_keep_the_id_and_name_of_their_call() {
        let model = pi_ai::models::builtin_models()
            .iter()
            .find(|model| model.provider == "anthropic" && model.id == "claude-sonnet-5-5")
            .expect("model is in the builtin catalog")
            .clone();
        let messages = [
            json!({ "role": "user", "content": "read a.txt" }),
            json!({ "role": "assistant", "content": [
                { "type": "tool_use", "id": "call_1", "name": "read_file", "input": { "path": "a.txt" } }
            ] }),
            json!({ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "call_1", "content": "hello", "is_error": false }
            ] }),
        ];
        let converted = to_messages(&messages, &model);
        let Message::ToolResult(result) = &converted[2] else {
            panic!("expected a tool result")
        };
        assert_eq!(result.tool_call_id, "call_1");
        assert_eq!(result.tool_name, "read_file");
        assert_eq!(result.content, vec![ContentBlock::text("hello")]);
    }

    #[test]
    fn steering_text_follows_the_tool_results() {
        let model = pi_ai::models::builtin_models()
            .iter()
            .find(|model| model.provider == "anthropic" && model.id == "claude-sonnet-5-5")
            .expect("model is in the builtin catalog")
            .clone();
        let messages = [
            json!({ "role": "user", "content": "go" }),
            json!({ "role": "assistant", "content": [
                { "type": "tool_use", "id": "call_1", "name": "bash", "input": { "command": "ls" } }
            ] }),
            json!({ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "call_1", "content": "a", "is_error": false },
                { "type": "text", "text": "also check b" }
            ] }),
        ];
        let converted = to_messages(&messages, &model);
        assert_eq!(converted.len(), 4);
        assert!(matches!(converted[2], Message::ToolResult(_)));
        assert!(matches!(converted[3], Message::User(_)));
    }

    #[test]
    fn thinking_blocks_round_trip_with_signature() {
        let model = pi_ai::models::builtin_models()
            .iter()
            .find(|model| model.provider == "anthropic" && model.id == "claude-sonnet-5-5")
            .expect("model is in the builtin catalog")
            .clone();
        let messages = [json!({
            "role": "assistant",
            "content": [{
                "type": "thinking",
                "thinking": "step 1",
                "thinking_signature": "sig-123",
                "redacted": false
            }]
        })];
        let converted = to_messages(&messages, &model);
        let Message::Assistant(msg) = &converted[0] else {
            panic!("expected an assistant message")
        };
        assert_eq!(
            msg.content,
            vec![ContentBlock::Thinking {
                thinking: "step 1".into(),
                thinking_signature: Some("sig-123".into()),
                redacted: false,
            }]
        );
    }
}
