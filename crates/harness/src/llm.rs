//! Model backend: every provider goes through `pi_ai::stream`. Message conversion happens here.

use crate::providers;
use anyhow::{Context as _, Result, bail};
use futures::StreamExt;
use pi_ai::auth::ResolvedAuth;
use pi_ai::auth::resolve::{AuthOverrides, AuthResolver};
use pi_ai::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, Message, Model, StopReason,
    StreamOptions, ThinkingLevel, Tool, ToolCall, ToolResultMessage, UserContent, UserMessage,
};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct Reply {
    pub content: Vec<Value>,
    pub usage: pi_ai::Usage,
}

pub enum StreamDelta<'a> {
    Thinking(&'a str),
    Text(&'a str),
    /// The call failed transiently and starts over; drop any partial output.
    Retry,
}

/// The request did not fit the model's context window.
#[derive(Debug)]
pub struct ContextOverflow;

impl std::fmt::Display for ContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("context window full — use /compact or /clear")
    }
}

impl std::error::Error for ContextOverflow {}

/// Retries after a transient provider error that ended the stream.
const MAX_RETRIES: u32 = 2;

#[derive(Debug, PartialEq)]
enum Outcome {
    Overflow,
    Retry,
    Done,
}

/// What to do with a finished stream: map an overflow error, retry a transient error while
/// attempts remain and the user hasn't cancelled, or hand the message back as is.
fn classify(
    message: &AssistantMessage,
    context_window: u64,
    attempt: u32,
    cancelled: bool,
) -> Outcome {
    if message.stop_reason == StopReason::Error
        && pi_ai::is_context_overflow(message, Some(context_window))
    {
        Outcome::Overflow
    } else if attempt < MAX_RETRIES
        && !cancelled
        && pi_ai::retry::is_retryable_assistant_error(message)
    {
        Outcome::Retry
    } else {
        Outcome::Done
    }
}

pub const THINKING_LEVELS: &[(ThinkingLevel, &str, &str)] = &[
    (ThinkingLevel::Off, "off", "disable reasoning"),
    (
        ThinkingLevel::Minimal,
        "minimal",
        "fastest, lightest reasoning",
    ),
    (ThinkingLevel::Low, "low", "quick checks and simple tasks"),
    (ThinkingLevel::Medium, "medium", "balanced default"),
    (ThinkingLevel::High, "high", "deep multi-step reasoning"),
    (ThinkingLevel::Xhigh, "xhigh", "extended reasoning budget"),
    (ThinkingLevel::Max, "max", "maximum reasoning budget"),
];

pub fn thinking_name(level: ThinkingLevel) -> &'static str {
    THINKING_LEVELS
        .iter()
        .find(|(l, _, _)| *l == level)
        .map_or("medium", |(_, name, _)| name)
}

pub fn parse_thinking(input: &str) -> Option<ThinkingLevel> {
    match input.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "0" => Some(ThinkingLevel::Off),
        "minimal" | "min" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" | "med" | "default" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" | "extra" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

/// The cheaper model for delegated helpers, when `HARNESS_CHEAP_MODEL` names one that resolves
/// (`provider/id`, an id, or part of a name). `None` means: use the session's model.
pub fn cheap() -> Option<Llm> {
    let name = std::env::var("HARNESS_CHEAP_MODEL").ok()?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let registry = providers::registry();
    let model = providers::select_model(&registry, name).ok()?;
    Some(Llm::new(model, providers::resolver(&registry)))
}

pub struct Llm {
    runtime: &'static Runtime,
    resolver: AuthResolver,
    model: Model,
    thinking: ThinkingLevel,
    /// Stable for the process; providers route requests with the same id to the same prompt cache.
    session_id: String,
}

impl Llm {
    /// Credentials are looked up per request, so a session can start before signing in.
    pub fn new(model: Model, resolver: AuthResolver) -> Self {
        Self {
            runtime: providers::runtime(),
            resolver,
            model,
            thinking: ThinkingLevel::Medium,
            session_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    pub fn thinking(&self) -> ThinkingLevel {
        self.thinking
    }

    pub fn set_thinking(&mut self, level: ThinkingLevel) {
        self.thinking = level;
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
        mut on_delta: impl FnMut(StreamDelta<'_>) -> Result<()>,
    ) -> Result<Reply> {
        let context = Context {
            system_prompt: Some(system.to_owned()),
            messages: to_messages(messages, &self.model),
            tools: tools.iter().map(to_tool).collect(),
        };
        let mut attempt = 0;
        let message = loop {
            let message: Result<AssistantMessage> = self.runtime.block_on(async {
                let auth = self.auth().await?;
                let mut model = self.model.clone();
                if let Some(base_url) = auth.auth.base_url {
                    model.base_url = base_url;
                }
                let options = StreamOptions {
                    api_key: auth.auth.api_key,
                    cancel: cancel.clone(),
                    session_id: Some(self.session_id.clone()),
                    headers: auth.auth.headers,
                    env: auth.env.unwrap_or_default(),
                    reasoning: (self.model.reasoning && self.thinking != ThinkingLevel::Off)
                        .then_some(self.thinking),
                    ..StreamOptions::default()
                };
                let mut events = pi_ai::stream(&model, &context, options);
                // A reply can hold several text blocks (text, tool call, more text); without a break
                // between them they print as one run-on line.
                let mut seen_text = false;
                while let Some(event) = events.next().await {
                    match &event {
                        AssistantMessageEvent::TextStart { .. } if seen_text => {
                            on_delta(StreamDelta::Text("\n\n"))?
                        }
                        AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                            on_delta(StreamDelta::Thinking(delta))?
                        }
                        AssistantMessageEvent::TextDelta { delta, .. } => {
                            seen_text |= !delta.is_empty();
                            on_delta(StreamDelta::Text(delta))?
                        }
                        _ => {}
                    }
                    if let Some(message) = event.final_message() {
                        return Ok(message.clone());
                    }
                }
                bail!("provider stream ended without a final message")
            });
            let message = message?;
            let outcome = classify(
                &message,
                self.model.context_window,
                attempt,
                cancel.is_cancelled(),
            );
            if outcome == Outcome::Overflow {
                return Err(ContextOverflow.into());
            }
            if outcome == Outcome::Retry {
                attempt += 1;
                let delay = pi_ai::retry::retry_delay_ms(1000, None, attempt);
                self.runtime.block_on(async {
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        _ = tokio::time::sleep(std::time::Duration::from_millis(delay)) => {}
                    }
                });
                if !cancel.is_cancelled() {
                    on_delta(StreamDelta::Retry)?;
                    continue;
                }
            }
            break message;
        };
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

/// How many of the newest tool results keep their screenshots when the history goes to the model.
const MAX_TOOL_IMAGES: usize = 3;

/// A tool result's content as blocks: text, and screenshots when `keep_images` and the model can see them.
fn tool_result_content(
    content: &Value,
    keep_images: bool,
    model_sees_images: bool,
) -> Vec<ContentBlock> {
    let Value::Array(blocks) = content else {
        return vec![ContentBlock::text(content.as_str().unwrap_or_default())];
    };
    blocks
        .iter()
        .filter_map(|block| match block["type"].as_str() {
            Some("text") => Some(ContentBlock::text(
                block["text"].as_str().unwrap_or_default(),
            )),
            Some("image") if !model_sees_images => Some(ContentBlock::text(
                "[screenshot omitted: model has no image input]",
            )),
            Some("image") if !keep_images => Some(ContentBlock::text(
                "[earlier screenshot omitted; take a new one if you need it]",
            )),
            Some("image") => Some(ContentBlock::Image {
                data: block["data"].as_str().unwrap_or_default().to_owned(),
                mime_type: block["mime_type"]
                    .as_str()
                    .unwrap_or("image/png")
                    .to_owned(),
            }),
            _ => None,
        })
        .collect()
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
    // Screenshots are expensive: only the newest few tool results keep theirs. The count runs from the end.
    let mut images_left = MAX_TOOL_IMAGES;
    let mut keep_images: std::collections::HashSet<(usize, usize)> =
        std::collections::HashSet::new();
    for (m, message) in messages.iter().enumerate().rev() {
        let blocks = message["content"].as_array().map_or(&[][..], Vec::as_slice);
        for (b, block) in blocks.iter().enumerate().rev() {
            let has_image = block["type"] == "tool_result"
                && block["content"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|x| x["type"] == "image"));
            if has_image && images_left > 0 {
                images_left -= 1;
                keep_images.insert((m, b));
            }
        }
    }
    for (m, message) in messages.iter().enumerate() {
        match message["role"].as_str() {
            Some("user") => match &message["content"] {
                Value::String(text) => converted.push(Message::user(text)),
                Value::Array(blocks) => {
                    // Tool results first, then user content (text and/or images).
                    for (b, block) in blocks
                        .iter()
                        .enumerate()
                        .filter(|(_, b)| b["type"] == "tool_result")
                    {
                        let id = block["tool_use_id"].as_str().unwrap_or_default().to_owned();
                        converted.push(Message::ToolResult(ToolResultMessage {
                            tool_name: names.get(&id).cloned().unwrap_or_default(),
                            tool_call_id: id,
                            content: tool_result_content(
                                &block["content"],
                                keep_images.contains(&(m, b)),
                                model.input.iter().any(|i| i == "image"),
                            ),
                            is_error: block["is_error"].as_bool().unwrap_or(false),
                            ..ToolResultMessage::default()
                        }));
                    }
                    let mut user_blocks = Vec::new();
                    for block in blocks.iter().filter(|b| b["type"] != "tool_result") {
                        match block["type"].as_str() {
                            Some("text") => user_blocks.push(ContentBlock::text(
                                block["text"].as_str().unwrap_or_default(),
                            )),
                            Some("image") if !model.input.iter().any(|i| i == "image") => {
                                user_blocks.push(ContentBlock::text(
                                    "[image omitted: model has no image input]",
                                ))
                            }
                            Some("image") => user_blocks.push(ContentBlock::Image {
                                data: block["data"].as_str().unwrap_or_default().to_owned(),
                                mime_type: block["mime_type"]
                                    .as_str()
                                    .unwrap_or("image/png")
                                    .to_owned(),
                            }),
                            _ => {}
                        }
                    }
                    if !user_blocks.is_empty() {
                        converted.push(Message::User(UserMessage {
                            content: UserContent::Blocks(user_blocks),
                            timestamp: 0,
                        }));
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

    fn failed(error: &str) -> AssistantMessage {
        AssistantMessage {
            stop_reason: StopReason::Error,
            error_message: Some(error.into()),
            ..AssistantMessage::default()
        }
    }

    #[test]
    fn classify_maps_overflow_retries_transient_errors_and_stops() {
        let overflow = failed("prompt is too long: 250000 tokens > 200000 maximum");
        assert_eq!(classify(&overflow, 200_000, 0, false), Outcome::Overflow);
        assert_eq!(
            classify(&overflow, 200_000, MAX_RETRIES, true),
            Outcome::Overflow
        );
        let transient = failed("503 Service Unavailable: overloaded");
        assert_eq!(classify(&transient, 200_000, 0, false), Outcome::Retry);
        assert_eq!(
            classify(&transient, 200_000, MAX_RETRIES - 1, false),
            Outcome::Retry
        );
        assert_eq!(
            classify(&transient, 200_000, MAX_RETRIES, false),
            Outcome::Done
        );
        assert_eq!(classify(&transient, 200_000, 0, true), Outcome::Done);
        assert_eq!(
            classify(&failed("invalid api key"), 200_000, 0, false),
            Outcome::Done
        );
        let ok = AssistantMessage {
            stop_reason: StopReason::Stop,
            ..AssistantMessage::default()
        };
        assert_eq!(classify(&ok, 200_000, 0, false), Outcome::Done);
    }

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

    #[test]
    fn user_images_convert_to_image_and_text_blocks() {
        let model = pi_ai::models::builtin_models()
            .iter()
            .find(|model| model.provider == "anthropic" && model.id == "claude-sonnet-5-5")
            .expect("model is in the builtin catalog")
            .clone();
        let messages = [json!({
            "role": "user",
            "content": [
                { "type": "image", "data": "QUJD", "mime_type": "image/png" },
                { "type": "text", "text": "what is this?" }
            ]
        })];
        let converted = to_messages(&messages, &model);
        let Message::User(msg) = &converted[0] else {
            panic!("expected a user message")
        };
        assert_eq!(
            msg.content,
            UserContent::Blocks(vec![
                ContentBlock::Image {
                    data: "QUJD".into(),
                    mime_type: "image/png".into(),
                },
                ContentBlock::text("what is this?"),
            ])
        );
    }

    #[test]
    fn images_become_text_for_models_without_image_input() {
        let mut model = pi_ai::models::builtin_models()
            .iter()
            .find(|model| model.provider == "anthropic" && model.id == "claude-sonnet-5-5")
            .expect("model is in the builtin catalog")
            .clone();
        model.input.retain(|i| i != "image");
        let messages = [json!({ "role": "user", "content": [
            { "type": "image", "data": "AAAA", "mime_type": "image/png" }
        ] })];
        let Message::User(user) = &to_messages(&messages, &model)[0] else {
            panic!("expected a user message")
        };
        assert_eq!(
            user.content,
            UserContent::Blocks(vec![ContentBlock::text(
                "[image omitted: model has no image input]"
            )])
        );
    }
}
