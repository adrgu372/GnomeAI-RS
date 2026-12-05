//! Coding-agent provider abstraction.
//!
//! One trait, two realities: a hosted OpenAI-compatible endpoint and a local
//! `llama-server`. They speak nominally the same wire format and differ in
//! every detail that matters, so the normalisation lives here and the agent
//! loop never learns about it.
//!
//! The two things that actually break integrations:
//!
//!   1. Tool-call arguments arrive as fragments spread across many SSE chunks,
//!      keyed by `index`. The `id` and `name` usually appear only in the first
//!      fragment. Accumulate by index or you will lose half of every call.
//!
//!   2. Local models often emit tool calls as JSON *inside the text content*
//!      instead of the structured field, because the chat template did not
//!      wire up tool support. `salvage_tool_calls` catches that case. Without
//!      it, a self-hosted setup looks broken while the model is doing its best.

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::stream::{self, BoxStream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::config::McpServerConfig;
use crate::config::McpTransport;
use crate::sandbox::SandboxMode;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments.
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON. Parsed by the dispatcher, not here — a malformed argument is
    /// a message for the model, not a transport error.
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        content: String,
    },
}

fn image_url_from_part(part: &Value) -> Option<&str> {
    part.pointer("/image_url/url")
        .or_else(|| part.get("image_url"))
        .or_else(|| part.get("url"))
        .and_then(Value::as_str)
}

/// Convert any supported image-part spelling to the canonical OpenAI chat
/// completions form. GnomeAI stores multipart user turns as JSON because the
/// core protocol transports text; providers decode that representation here.
fn openai_user_content(content: &str) -> Option<Value> {
    let parsed = serde_json::from_str::<Value>(content).ok()?;
    let parts = parsed.as_array()?;
    let mut normalized = Vec::with_capacity(parts.len());
    let mut images = 0usize;

    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text" | "input_text") => normalized.push(json!({
                "type": "text",
                "text": part.get("text").and_then(Value::as_str).unwrap_or(""),
            })),
            Some("image_url" | "input_image" | "image") => {
                let Some(url) = image_url_from_part(part) else {
                    continue;
                };
                let mut image_url = json!({ "url": url });
                if let Some(detail) = part
                    .pointer("/image_url/detail")
                    .or_else(|| part.get("detail"))
                    .and_then(Value::as_str)
                {
                    image_url["detail"] = json!(detail);
                }
                normalized.push(json!({
                    "type": "image_url",
                    "image_url": image_url,
                }));
                images += 1;
            }
            _ => {}
        }
    }

    (images > 0).then_some(Value::Array(normalized))
}

/// Return a safe, compact representation of a persisted user turn for the TUI,
/// delegated CLI prompts, and compaction. In particular, never replay a base64
/// data URL into the terminal or a text-only account provider.
pub fn user_content_for_display(content: &str) -> String {
    let Some(parts) = openai_user_content(content).and_then(|value| value.as_array().cloned())
    else {
        return content.to_string();
    };

    let mut text = parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .map(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let images = parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("image_url"))
        .count();

    if images > 0 {
        if !text.is_empty() {
            text.push('\n');
        }
        if images == 1 {
            text.push_str("📎 image attached");
        } else {
            text.push_str(&format!("📎 {images} images attached"));
        }
    }
    text
}

/// Account-backed providers own their execution loop and do not receive the
/// GnomeAI tool registry. Forward only explicit host context that they still
/// need (skills and shared memory), while keeping unrelated internal system
/// messages out of the delegated user prompt.
pub(crate) fn delegated_host_context(messages: &[Message]) -> String {
    const MARKERS: &[&str] = &[
        "<activated_skill ",
        "--- Installed Agent Skills catalog ---",
        "Cross-Conversation Memory",
    ];
    let mut blocks = Vec::new();
    for message in messages {
        let Message::System { content } = message else {
            continue;
        };
        let start = MARKERS
            .iter()
            .filter_map(|marker| content.find(marker))
            .min();
        if let Some(start) = start {
            blocks.push(content[start..].trim().to_string());
        }
    }
    blocks.join("\n\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Stop,
    ToolCalls,
    Length,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub input_tokens: i64,
    pub output_tokens: i64,
}

#[derive(Debug, Clone)]
pub enum Delta {
    Text(String),
    Reasoning(String),
    /// Emitted once the call is complete, not per fragment. Fragment assembly
    /// is this module's problem, not the loop's.
    ToolCall(ToolCall),
    Done {
        reason: StopReason,
        usage: Usage,
    },
}

#[derive(Clone)]
pub struct Request {
    pub model: String,
    /// Provider-neutral reasoning-effort hint. None leaves the model/provider
    /// default untouched.
    pub reasoning_effort: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    /// MCP tools bridged into providers that normally execute their own tools
    /// instead of returning ordinary tool calls to the outer agent.
    pub delegated_tools: Vec<ToolSpec>,
    pub delegated_tool_executor: Option<Arc<dyn DelegatedToolExecutor>>,
    /// Used by delegated CLIs that accept MCP configuration directly.
    pub mcp_servers: Vec<McpServerConfig>,
}

pub struct DelegatedToolResult {
    pub content: String,
    pub success: bool,
}

#[async_trait]
pub trait DelegatedToolExecutor: Send + Sync {
    async fn call(
        &self,
        call_id: String,
        name: String,
        arguments: Value,
    ) -> Result<DelegatedToolResult>;
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    /// Account-backed coding CLIs execute their own tools instead of returning
    /// tool calls to the GnomeAI registry. In `normal` mode the outer agent
    /// therefore asks once before delegating the turn with full OS access.
    fn delegates_execution(&self) -> bool {
        false
    }
    async fn stream(&self, req: Request) -> Result<BoxStream<'static, Result<Delta>>>;
}

/// Conservative retry classification used only before a provider has emitted
/// text or executable tool calls. Authentication, validation and unknown-model
/// errors intentionally fail immediately.
pub fn retryable_provider_error(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    [
        "timeout",
        "timed out",
        "connection",
        "connect error",
        "connection reset",
        "unexpected eof",
        "temporarily",
        "unavailable",
        "overloaded",
        "rate limit",
        "status 429",
        "status 500",
        "status 502",
        "status 503",
        "status 504",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

// ---------------------------------------------------------------------------
// OpenAI-compatible (covers llama-server, vLLM, OpenRouter, and the rest)
// ---------------------------------------------------------------------------

pub struct OpenAiCompatible {
    client: reqwest::Client,
    name: String,
    base_url: String,
    api_key: Option<String>,
    /// llama-server rejects `tool_choice` on some builds. Off by default.
    pub send_tool_choice: bool,
    /// Current OpenAI reasoning models use `max_completion_tokens`; most
    /// compatibility providers still implement `max_tokens`.
    pub use_max_completion_tokens: bool,
    /// OpenRouter alone may recover a depleted paid balance by retrying with
    /// the best currently ranked free models.
    pub openrouter_credit_fallback: bool,
}

impl OpenAiCompatible {
    pub fn named(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        Self {
            client: reqwest::Client::builder()
                // No global timeout: a streaming response is long-lived by
                // design. Bound the idle gap instead, in the loop.
                .connect_timeout(std::time::Duration::from_secs(10))
                .build()
                .expect("client"),
            name: name.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            send_tool_choice: false,
            use_max_completion_tokens: false,
            openrouter_credit_fallback: false,
        }
    }

    fn body(&self, req: &Request) -> Value {
        let messages: Vec<Value> = req.messages.iter().map(encode_message).collect();

        let mut body = json!({
            "model": req.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if self.use_max_completion_tokens {
            body["max_completion_tokens"] = json!(req.max_tokens);
        } else {
            body["max_tokens"] = json!(req.max_tokens);
        }
        if self.name.eq_ignore_ascii_case("OpenAI") {
            if req.model.starts_with("gpt-6-astra") {
                body.as_object_mut()
                    .map(|object| object.remove("temperature"));
            }
            if let Some(effort) = req.reasoning_effort.as_deref() {
                if let Some(tier) = crate::config::reasoning_effort_tier(effort) {
                    body["reasoning_effort"] = json!(tier);
                }
            }
        }

        if !req.tools.is_empty() {
            body["tools"] = json!(
                req.tools
                    .iter()
                    .map(|t| json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    }))
                    .collect::<Vec<_>>()
            );

            if self.send_tool_choice {
                body["tool_choice"] = json!("auto");
            }
        }

        body
    }

    async fn send_request(&self, url: &str, body: &Value) -> Result<reqwest::Response> {
        let mut request = self.client.post(url).json(body);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        request.send().await.context("request failed")
    }
}

fn encode_message(m: &Message) -> Value {
    match m {
        Message::System { content } => json!({ "role": "system", "content": content }),
        Message::User { content } => {
            if let Some(parts) = openai_user_content(content) {
                json!({ "role": "user", "content": parts })
            } else {
                json!({ "role": "user", "content": content })
            }
        }
        Message::Assistant {
            content,
            tool_calls,
        } => {
            let mut v = json!({ "role": "assistant", "content": content });
            if !tool_calls.is_empty() {
                v["tool_calls"] = json!(
                    tool_calls
                        .iter()
                        .map(|c| json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": c.arguments }
                        }))
                        .collect::<Vec<_>>()
                );
            }
            v
        }
        Message::Tool { call_id, content } => json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": content,
        }),
    }
}

fn text_only_user_content(content: &str) -> Option<String> {
    let parts = openai_user_content(content)?.as_array()?.clone();
    let mut text = parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(
        "[The attached image cannot be sent to this text-only provider. Answer only from the available text or OCR and do not invent visual details.]",
    );
    Some(text)
}

fn encode_message_text_only(message: &Message) -> Value {
    match message {
        Message::User { content } => json!({
            "role": "user",
            "content": text_only_user_content(content).unwrap_or_else(|| content.clone()),
        }),
        _ => encode_message(message),
    }
}

fn rejects_image_content(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("image_url")
        && (error.contains("unknown variant")
            || error.contains("expected `text`")
            || error.contains("expected \"text\"")
            || error.contains("text-only"))
}

#[async_trait]
impl Provider for OpenAiCompatible {
    fn name(&self) -> &str {
        &self.name
    }

    async fn stream(&self, req: Request) -> Result<BoxStream<'static, Result<Delta>>> {
        let url = format!("{}/chat/completions", self.base_url);
        let mut body = self.body(&req);
        let mut removed_stream_options = false;
        let mut image_text_fallback = false;
        // Compatibility servers differ both on `stream_options` and on
        // multipart vision content. Retry only the exact rejected feature;
        // the loop permits a server to reject both, one after the other.
        let mut resp = loop {
            let response = self.send_request(&url, &body).await?;
            if response.status() != reqwest::StatusCode::BAD_REQUEST {
                break response;
            }
            let status = response.status();
            let error_body = response.text().await.unwrap_or_default();
            if !removed_stream_options && error_body.contains("stream_options") {
                body.as_object_mut()
                    .map(|object| object.remove("stream_options"));
                removed_stream_options = true;
                continue;
            }
            if !image_text_fallback
                && request_has_images(&req)
                && rejects_image_content(&error_body)
            {
                body["messages"] = json!(
                    req.messages
                        .iter()
                        .map(encode_message_text_only)
                        .collect::<Vec<_>>()
                );
                image_text_fallback = true;
                continue;
            }
            bail!(
                "provider returned {status}: {}",
                error_body.chars().take(500).collect::<String>()
            );
        };

        let mut free_fallback = None;
        if self.openrouter_credit_fallback && crate::openrouter::is_credit_exhausted(resp.status())
        {
            // Consume the paid request's error body before reusing the pooled
            // connection, then discover a fresh quality-ranked free list.
            let _ = resp.bytes().await;
            let models = crate::openrouter::ranked_free_models(
                &self.client,
                self.api_key.as_deref(),
                !req.tools.is_empty(),
                request_has_images(&req),
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "OpenRouter free-model discovery failed; using free router");
                crate::openrouter::free_router_only()
            });
            free_fallback = models.first().cloned();
            crate::openrouter::apply_free_model_fallback(&mut body, &models);
            resp = self
                .send_request(&url, &body)
                .await
                .context("OpenRouter free fallback request failed")?;
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "provider returned {status}: {}",
                body.chars().take(500).collect::<String>()
            );
        }

        let response_stream = parse_sse(resp);
        let mut notices = Vec::new();
        if image_text_fallback {
            notices.push(Delta::Reasoning(
                "The active provider accepts text only, so the image was removed from the request. Select a multimodal model for complete visual analysis."
                    .into(),
            ));
        }
        if let Some(model) = free_fallback {
            notices.push(Delta::Reasoning(format!(
                "OpenRouter credits exhausted — using ranked free fallback (first candidate: {model})"
            )));
        }
        Ok(Box::pin(
            stream::iter(notices.into_iter().map(Ok)).chain(response_stream),
        ))
    }
}

fn request_has_images(req: &Request) -> bool {
    req.messages.iter().any(|message| {
        matches!(
            message,
            Message::User { content } if openai_user_content(content).is_some()
        )
    })
}

// ---------------------------------------------------------------------------
// Anthropic Messages API
// ---------------------------------------------------------------------------

pub struct Anthropic {
    client: reqwest::Client,
    name: String,
    base_url: String,
    api_key: String,
}

impl Anthropic {
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            client: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .build()
                .expect("client"),
            name: name.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
        }
    }

    fn body(&self, req: &Request) -> Value {
        let system = req
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::System { content } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let messages = encode_anthropic_messages(&req.messages);
        let mut body = json!({
            "model": req.model,
            "messages": messages,
            "max_tokens": req.max_tokens,
            "stream": true,
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        // Gnome's provider-neutral transcript stores text and tool calls, but
        // not Anthropic's signed thinking blocks. Disable adaptive thinking on
        // models that enable it by default so multi-round tool conversations
        // remain valid instead of dropping required signed state.
        if req.model.starts_with("claude-sonnet-5")
            || req.model.starts_with("claude-opus-4-7")
            || req.model.starts_with("claude-opus-4-8")
        {
            body["thinking"] = json!({ "type": "disabled" });
        }
        if let Some(effort) = req.reasoning_effort.as_deref() {
            if let Some(tier) = crate::config::reasoning_effort_tier(effort) {
                body["output_config"] = json!({ "effort": tier });
            }
        }
        if !req.tools.is_empty() {
            body["tools"] = json!(
                req.tools
                    .iter()
                    .map(|tool| json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    }))
                    .collect::<Vec<_>>()
            );
        }
        body
    }
}

#[async_trait]
impl Provider for Anthropic {
    fn name(&self) -> &str {
        &self.name
    }

    async fn stream(&self, req: Request) -> Result<BoxStream<'static, Result<Delta>>> {
        let url = format!("{}/messages", self.base_url);
        let resp = self
            .client
            .post(url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&self.body(&req))
            .send()
            .await
            .context("Anthropic request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "Anthropic returned {status}: {}",
                body.chars().take(500).collect::<String>()
            );
        }
        Ok(Box::pin(parse_anthropic_sse(resp)))
    }
}

fn encode_anthropic_messages(messages: &[Message]) -> Vec<Value> {
    let mut encoded = Vec::<Value>::new();
    for message in messages {
        let (role, blocks) = match message {
            Message::System { .. } => continue,
            Message::User { content } => {
                let multipart = openai_user_content(content);
                let blocks = match multipart.as_ref().and_then(Value::as_array) {
                    Some(parts) => parts
                        .iter()
                        .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                            Some("text") => Some(json!({
                                "type": "text",
                                "text": part.get("text").and_then(Value::as_str).unwrap_or(""),
                            })),
                            Some("image_url") => {
                                let url = image_url_from_part(part)?;
                                if let Some(data) = url.strip_prefix("data:") {
                                    let (media_type, encoded) = data.split_once(";base64,")?;
                                    (!encoded.is_empty()).then(|| {
                                        json!({
                                            "type": "image",
                                            "source": {
                                                "type": "base64",
                                                "media_type": media_type,
                                                "data": encoded,
                                            }
                                        })
                                    })
                                } else if url.starts_with("https://") || url.starts_with("http://")
                                {
                                    Some(json!({
                                        "type": "image",
                                        "source": {
                                            "type": "url",
                                            "url": url,
                                        }
                                    }))
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                    None => vec![json!({ "type": "text", "text": content })],
                };
                ("user", blocks)
            }
            Message::Assistant {
                content,
                tool_calls,
            } => {
                let mut blocks = Vec::new();
                if !content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": content }));
                }
                blocks.extend(tool_calls.iter().map(|call| {
                    let input = serde_json::from_str::<Value>(&call.arguments)
                        .unwrap_or_else(|_| json!({}));
                    json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input,
                    })
                }));
                ("assistant", blocks)
            }
            Message::Tool { call_id, content } => (
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": content,
                })],
            ),
        };
        if blocks.is_empty() {
            continue;
        }
        if let Some(last) = encoded.last_mut()
            && last["role"] == role
            && let Some(content) = last["content"].as_array_mut()
        {
            content.extend(blocks);
            continue;
        }
        encoded.push(json!({ "role": role, "content": blocks }));
    }
    encoded
}

fn parse_anthropic_sse(resp: reqwest::Response) -> impl futures_util::Stream<Item = Result<Delta>> {
    async_stream::try_stream! {
        let mut bytes = resp.bytes_stream();
        let mut buf = String::new();
        let mut pending: HashMap<u32, ToolCall> = HashMap::new();
        let mut usage = Usage::default();
        let mut reason = StopReason::Stop;

        'outer: while let Some(chunk) = bytes.next().await {
            buf.push_str(&String::from_utf8_lossy(&chunk?));
            while let Some((pos, delimiter_len)) = frame_boundary(&buf) {
                let frame: String = buf.drain(..pos + delimiter_len).collect();
                for line in frame.lines() {
                    let Some(data) = line.strip_prefix("data:") else { continue };
                    let data = data.trim();
                    let Ok(value) = serde_json::from_str::<Value>(data) else { continue };
                    match value["type"].as_str().unwrap_or_default() {
                        "message_start" => {
                            usage.input_tokens = value["message"]["usage"]["input_tokens"]
                                .as_i64()
                                .unwrap_or(0);
                            usage.output_tokens = value["message"]["usage"]["output_tokens"]
                                .as_i64()
                                .unwrap_or(0);
                        }
                        "content_block_start" if value["content_block"]["type"] == "tool_use" => {
                            let index = value["index"].as_u64().unwrap_or(0) as u32;
                            let input = &value["content_block"]["input"];
                            pending.insert(index, ToolCall {
                                id: value["content_block"]["id"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_string(),
                                name: value["content_block"]["name"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_string(),
                                arguments: if input.is_object()
                                    && input.as_object().is_some_and(|object| !object.is_empty())
                                {
                                    input.to_string()
                                } else {
                                    String::new()
                                },
                            });
                        }
                        "content_block_delta" => {
                            match value["delta"]["type"].as_str().unwrap_or_default() {
                                "text_delta" => {
                                    if let Some(text) = value["delta"]["text"].as_str()
                                        && !text.is_empty()
                                    {
                                        yield Delta::Text(text.to_string());
                                    }
                                }
                                "thinking_delta" => {
                                    if let Some(text) = value["delta"]["thinking"].as_str()
                                        && !text.is_empty()
                                    {
                                        yield Delta::Reasoning(text.to_string());
                                    }
                                }
                                "input_json_delta" => {
                                    let index = value["index"].as_u64().unwrap_or(0) as u32;
                                    if let Some(fragment) = value["delta"]["partial_json"].as_str() {
                                        pending.entry(index).or_insert_with(|| ToolCall {
                                            id: String::new(),
                                            name: String::new(),
                                            arguments: String::new(),
                                        }).arguments.push_str(fragment);
                                    }
                                }
                                _ => {}
                            }
                        }
                        "message_delta" => {
                            usage.output_tokens = value["usage"]["output_tokens"]
                                .as_i64()
                                .unwrap_or(usage.output_tokens);
                            reason = match value["delta"]["stop_reason"].as_str().unwrap_or_default() {
                                "tool_use" => StopReason::ToolCalls,
                                "max_tokens" => StopReason::Length,
                                _ => StopReason::Stop,
                            };
                        }
                        "error" => {
                            let message = value["error"]["message"]
                                .as_str()
                                .unwrap_or("unknown Anthropic stream error");
                            Err(anyhow::anyhow!("Anthropic stream error: {message}"))?;
                        }
                        "message_stop" => break 'outer,
                        _ => {}
                    }
                }
            }
        }

        let mut calls: Vec<_> = pending.into_iter().collect();
        calls.sort_by_key(|(index, _)| *index);
        let mut emitted = 0usize;
        for (_, mut call) in calls {
            if call.name.is_empty() {
                continue;
            }
            if call.id.is_empty() {
                call.id = uuid::Uuid::new_v4().to_string();
            }
            if call.arguments.trim().is_empty() {
                call.arguments = "{}".to_string();
            }
            emitted += 1;
            yield Delta::ToolCall(call);
        }
        if emitted > 0 {
            reason = StopReason::ToolCalls;
        }
        yield Delta::Done { reason, usage };
    }
}

// ---------------------------------------------------------------------------
// Official account-backed CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub enum CliFlavor {
    Claude,
    Qwen,
}

pub struct CliProvider {
    name: String,
    flavor: CliFlavor,
    workspace: PathBuf,
    sandbox: SandboxMode,
}

impl CliProvider {
    pub fn new(
        name: impl Into<String>,
        flavor: CliFlavor,
        workspace: impl Into<PathBuf>,
        sandbox: SandboxMode,
    ) -> Self {
        Self {
            name: name.into(),
            flavor,
            workspace: workspace.into(),
            sandbox,
        }
    }
}

#[async_trait]
impl Provider for CliProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn delegates_execution(&self) -> bool {
        true
    }

    async fn stream(&self, req: Request) -> Result<BoxStream<'static, Result<Delta>>> {
        let flavor = self.flavor;
        let workspace = self.workspace.clone();
        let sandbox = self.sandbox;
        let model = req.model.clone();
        let reasoning_effort = req.reasoning_effort.clone();
        let prompt = cli_prompt(&req.messages);
        let mcp_servers = req.mcp_servers;

        Ok(Box::pin(async_stream::try_stream! {
            // Account-backed CLIs receive only this request's enabled MCP
            // servers. The owner-only temporary file is deleted when the
            // stream ends, so GnomeAI does not inherit unrelated MCPs.
            let mcp_config = TemporaryMcpConfig::create(&mcp_servers)?;
            let (program, args) = cli_command(
                flavor,
                &workspace,
                sandbox,
                &model,
                reasoning_effort.as_deref(),
                mcp_config.as_ref().map(|config| config.path.as_path()),
            );
            let mut child = tokio::process::Command::new(&program)
                .args(&args)
                .current_dir(&workspace)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .with_context(|| cli_install_hint(flavor, &program))?;

            let mut stdin = child.stdin.take().context("cannot open provider CLI stdin")?;
            stdin.write_all(prompt.as_bytes()).await?;
            stdin.shutdown().await?;
            drop(stdin);

            if matches!(flavor, CliFlavor::Qwen) {
                let stderr = child.stderr.take().map(|stderr| {
                    tokio::spawn(async move {
                        let mut text = String::new();
                        BufReader::new(stderr).read_to_string(&mut text).await?;
                        Ok::<_, std::io::Error>(text)
                    })
                });
                let stdout = child.stdout.take().context("cannot open Qwen Code stdout")?;
                let mut lines = BufReader::new(stdout).lines();
                let mut usage = Usage::default();
                let mut emitted_text = false;
                while let Some(line) = lines.next_line().await? {
                    let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    match event["type"].as_str().unwrap_or_default() {
                        "assistant" => {
                            let message = &event["message"];
                            usage.input_tokens = message["usage"]["input_tokens"]
                                .as_i64()
                                .unwrap_or(usage.input_tokens);
                            usage.output_tokens = message["usage"]["output_tokens"]
                                .as_i64()
                                .unwrap_or(usage.output_tokens);
                            if let Some(content) = message["content"].as_array() {
                                for part in content {
                                    match part["type"].as_str().unwrap_or_default() {
                                        "text" => {
                                            if let Some(text) = part["text"]
                                                .as_str()
                                                .filter(|text| !text.is_empty())
                                            {
                                                emitted_text = true;
                                                yield Delta::Text(text.to_string());
                                            }
                                        }
                                        "thinking" => {
                                            if let Some(text) = part["thinking"]
                                                .as_str()
                                                .filter(|text| !text.is_empty())
                                            {
                                                yield Delta::Reasoning(text.to_string());
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        "result" => {
                            if event["is_error"].as_bool().unwrap_or(false) {
                                let message = event["result"]
                                    .as_str()
                                    .or_else(|| event["error"].as_str())
                                    .unwrap_or("Qwen Code returned an error");
                                Err(anyhow::anyhow!("Qwen Code error: {message}"))?;
                            }
                            if !emitted_text
                                && let Some(text) =
                                    event["result"].as_str().filter(|text| !text.is_empty())
                            {
                                emitted_text = true;
                                yield Delta::Text(text.to_string());
                            }
                        }
                        _ => {}
                    }
                }

                let status = child.wait().await?;
                let stderr = match stderr {
                    Some(task) => task.await.unwrap_or_else(|error| {
                        Err(std::io::Error::other(format!(
                            "Qwen Code stderr reader failed: {error}"
                        )))
                    })?,
                    None => String::new(),
                };
                if !status.success() {
                    Err(anyhow::anyhow!(
                        "{} exited with {}: {}",
                        program.display(),
                        status,
                        stderr.trim().chars().take(1000).collect::<String>()
                    ))?;
                }
                yield Delta::Done {
                    reason: StopReason::Stop,
                    usage,
                };
                return;
            }

            let output = child.wait_with_output().await?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(anyhow::anyhow!(
                    "{} exited with {}: {}",
                    program.display(),
                    output.status,
                    stderr.trim().chars().take(1000).collect::<String>()
                ))?;
            }
            let text = String::from_utf8(output.stdout)
                .context("provider CLI returned non-UTF-8 output")?;
            if !text.trim().is_empty() {
                yield Delta::Text(text);
            }
            yield Delta::Done {
                reason: StopReason::Stop,
                usage: Usage::default(),
            };
        }))
    }
}

fn cli_command(
    flavor: CliFlavor,
    _workspace: &Path,
    sandbox: SandboxMode,
    model: &str,
    reasoning_effort: Option<&str>,
    mcp_config: Option<&Path>,
) -> (PathBuf, Vec<String>) {
    match flavor {
        CliFlavor::Claude => {
            let mut args = vec![
                "-p".to_string(),
                "--output-format".to_string(),
                "text".to_string(),
                "--no-session-persistence".to_string(),
            ];
            match sandbox {
                SandboxMode::ReadOnly => {
                    args.extend(["--permission-mode".to_string(), "plan".to_string()]);
                }
                SandboxMode::Normal | SandboxMode::FullAccess => {
                    args.push("--dangerously-skip-permissions".to_string());
                }
                SandboxMode::IsolatedWorkspaceWrite => {
                    args.extend(["--permission-mode".to_string(), "plan".to_string()]);
                }
            }
            if model != "default" {
                args.extend(["--model".to_string(), model.to_string()]);
            }
            if let Some(effort) = reasoning_effort {
                if let Some(tier) = crate::config::reasoning_effort_tier(effort) {
                    args.extend(["--effort".to_string(), tier.to_string()]);
                }
            }
            if let Some(path) = mcp_config {
                args.extend([
                    "--mcp-config".to_string(),
                    path.display().to_string(),
                    "--strict-mcp-config".to_string(),
                ]);
            }
            (claude_executable(), args)
        }
        CliFlavor::Qwen => {
            let mut args = vec![
                "-p".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--no-session-persistence".to_string(),
            ];
            match sandbox {
                SandboxMode::ReadOnly | SandboxMode::IsolatedWorkspaceWrite => {
                    args.extend(["--permission-mode".to_string(), "default".to_string()]);
                }
                SandboxMode::Normal | SandboxMode::FullAccess => {
                    args.push("--dangerously-skip-permissions".to_string());
                }
            }
            if model != "default" {
                args.extend(["--model".to_string(), model.to_string()]);
            }
            if let Some(effort) = reasoning_effort {
                args.extend(["--reasoning-effort".to_string(), effort.to_string()]);
            }
            if let Some(path) = mcp_config {
                args.extend([
                    "--mcp-config".to_string(),
                    path.display().to_string(),
                    "--strict-mcp-config".to_string(),
                ]);
            }
            (qwen_executable(), args)
        }
    }
}

struct TemporaryMcpConfig {
    path: PathBuf,
}

impl TemporaryMcpConfig {
    fn create(servers: &[McpServerConfig]) -> Result<Option<Self>> {
        let mut configured = serde_json::Map::new();
        for server in servers.iter().filter(|server| server.enabled) {
            let value = match server.transport {
                McpTransport::StreamableHttp => json!({
                    "type": "http",
                    "url": server.url,
                    "headers": server.headers,
                }),
                McpTransport::Stdio => json!({
                    "type": "stdio",
                    "command": server.command,
                    "args": server.args,
                    "env": server.env,
                }),
            };
            configured.insert(server.name.clone(), value);
        }
        if configured.is_empty() {
            return Ok(None);
        }

        let path = std::env::temp_dir().join(format!(
            "gnomeai-cli-mcp-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| {
                format!(
                    "cannot create private provider CLI MCP config `{}`",
                    path.display()
                )
            })?;
        if let Err(error) = serde_json::to_writer(
            file,
            &json!({
                "mcpServers": configured,
            }),
        ) {
            let _ = fs::remove_file(&path);
            return Err(error).context("cannot serialize provider CLI MCP config");
        }
        Ok(Some(Self { path }))
    }
}

impl Drop for TemporaryMcpConfig {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Resolve the official Claude Code CLI even when GnomeAI was launched from a
/// desktop entry whose PATH does not contain the user's local bin directory.
pub fn claude_executable() -> PathBuf {
    if let Some(path) = std::env::var_os("GNOMEF_CLAUDE_BIN").filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(path) = executable_in_path("claude") {
        return path;
    }

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let npm_prefix = std::env::var_os("NPM_CONFIG_PREFIX").map(PathBuf::from);
    for candidate in claude_user_candidates(home.as_deref(), npm_prefix.as_deref()) {
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("claude")
}

fn executable_in_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|directory| directory.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn claude_user_candidates(home: Option<&Path>, npm_prefix: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(home) = home {
        candidates.extend([
            home.join(".local/bin/claude"),
            home.join(".claude/bin/claude"),
            home.join(".claude/local/claude"),
            home.join(".npm-global/bin/claude"),
            home.join(".npm/bin/claude"),
        ]);
    }
    if let Some(prefix) = npm_prefix {
        candidates.push(prefix.join("bin/claude"));
    }
    candidates.extend([
        PathBuf::from("/usr/local/bin/claude"),
        PathBuf::from("/usr/bin/claude"),
    ]);
    candidates
}

/// Run and verify the vendor-owned Claude Code login flow. GnomeAI never
/// receives or persists the OAuth token.
pub async fn login_with_claude() -> Result<()> {
    let program = claude_executable();

    // Claude Code owns and refreshes its persisted account credentials. Avoid
    // opening the vendor login again while that saved session is still valid.
    let saved_status = tokio::process::Command::new(&program)
        .args(["auth", "status", "--text"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    if saved_status.is_ok_and(|status| status.success()) {
        return Ok(());
    }

    println!("\nGnomeAI-RS paused its UI for the official Claude Code login flow.\n");
    let status = tokio::process::Command::new(&program)
        .args(["auth", "login"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .with_context(|| cli_install_hint(CliFlavor::Claude, &program))?;
    if !status.success() {
        bail!("`{} auth login` exited with {status}", program.display());
    }

    let status = tokio::process::Command::new(&program)
        .args(["auth", "status", "--text"])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .context(
            "Claude Code login finished, but its authentication status could not be checked",
        )?;
    if !status.success() {
        bail!(
            "Claude Code completed the login command but still reports that it is not authenticated"
        );
    }
    Ok(())
}

/// Resolve the official Qwen Code executable for launch from a desktop
/// session whose PATH may not include the user's local bin directory.
pub fn qwen_executable() -> PathBuf {
    if let Some(path) = std::env::var_os("GNOMEF_QWEN_BIN").filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(path) = executable_in_path("qwen") {
        return path;
    }

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let npm_prefix = std::env::var_os("NPM_CONFIG_PREFIX").map(PathBuf::from);
    for candidate in qwen_user_candidates(home.as_deref(), npm_prefix.as_deref()) {
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(home) = home
        && let Ok(entries) = fs::read_dir(home.join(".qwen/bin/qwen"))
    {
        let mut versions = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("qwen-"))
            })
            .collect::<Vec<_>>();
        versions.sort();
        if let Some(path) = versions.pop() {
            return path;
        }
    }
    PathBuf::from("qwen")
}

fn qwen_user_candidates(home: Option<&Path>, npm_prefix: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(home) = home {
        candidates.extend([
            home.join(".local/bin/qwen"),
            home.join(".qwen/bin/qwen/qwen"),
            home.join(".npm-global/bin/qwen"),
            home.join(".npm/bin/qwen"),
        ]);
    }
    if let Some(prefix) = npm_prefix {
        candidates.push(prefix.join("bin/qwen"));
    }
    candidates.extend([
        PathBuf::from("/usr/local/bin/qwen"),
        PathBuf::from("/usr/bin/qwen"),
    ]);
    candidates
}

/// Query the models included in the authenticated Qwen Code subscription.
/// GnomeAI never reads the credentials file or stores the OAuth session.
pub async fn list_qwen_models() -> Result<Vec<String>> {
    let program = qwen_executable();
    let output = tokio::process::Command::new(&program)
        .arg("--list-models")
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| cli_install_hint(CliFlavor::Qwen, &program))?;
    if !output.status.success() {
        bail!(
            "`{} --list-models` exited with {}: {}",
            program.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
                .trim()
                .chars()
                .take(1000)
                .collect::<String>()
        );
    }
    Ok(parse_qwen_models(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_qwen_models(output: &str) -> Vec<String> {
    let mut models = Vec::new();
    for line in output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if line == "MODEL" || line.starts_with("Warning:") {
            continue;
        }
        let model = line
            .strip_suffix(')')
            .and_then(|line| line.rsplit_once(" (").map(|(name, _)| name.trim()))
            .filter(|name| !name.is_empty())
            .unwrap_or(line);
        models.push(model.to_string());
    }
    models.sort();
    models.dedup();
    models
}

/// Run the vendor-owned Qwen Code authentication flow. The Qwen CLI owns the
/// OAuth token and refresh cycle; GnomeAI only verifies that a usable
/// subscription model is visible afterwards.
pub async fn login_with_qwen() -> Result<()> {
    if list_qwen_models()
        .await
        .is_ok_and(|models| !models.is_empty())
    {
        return Ok(());
    }

    let program = qwen_executable();
    println!(
        "\nGnomeAI-RS paused its UI for the official Qwen Code login flow.\n\
         In the Qwen prompt, run `/auth`, complete sign-in, then run `/quit`.\n"
    );
    let status = tokio::process::Command::new(&program)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .with_context(|| cli_install_hint(CliFlavor::Qwen, &program))?;
    if !status.success() {
        bail!("`{}` exited with {status}", program.display());
    }
    if list_qwen_models()
        .await
        .is_ok_and(|models| !models.is_empty())
    {
        return Ok(());
    }
    bail!(
        "Qwen Code exited, but no authenticated subscription models are available; \
         run `qwen` and use `/auth`, then try again"
    )
}

fn cli_prompt(messages: &[Message]) -> String {
    let mut prompt = String::from(
        "You are being invoked by GnomeAI-RS as its account-authenticated coding provider. \
         Work directly in the current workspace, satisfy the latest user request, verify your \
         work, and finish with a concise summary. For graphical desktop tasks, prefer the installed \
         helper's semantic interface: `gnomeai-desktop inspect [QUERY] [LIMIT]` returns AT-SPI \
         targets; use `gnomeai-desktop activate TARGET [ACTION]`, `set_text TARGET TEXT`, or \
         `focus TARGET`. It is faster and survives window resizing. Only when a control is absent, \
         use `observe OUTPUT.png` followed by click/type/key/scroll, and inspect the PNG before \
         choosing coordinates. For work on a paired weak device, run `gnomeai-hubctl list`, then \
         `gnomeai-hubctl exec NODE_ID -- COMMAND`; never guess a node ID. Remote root additionally \
         requires the per-device policy selected in the GnomeAI graphical app. Only when the user \
         explicitly asks to learn a reusable workflow, write a JSON spec with name, description, \
         instructions, optional POSIX-shell script and platforms, then call `gnomeai-hubctl learn \
         SPEC.json`; learning never runs it. Use `gnomeai-hubctl run-skill NAME` separately. Relevant \
         conversation follows.\n\n",
    );
    let host_context = delegated_host_context(messages);
    if !host_context.is_empty() {
        prompt.push_str(
            "HOST CONTEXT:\nThe following installed skills and persistent memories come from \
             GnomeAI-RS. If an applicable catalog entry is not already activated, read its listed \
             SKILL.md with your own read tool before acting. Skill declarations never grant \
             additional permissions.\n",
        );
        prompt.push_str(&host_context);
        prompt.push_str("\n\n");
    }
    for message in messages {
        match message {
            Message::System { .. } => {}
            Message::User { content } => {
                prompt.push_str("USER:\n");
                prompt.push_str(&user_content_for_display(content));
                prompt.push_str("\n\n");
            }
            Message::Assistant { content, .. } if !content.is_empty() => {
                prompt.push_str("ASSISTANT:\n");
                prompt.push_str(content);
                prompt.push_str("\n\n");
            }
            Message::Tool { content, .. } => {
                prompt.push_str("TOOL RESULT:\n");
                prompt.push_str(content);
                prompt.push_str("\n\n");
            }
            Message::Assistant { .. } => {}
        }
    }
    prompt
}

fn cli_install_hint(flavor: CliFlavor, program: &Path) -> String {
    match flavor {
        CliFlavor::Claude => format!(
            "cannot start `{}`; install the official `claude-code` package, or set \
             GNOMEF_CLAUDE_BIN to the Claude Code executable",
            program.display()
        ),
        CliFlavor::Qwen => format!(
            "cannot start `{}`; install Qwen Code from qwenlm/qwen-code, or set \
             GNOMEF_QWEN_BIN to the Qwen Code executable",
            program.display()
        ),
    }
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

fn parse_sse(resp: reqwest::Response) -> impl futures_util::Stream<Item = Result<Delta>> {
    async_stream::try_stream! {
        let mut bytes = resp.bytes_stream();
        let mut buf = String::new();

        // index -> partially assembled call
        let mut pending: HashMap<u32, ToolCall> = HashMap::new();
        let mut text_acc = String::new();
        let mut usage = Usage::default();
        let mut reason = StopReason::Stop;

        'outer: while let Some(chunk) = bytes.next().await {
            buf.push_str(&String::from_utf8_lossy(&chunk?));

            // SSE events are separated by a blank line. Anything short of that
            // is a partial frame — leave it in the buffer.
            while let Some((pos, delimiter_len)) = frame_boundary(&buf) {
                let frame: String = buf.drain(..pos + delimiter_len).collect();

                for line in frame.lines() {
                    let Some(data) = line.strip_prefix("data:") else { continue };
                    let data = data.trim();

                    if data == "[DONE]" {
                        break 'outer;
                    }

                    let Ok(v) = serde_json::from_str::<Value>(data) else { continue };

                    if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
                        usage.input_tokens = u["prompt_tokens"].as_i64().unwrap_or(0);
                        usage.output_tokens = u["completion_tokens"].as_i64().unwrap_or(0);
                    }

                    let Some(choice) = v["choices"].get(0) else { continue };

                    if let Some(fr) = choice["finish_reason"].as_str() {
                        reason = match fr {
                            "tool_calls" | "function_call" => StopReason::ToolCalls,
                            "length" => StopReason::Length,
                            _ => StopReason::Stop,
                        };
                    }

                    let delta = &choice["delta"];

                    // Some servers expose reasoning under different keys.
                    for key in ["reasoning_content", "reasoning"] {
                        if let Some(r) = delta[key].as_str() {
                            if !r.is_empty() {
                                yield Delta::Reasoning(r.to_string());
                            }
                        }
                    }

                    if let Some(t) = delta["content"].as_str() {
                        if !t.is_empty() {
                            text_acc.push_str(t);
                            yield Delta::Text(t.to_string());
                        }
                    }

                    // Fragment assembly. `index` is the only stable key; `id`
                    // and `name` arrive once and then never again.
                    if let Some(calls) = delta["tool_calls"].as_array() {
                        for c in calls {
                            let idx = c["index"].as_u64().unwrap_or(0) as u32;
                            let entry = pending.entry(idx).or_insert_with(|| ToolCall {
                                id: String::new(),
                                name: String::new(),
                                arguments: String::new(),
                            });

                            if let Some(id) = c["id"].as_str() {
                                if !id.is_empty() {
                                    entry.id = id.to_string();
                                }
                            }
                            if let Some(n) = c["function"]["name"].as_str() {
                                if !n.is_empty() {
                                    entry.name = n.to_string();
                                }
                            }
                            if let Some(a) = c["function"]["arguments"].as_str() {
                                entry.arguments.push_str(a);
                            }
                        }
                    }
                }
            }
        }

        // Emit assembled calls in index order — the model chose that order and
        // for sequential edits it matters.
        let mut assembled: Vec<(u32, ToolCall)> = pending.into_iter().collect();
        assembled.sort_by_key(|(i, _)| *i);

        let mut emitted = 0usize;
        for (_, mut call) in assembled {
            if call.name.is_empty() {
                continue;
            }
            if call.id.is_empty() {
                call.id = uuid::Uuid::new_v4().to_string();
            }
            if call.arguments.trim().is_empty() {
                call.arguments = "{}".to_string();
            }
            emitted += 1;
            yield Delta::ToolCall(call);
        }

        // Structured field was empty but the model may have written the call
        // into the prose. Common with local models on templates that never got
        // tool support wired up.
        if emitted == 0 {
            for call in salvage_tool_calls(&text_acc) {
                emitted += 1;
                yield Delta::ToolCall(call);
            }
        }

        if emitted > 0 {
            reason = StopReason::ToolCalls;
        }

        yield Delta::Done { reason, usage };
    }
}

fn frame_boundary(buffer: &str) -> Option<(usize, usize)> {
    match (buffer.find("\n\n"), buffer.find("\r\n\r\n")) {
        (Some(lf), Some(crlf)) if crlf < lf => Some((crlf, 4)),
        (Some(lf), _) => Some((lf, 2)),
        (None, Some(crlf)) => Some((crlf, 4)),
        (None, None) => None,
    }
}

/// Last-resort extraction of a tool call embedded in assistant text.
///
/// Looks for a fenced JSON object carrying `name` plus `arguments`. Deliberately
/// conservative: a false positive turns a normal answer into a phantom tool
/// call, which is worse than missing one.
fn salvage_tool_calls(text: &str) -> Vec<ToolCall> {
    let mut out = Vec::new();

    for block in text.split("```") {
        let body = block.trim_start_matches("json").trim();
        if !body.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(body) else {
            continue;
        };

        let Some(name) = v["name"].as_str().or_else(|| v["tool"].as_str()) else {
            continue;
        };

        let args = v
            .get("arguments")
            .or_else(|| v.get("parameters"))
            .or_else(|| v.get("input"))
            .cloned()
            .unwrap_or_else(|| json!({}));

        out.push(ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            arguments: if args.is_string() {
                args.as_str().unwrap().to_string()
            } else {
                args.to_string()
            },
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn salvages_fenced_call() {
        let text =
            "I'll check.\n\n```json\n{\"name\":\"shell\",\"arguments\":{\"cmd\":\"ls\"}}\n```";
        let calls = salvage_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell");
    }

    #[test]
    fn ignores_plain_prose() {
        assert!(salvage_tool_calls("Here is what I found in the file.").is_empty());
    }

    #[test]
    fn delegated_context_keeps_skills_and_memory_but_not_arbitrary_system_text() {
        let messages = vec![
            Message::System {
                content: "internal provider secret".into(),
            },
            Message::System {
                content: "base\n--- Installed Agent Skills catalog ---\n- rust-review\n\
                          Cross-Conversation Memory\n- prefers Romanian"
                    .into(),
            },
            Message::System {
                content: "<activated_skill name=\"rust-review\">Review carefully</activated_skill>"
                    .into(),
            },
        ];
        let context = delegated_host_context(&messages);
        assert!(context.contains("rust-review"));
        assert!(context.contains("prefers Romanian"));
        assert!(context.contains("Review carefully"));
        assert!(!context.contains("internal provider secret"));
        assert!(!context.contains("base\n"));
    }

    #[test]
    fn accepts_lf_and_crlf_sse_boundaries() {
        assert_eq!(frame_boundary("data: one\n\nrest"), Some((9, 2)));
        assert_eq!(frame_boundary("data: one\r\n\r\nrest"), Some((9, 4)));
    }

    #[test]
    fn current_openai_models_use_modern_token_limit() {
        let mut provider = OpenAiCompatible::named("OpenAI", "https://api.openai.com/v1", None);
        provider.use_max_completion_tokens = true;
        let request = Request {
            model: "gpt-5.6-terra".into(),
            reasoning_effort: None,
            messages: vec![Message::User {
                content: "hello".into(),
            }],
            tools: Vec::new(),
            max_tokens: 123,
            delegated_tools: Vec::new(),
            delegated_tool_executor: None,
            mcp_servers: Vec::new(),
        };
        let body = provider.body(&request);
        assert_eq!(body["max_completion_tokens"], 123);
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn openai_encoding_normalizes_pasted_image_parts() {
        let encoded = encode_message(&Message::User {
            content: serde_json::to_string(&json!([
                {"type": "input_text", "text": "describe this"},
                {
                    "type": "input_image",
                    "image_url": "data:image/png;base64,cG5n"
                }
            ]))
            .unwrap(),
        });

        assert_eq!(encoded["content"][0]["type"], "text");
        assert_eq!(encoded["content"][0]["text"], "describe this");
        assert_eq!(encoded["content"][1]["type"], "image_url");
        assert_eq!(
            encoded["content"][1]["image_url"]["url"],
            "data:image/png;base64,cG5n"
        );
    }

    #[test]
    fn text_only_encoding_removes_image_bytes_but_keeps_the_prompt() {
        let message = Message::User {
            content: serde_json::to_string(&json!([
                {"type": "text", "text": "descrie poza"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,secret"}}
            ]))
            .unwrap(),
        };
        let encoded = encode_message_text_only(&message);
        let content = encoded["content"].as_str().unwrap();
        assert!(content.contains("descrie poza"));
        assert!(content.contains("text-only"));
        assert!(!content.contains("image_url"));
        assert!(!content.contains("secret"));
    }

    #[test]
    fn anthropic_encoding_translates_base64_and_remote_images() {
        let messages = vec![Message::User {
            content: serde_json::to_string(&json!([
                {"type": "text", "text": "compare"},
                {
                    "type": "image_url",
                    "image_url": {"url": "data:image/png;base64,cG5n"}
                },
                {
                    "type": "image_url",
                    "image_url": {"url": "https://example.com/image.webp"}
                }
            ]))
            .unwrap(),
        }];
        let encoded = encode_anthropic_messages(&messages);

        assert_eq!(encoded[0]["content"][1]["type"], "image");
        assert_eq!(encoded[0]["content"][1]["source"]["type"], "base64");
        assert_eq!(
            encoded[0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(encoded[0]["content"][1]["source"]["data"], "cG5n");
        assert_eq!(encoded[0]["content"][2]["source"]["type"], "url");
        assert_eq!(
            encoded[0]["content"][2]["source"]["url"],
            "https://example.com/image.webp"
        );
    }

    #[test]
    fn multipart_display_never_exposes_base64() {
        let content = serde_json::to_string(&json!([
            {"type": "text", "text": "what is shown?"},
            {
                "type": "image_url",
                "image_url": {"url": "data:image/png;base64,very-secret-pixels"}
            }
        ]))
        .unwrap();
        let display = user_content_for_display(&content);

        assert!(display.contains("what is shown?"));
        assert!(display.contains("image attached"));
        assert!(!display.contains("very-secret-pixels"));
    }

    #[test]
    fn anthropic_encoding_preserves_tool_round_trip() {
        let messages = vec![
            Message::Assistant {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"README.md"}"#.into(),
                }],
            },
            Message::Tool {
                call_id: "call-1".into(),
                content: "contents".into(),
            },
        ];
        let encoded = encode_anthropic_messages(&messages);
        assert_eq!(encoded[0]["content"][0]["type"], "tool_use");
        assert_eq!(encoded[0]["content"][0]["input"]["path"], "README.md");
        assert_eq!(encoded[1]["content"][0]["type"], "tool_result");
        assert_eq!(encoded[1]["content"][0]["tool_use_id"], "call-1");
    }

    #[test]
    fn cli_commands_map_sandbox_without_credentials() {
        let (_, claude) = cli_command(
            CliFlavor::Claude,
            Path::new("/tmp/project"),
            SandboxMode::ReadOnly,
            "default",
            None,
            None,
        );
        assert!(
            claude
                .windows(2)
                .any(|args| args == ["--permission-mode", "plan"])
        );
    }

    #[test]
    fn qwen_cli_uses_stream_json_and_the_subscription_model() {
        let (program, qwen) = cli_command(
            CliFlavor::Qwen,
            Path::new("/tmp/project"),
            SandboxMode::Normal,
            "Qwen4-Max",
            Some("high"),
            None,
        );

        assert!(program.ends_with("qwen"));
        assert!(
            qwen.windows(2)
                .any(|args| args == ["--output-format", "stream-json"])
        );
        assert!(qwen.windows(2).any(|args| args == ["--model", "Qwen4-Max"]));
        assert!(
            qwen.windows(2)
                .any(|args| args == ["--reasoning-effort", "high"])
        );
        assert!(
            qwen.iter()
                .any(|arg| arg == "--dangerously-skip-permissions")
        );
    }

    #[test]
    fn qwen_model_list_uses_public_names() {
        let models = parse_qwen_models(
            "MODEL\n\
             Qwen4-Max (qwen-subscription/qwen4-max)\n\
             Qwen3.8-Max (qwen-subscription/qwen3.8-max)\n\
             Qwen3.8-Flash (qwen-subscription/qwen3.8-flash)\n",
        );

        assert_eq!(models, vec!["Qwen3.8-Flash", "Qwen3.8-Max", "Qwen4-Max"]);
    }

    #[test]
    fn claude_cli_receives_only_the_explicit_temporary_mcp_config() {
        let path = Path::new("/tmp/gnomeai-test-mcp.json");
        let (_, claude) = cli_command(
            CliFlavor::Claude,
            Path::new("/tmp/project"),
            SandboxMode::Normal,
            "default",
            None,
            Some(path),
        );
        assert!(
            claude
                .windows(2)
                .any(|args| args == ["--mcp-config", path.to_str().unwrap()])
        );
        assert!(claude.iter().any(|arg| arg == "--strict-mcp-config"));
    }

    #[test]
    fn claude_mcp_config_is_private_complete_and_ephemeral() {
        use std::os::unix::fs::PermissionsExt as _;

        let mut server = McpServerConfig {
            name: "browseros".into(),
            url: "http://127.0.0.1:9239/mcp".into(),
            ..McpServerConfig::default()
        };
        server
            .headers
            .insert("Authorization".into(), "Bearer test".into());
        let config = TemporaryMcpConfig::create(&[server]).unwrap().unwrap();
        let path = config.path.clone();
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            value["mcpServers"]["browseros"]["url"],
            "http://127.0.0.1:9239/mcp"
        );
        assert_eq!(
            value["mcpServers"]["browseros"]["headers"]["Authorization"],
            "Bearer test"
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(config);
        assert!(!path.exists());
    }

    #[test]
    fn recall_classifier_retries_transient_but_not_authentication_errors() {
        assert!(retryable_provider_error(&anyhow::anyhow!(
            "upstream status 503 unavailable"
        )));
        assert!(retryable_provider_error(&anyhow::anyhow!(
            "connection reset by peer"
        )));
        assert!(!retryable_provider_error(&anyhow::anyhow!(
            "401 invalid API key"
        )));
        assert!(!retryable_provider_error(&anyhow::anyhow!("unknown model")));
    }

    #[test]
    fn claude_candidates_cover_desktop_and_native_installs() {
        let candidates =
            claude_user_candidates(Some(Path::new("/home/adrian")), Some(Path::new("/opt/npm")));
        assert!(candidates.contains(&PathBuf::from("/home/adrian/.local/bin/claude")));
        assert!(candidates.contains(&PathBuf::from("/home/adrian/.claude/bin/claude")));
        assert!(candidates.contains(&PathBuf::from("/opt/npm/bin/claude")));
        assert!(candidates.contains(&PathBuf::from("/usr/bin/claude")));
    }
}

/// End-to-end provider tests against a local one-shot HTTP server: real
/// sockets, real reqwest, canned responses. Covers streaming, tool calling,
/// authentication headers, 401/429, and unknown models.
#[cfg(test)]
mod http_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Accept one connection, read one full request, answer, hand the raw
    /// request text back for assertions.
    async fn one_shot_server(response: String) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if let Some(head_end) = find(&request, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..head_end]).to_string();
                    let content_length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    if request.len() >= head_end + 4 + content_length {
                        break;
                    }
                }
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.ok();
            String::from_utf8_lossy(&request).to_string()
        });
        (format!("http://{addr}/v1"), handle)
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn sse_response(frames: &[&str]) -> String {
        let body = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect::<String>();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        )
    }

    fn error_response(status_line: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn request(model: &str) -> Request {
        Request {
            model: model.into(),
            reasoning_effort: None,
            messages: vec![Message::User {
                content: "salut".into(),
            }],
            tools: vec![ToolSpec {
                name: "shell".into(),
                description: "run a command".into(),
                parameters: json!({"type": "object"}),
            }],
            max_tokens: 128,
            delegated_tools: Vec::new(),
            delegated_tool_executor: None,
            mcp_servers: Vec::new(),
        }
    }

    async fn drain(
        mut stream: BoxStream<'static, Result<Delta>>,
    ) -> (String, Vec<ToolCall>, StopReason, Usage) {
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut reason = StopReason::Stop;
        let mut usage = Usage::default();
        while let Some(delta) = stream.next().await {
            match delta.unwrap() {
                Delta::Text(t) => text.push_str(&t),
                Delta::ToolCall(call) => calls.push(call),
                Delta::Done {
                    reason: r,
                    usage: u,
                } => {
                    reason = r;
                    usage = u;
                }
                Delta::Reasoning(_) => {}
            }
        }
        (text, calls, reason, usage)
    }

    #[tokio::test]
    async fn openai_streams_text_sends_auth_and_reports_usage() {
        let (base, server) = one_shot_server(sse_response(&[
            r#"{"choices":[{"index":0,"delta":{"content":"Sal"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"ut"},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":2}}"#,
            "[DONE]",
        ]))
        .await;

        let provider = OpenAiCompatible::named("test", base, Some("test-key".into()));
        let stream = provider.stream(request("test-model")).await.unwrap();
        let (text, calls, reason, usage) = drain(stream).await;

        assert_eq!(text, "Salut");
        assert!(calls.is_empty());
        assert_eq!(reason, StopReason::Stop);
        assert_eq!(usage.input_tokens, 7);
        assert_eq!(usage.output_tokens, 2);

        let raw = server.await.unwrap();
        let lowered = raw.to_lowercase();
        assert!(lowered.contains("authorization: bearer test-key"));
        assert!(raw.contains(r#""model":"test-model""#));
        assert!(raw.contains(r#""stream":true"#));
    }

    #[tokio::test]
    async fn openai_assembles_tool_call_fragments_across_chunks() {
        let (base, _server) = one_shot_server(sse_response(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"comm"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]))
        .await;

        let provider = OpenAiCompatible::named("test", base, None);
        let stream = provider.stream(request("test-model")).await.unwrap();
        let (_, calls, reason, _) = drain(stream).await;

        assert_eq!(reason, StopReason::ToolCalls);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "shell");
        assert_eq!(calls[0].arguments, r#"{"command":"ls"}"#);
    }

    #[tokio::test]
    async fn openai_401_bad_key_is_a_clear_error() {
        let (base, _server) = one_shot_server(error_response(
            "401 Unauthorized",
            r#"{"error":{"message":"Incorrect API key provided"}}"#,
        ))
        .await;

        let provider = OpenAiCompatible::named("test", base, Some("bad-key".into()));
        let error = provider
            .stream(request("test-model"))
            .await
            .err()
            .expect("401 must fail")
            .to_string();
        assert!(error.contains("401"), "missing status in: {error}");
        assert!(
            error.contains("Incorrect API key"),
            "missing body in: {error}"
        );
    }

    #[tokio::test]
    #[ignore = "requires an authenticated Qwen Code subscription"]
    async fn qwen_code_live_smoke() {
        login_with_qwen().await.unwrap();
        let provider = CliProvider::new(
            "Qwen Code Subscription",
            CliFlavor::Qwen,
            std::env::current_dir().unwrap(),
            SandboxMode::ReadOnly,
        );
        let mut stream = provider
            .stream(Request {
                model: "Qwen4-Max".into(),
                reasoning_effort: None,
                messages: vec![Message::User {
                    content: "Reply with exactly QWEN_CODE_PROVIDER_OK".into(),
                }],
                tools: Vec::new(),
                max_tokens: 64,
                delegated_tools: Vec::new(),
                delegated_tool_executor: None,
                mcp_servers: Vec::new(),
            })
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(delta) = stream.next().await {
            match delta.unwrap() {
                Delta::Text(chunk) => text.push_str(&chunk),
                Delta::Done { .. } => break,
                Delta::Reasoning(_) | Delta::ToolCall(_) => {}
            }
        }
        assert!(text.contains("QWEN_CODE_PROVIDER_OK"), "{text}");
    }

    #[tokio::test]
    async fn openai_429_rate_limit_is_a_clear_error() {
        let (base, _server) = one_shot_server(error_response(
            "429 Too Many Requests",
            r#"{"error":{"message":"Rate limit reached, retry later"}}"#,
        ))
        .await;

        let provider = OpenAiCompatible::named("test", base, Some("key".into()));
        let error = provider
            .stream(request("test-model"))
            .await
            .err()
            .expect("429 must fail")
            .to_string();
        assert!(error.contains("429"), "missing status in: {error}");
        assert!(error.contains("Rate limit"), "missing body in: {error}");
    }

    #[tokio::test]
    async fn openai_unknown_model_surfaces_the_provider_message() {
        let (base, _server) = one_shot_server(error_response(
            "404 Not Found",
            r#"{"error":{"message":"The model `no-such-model` does not exist"}}"#,
        ))
        .await;

        let provider = OpenAiCompatible::named("test", base, Some("key".into()));
        let error = provider
            .stream(request("no-such-model"))
            .await
            .err()
            .expect("unknown model must fail")
            .to_string();
        assert!(error.contains("404"), "missing status in: {error}");
        assert!(error.contains("no-such-model"), "missing model in: {error}");
    }

    #[tokio::test]
    async fn openai_retries_once_without_stream_options() {
        // First request is answered 400 blaming stream_options; the retry
        // must succeed without the field.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let reject = error_response(
                "400 Bad Request",
                r#"{"error":{"message":"unknown field stream_options"}}"#,
            );
            let accept = sse_response(&[
                r#"{"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ]);
            let mut second_body = String::new();
            for (index, response) in [reject, accept].into_iter().enumerate() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(head_end) = find(&request, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..head_end]).to_string();
                        let content_length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= head_end + 4 + content_length {
                            break;
                        }
                    }
                }
                if index == 1 {
                    second_body = String::from_utf8_lossy(&request).to_string();
                }
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.ok();
            }
            second_body
        });

        let provider = OpenAiCompatible::named("test", format!("http://{addr}/v1"), None);
        let stream = provider.stream(request("test-model")).await.unwrap();
        let (text, _, reason, _) = drain(stream).await;
        assert_eq!(text, "ok");
        assert_eq!(reason, StopReason::Stop);

        let second = server.await.unwrap();
        assert!(!second.contains("stream_options"));
    }

    #[tokio::test]
    async fn openai_retries_image_as_text_when_server_rejects_multipart() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let reject = error_response(
                "400 Bad Request",
                r#"{"error":{"message":"unknown variant `image_url`, expected `text`"}}"#,
            );
            let accept = sse_response(&[
                r#"{"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ]);
            let mut second_body = String::new();
            for (index, response) in [reject, accept].into_iter().enumerate() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(head_end) = find(&request, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..head_end]);
                        let content_length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= head_end + 4 + content_length {
                            break;
                        }
                    }
                }
                if index == 1 {
                    second_body = String::from_utf8_lossy(&request).to_string();
                }
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.ok();
            }
            second_body
        });

        let provider = OpenAiCompatible::named("test", format!("http://{addr}/v1"), None);
        let mut req = request("text-only-model");
        req.messages = vec![Message::User {
            content: serde_json::to_string(&json!([
                {"type": "text", "text": "citește"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,cG5n"}}
            ]))
            .unwrap(),
        }];
        let stream = provider.stream(req).await.unwrap();
        let (text, _, reason, _) = drain(stream).await;
        assert_eq!(text, "ok");
        assert_eq!(reason, StopReason::Stop);

        let second = server.await.unwrap();
        assert!(second.contains("citește"));
        assert!(!second.contains("image_url"));
        assert!(!second.contains("cG5n"));
    }

    #[tokio::test]
    async fn anthropic_streams_text_and_tool_use() {
        let (base, server) = one_shot_server(sse_response(&[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":11,"output_tokens":1}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Verific."}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"shell","input":{}}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"ls\"}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}"#,
            r#"{"type":"message_stop"}"#,
        ]))
        .await;

        let provider = Anthropic::new("anthropic", base, "sk-ant-test");
        let stream = provider.stream(request("claude-x")).await.unwrap();
        let (text, calls, reason, usage) = drain(stream).await;

        assert_eq!(text, "Verific.");
        assert_eq!(reason, StopReason::ToolCalls);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_1");
        assert_eq!(calls[0].name, "shell");
        assert_eq!(calls[0].arguments, r#"{"command":"ls"}"#);
        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.output_tokens, 9);

        let raw = server.await.unwrap();
        let lowered = raw.to_lowercase();
        assert!(lowered.contains("x-api-key: sk-ant-test"));
        assert!(lowered.contains("anthropic-version:"));
    }

    #[tokio::test]
    async fn anthropic_401_bad_key_is_a_clear_error() {
        let (base, _server) = one_shot_server(error_response(
            "401 Unauthorized",
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        ))
        .await;

        let provider = Anthropic::new("anthropic", base, "wrong");
        let error = provider
            .stream(request("claude-x"))
            .await
            .err()
            .expect("401 must fail")
            .to_string();
        assert!(error.contains("401"), "missing status in: {error}");
        assert!(
            error.contains("invalid x-api-key"),
            "missing body in: {error}"
        );
    }
}
