//! The Anthropic Messages API backend (`POST /v1/messages`).
//!
//! Note the differences from the OpenAI dialect that this adapter papers over:
//! - the system prompt is a top-level `system` field, not a message;
//! - message content is a list of content blocks (`{"type":"text", …}`);
//! - `max_tokens` is mandatory (a conservative output bound, unrelated to
//!   the model's input context window);
//! - streaming deltas arrive as `content_block_delta` events with
//!   `delta.text`, and the model list is `{"data":[{"id": …}]}`.
//! - reasoning streams as `thinking` blocks (`thinking_delta`, then a
//!   `signature_delta`). The text streams as reasoning events, and the blocks
//!   before each `tool_use` are kept verbatim in that call's signature:
//!   the API requires them back, unmodified, with the tool results.
//! - Tool calling uses `tools` + `tool_use` blocks and `tool_result` in user messages.

use super::{bounded_body, check_request_size, publish_usage, ChatBackend, HttpTimeouts};
use crate::api::error::{classify_failure, error_detail};
use crate::api::sse::SseReader;
use crate::api::types::{
    CompletionRequest, Failure, ReasoningEffort, Role, StreamEvent, TokenUsage, ToolCall,
    MAX_TOOL_ARGUMENT_BYTES, MAX_TOOL_CALLS_PER_TURN,
};
use crate::tools;
use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::mpsc::Sender;

pub struct AnthropicBackend {
    http: Client,
    api_key: String,
    base_url: String,
    /// How long the stream may stay quiet between chunks before the
    /// connection counts as dead. There is deliberately no whole-request
    /// timeout: it would cut long generations off mid-answer.
    idle_timeout: Duration,
}

impl AnthropicBackend {
    pub fn new(api_key: String, base_url: String, timeouts: HttpTimeouts) -> Self {
        Self {
            http: Client::builder()
                .connect_timeout(timeouts.connect)
                .build()
                .expect("HTTP client"),
            api_key,
            base_url: base_url.trim_end_matches('/').into(),
            idle_timeout: timeouts.idle,
        }
    }

    async fn list_models_inner(&self) -> Result<Vec<String>> {
        let url = format!("{}/models", self.base_url);
        let response = tokio::time::timeout(
            self.idle_timeout,
            self.http
                .get(url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .send(),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "model list request timed out after {}s",
                self.idle_timeout.as_secs()
            )
        })?
        .context("sending GET /models request")?;
        let status = response.status();
        let bytes = bounded_body(response, self.idle_timeout).await
            .context("reading the model list response")?;
        if !status.is_success() {
            return Err(anyhow!(
                "model list request failed (HTTP {}): {}",
                status,
                error_detail(&String::from_utf8_lossy(&bytes))
            ));
        }
        let value: Value = serde_json::from_slice(&bytes)
            .context("parsing the model list response")?;
        let mut ids = value["data"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter_map(|item| item["id"].as_str().map(str::to_string))
            .collect::<Vec<_>>();
        ids.sort_by_key(|id| id.to_ascii_lowercase());
        if ids.is_empty() {
            return Err(anyhow!("the endpoint returned no models"));
        }
        Ok(ids)
    }

    async fn stream_inner(
        &self,
        request: CompletionRequest,
        tx: Sender<StreamEvent>,
    ) -> Result<(), Failure> {
        let body = request_body(&request)?;

        check_request_size(&body)?;

        let url = format!("{}/messages", self.base_url);
        let response = self
            .http
            .post(url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send();
        let response = tokio::time::timeout(self.idle_timeout, response)
            .await
            .map_err(|_| Failure::Transient(format!(
                "request headers timed out after {}s", self.idle_timeout.as_secs()
            )))?
            .map_err(|error| Failure::Transient(format!("request failed: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = bounded_body(response, self.idle_timeout).await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_else(|error| format!("reading error response failed: {error}"));
            return Err(classify_failure(status.as_u16(), &body));
        }
        let mut stream = response.bytes_stream();
        let mut reader = SseReader::new();
        // Keep-alive pings do not count as progress: require actual answer
        // text or tool-call data within the configured progress window.
        let mut progress_deadline = std::time::Instant::now() + self.idle_timeout;
        let mut emitted = false;
        let mut usage = None;
        let mut stop_reason = String::new();
        let mut saw_message_stop = false;
        let mut tool_builders: BTreeMap<usize, AnthropicToolBuilder> = BTreeMap::new();
        let mut completed_calls: BTreeMap<usize, ToolCall> = BTreeMap::new();
        // Reasoning blocks: the one being streamed, and the finished ones
        // waiting for the next tool_use block to carry them.
        let mut open_thinking: BTreeMap<usize, Value> = BTreeMap::new();
        let mut finished_thinking: Vec<Value> = Vec::new();

        let mut stream_ended = false;
        loop {
            // Idle-timeout guard: a stream may run as long as it keeps
            // producing chunks, but a connection that stays quiet past
            // `idle_timeout` is dead and must not hang the UI forever.
            // When the stream closes cleanly, whatever trailing frame the
            // reader still holds (a provider may end without a final
            // newline) is processed too — losing it can truncate tool-call
            // arguments.
            let payloads = if stream_ended {
                break;
            } else {
                let remaining = progress_deadline.saturating_duration_since(std::time::Instant::now());
                match tokio::time::timeout(remaining, stream.next()).await {
                    Ok(Some(Ok(chunk))) => reader.feed(&chunk)
                        .map_err(|error| Failure::Fatal(error.into()))?,
                    Ok(Some(Err(error))) => {
                        return Err(if emitted {
                            Failure::Fatal(format!(
                                "stream interrupted after output started: {error}"
                            ))
                        } else {
                            Failure::Transient(format!(
                                "stream interrupted before any output: {error}"
                            ))
                        });
                    }
                    Ok(None) => {
                        stream_ended = true;
                        reader.flush()
                    }
                    Err(_elapsed) => {
                        let secs = self.idle_timeout.as_secs();
                        return Err(if emitted {
                            Failure::Fatal(format!(
                                "no model progress for {secs}s after output started"
                            ))
                        } else {
                            Failure::Transient(format!(
                                "no model progress for {secs}s before any output"
                            ))
                        });
                    }
                }
            };
            for data in payloads {
                // Gateways sometimes send junk or keep-alive lines: skip
                // them. They are not progress, so a stream of nothing but
                // junk still ends at the idle timeout.
                let Ok(value) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if let Some(next) = parse_usage(&value, usage) {
                    usage = Some(next);
                }
                match value["type"].as_str() {
                    Some("content_block_start") => {
                        let index = value["index"].as_u64().unwrap_or(0) as usize;
                        if let Some(block_type) = value["content_block"]["type"].as_str() {
                            if block_type == "thinking" {
                                open_thinking.insert(
                                    index,
                                    json!({"type": "thinking", "thinking": "", "signature": ""}),
                                );
                            } else if block_type == "redacted_thinking" {
                                // Opaque safety-redacted reasoning: replay as received.
                                finished_thinking.push(value["content_block"].clone());
                            } else if block_type == "tool_use" {
                                let id = value["content_block"]["id"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string();
                                let name = value["content_block"]["name"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string();
                                if id.len() > 256 || name.len() > 256
                                    || tool_builders.len() + completed_calls.len() >= MAX_TOOL_CALLS_PER_TURN
                                {
                                    return Err(Failure::Fatal("tool call exceeded the response limit".into()));
                                }
                                let fallback_input = value["content_block"]["input"].is_object()
                                    .then(|| serde_json::to_string(&value["content_block"]["input"]).unwrap_or_else(|_| "{}".into()));
                                if fallback_input.as_ref().is_some_and(|input| input.len() > MAX_TOOL_ARGUMENT_BYTES) {
                                    return Err(Failure::Fatal("tool arguments exceeded the size limit".into()));
                                }
                                if tool_builders.contains_key(&index) || completed_calls.contains_key(&index) {
                                    return Err(Failure::Fatal("duplicate tool block index in response".into()));
                                }
                                progress_deadline = std::time::Instant::now() + self.idle_timeout;
                                tool_builders.insert(index, AnthropicToolBuilder {
                                    id, name, input_json: String::new(), fallback_input,
                                    thinking: std::mem::take(&mut finished_thinking),
                                });
                            }
                        }
                    }
                    Some("content_block_delta") => {
                        let index = value["index"].as_u64().unwrap_or(0) as usize;
                        if let Some(block) = open_thinking.get_mut(&index) {
                            // Reasoning is progress: a long think must not
                            // look like a stalled stream.
                            let field = if value["delta"]["thinking"].is_string() {
                                "thinking"
                            } else {
                                "signature"
                            };
                            let piece = value["delta"][field].as_str().unwrap_or("");
                            let mut stored = block[field].as_str().unwrap_or("").to_string();
                            if stored.len().saturating_add(piece.len()) > MAX_TOOL_ARGUMENT_BYTES {
                                return Err(Failure::Fatal("reasoning block exceeded the size limit".into()));
                            }
                            stored.push_str(piece);
                            block[field] = Value::String(stored);
                            if !piece.is_empty() {
                                progress_deadline = std::time::Instant::now() + self.idle_timeout;
                            }
                            if field == "thinking" && !piece.is_empty() {
                                tx.send(StreamEvent::Reasoning(piece.into()))
                                    .await
                                    .map_err(|_| Failure::Fatal("stream receiver closed".into()))?;
                                emitted = true;
                            }
                            continue;
                        }
                        if let Some(text) = value["delta"]["text"].as_str() {
                            tx.send(StreamEvent::Delta(text.into()))
                                .await
                                .map_err(|_| Failure::Fatal("stream receiver closed".into()))?;
                            emitted = true;
                            if !text.is_empty() {
                                progress_deadline = std::time::Instant::now() + self.idle_timeout;
                            }
                        }
                        if let Some(partial) = value["delta"]["partial_json"].as_str() {
                            if let Some(builder) = tool_builders.get_mut(&index) {
                                if builder.input_json.len().saturating_add(partial.len()) > MAX_TOOL_ARGUMENT_BYTES {
                                    return Err(Failure::Fatal("tool arguments exceeded the size limit".into()));
                                }
                                builder.input_json.push_str(partial);
                                if !partial.is_empty() {
                                    progress_deadline = std::time::Instant::now() + self.idle_timeout;
                                }
                            }
                        }
                    }
                    Some("content_block_stop") => {
                        let index = value["index"].as_u64().unwrap_or(0) as usize;
                        if let Some(block) = open_thinking.remove(&index) {
                            finished_thinking.push(block);
                        }
                        if let Some(builder) = tool_builders.remove(&index) {
                            if builder.name.is_empty() {
                                return Err(Failure::Fatal("tool use omitted its function name".into()));
                            }
                            completed_calls.insert(index, builder.build());
                        }
                    }
                    Some("message_stop") => {
                        saw_message_stop = true;
                    }
                    Some("message_delta") => {
                        if let Some(reason) = value["delta"]["stop_reason"].as_str() {
                            stop_reason = reason.to_string();
                        }
                    }
                    Some("error") => {
                        if let Some(message) = value["error"]["message"].as_str() {
                            if emitted {
                                return Err(Failure::Fatal(format!(
                                    "API error mid-stream: {message}"
                                )));
                            }
                            return Err(classify_failure(0, message));
                        }
                    }
                    _ => {}
                }
            }
        }

        if !matches!(stop_reason.as_str(), "" | "end_turn" | "tool_use" | "stop_sequence") {
            return Err(Failure::Fatal(format!(
                "model stopped before completing its response ({stop_reason}); tool calls were not run"
            )));
        }
        if !saw_message_stop && (!tool_builders.is_empty() || !completed_calls.is_empty()) {
            return Err(Failure::Fatal("tool-call stream closed without message_stop; no calls were run".into()));
        }
        // Publish executable calls only after this attempt finished cleanly.
        // A retry/fallback cannot then leave calls from an abandoned attempt.
        for (index, builder) in tool_builders {
            if builder.name.is_empty() {
                return Err(Failure::Fatal("tool use omitted its function name".into()));
            }
            completed_calls.insert(index, builder.build());
        }
        publish_usage(&tx, usage).await?;
        for call in completed_calls.into_values() {
            tx.send(StreamEvent::ToolCall(call)).await
                .map_err(|_| Failure::Fatal("stream receiver closed".into()))?;
        }
        Ok(())
    }
}

fn parse_usage(value: &Value, previous: Option<TokenUsage>) -> Option<TokenUsage> {
    let input = value["message"].get("usage");
    if let Some(input) = input {
        return Some(TokenUsage {
            prompt_tokens: input["input_tokens"]
                .as_u64()?
                .saturating_add(input["cache_read_input_tokens"].as_u64().unwrap_or(0))
                .saturating_add(input["cache_creation_input_tokens"].as_u64().unwrap_or(0)),
            completion_tokens: input["output_tokens"].as_u64().unwrap_or(0),
        });
    }
    let output = value["usage"]["output_tokens"].as_u64()?;
    Some(TokenUsage {
        completion_tokens: output,
        ..previous?
    })
}

fn request_body(request: &CompletionRequest) -> Result<Value, Failure> {
    // The system prompt is a top-level field, not a turn.
    let mut system: Option<String> = None;
    let mut messages = Vec::with_capacity(request.messages.len());
    for message in &request.messages {
        match message.role {
            Role::System => {
                let mut prompt = system.take().unwrap_or_default();
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(&message.content);
                system = Some(prompt);
            }
            Role::Assistant => {
                // Check if assistant has tool_calls
                if let Some(tool_calls) = &message.tool_calls {
                    // Each call's reasoning blocks go back unmodified, right
                    // before it; the text follows the first call's reasoning,
                    // where the model wrote it.
                    let mut content_blocks = Vec::new();
                    let mut text = (!message.content.is_empty()).then_some(&message.content);
                    for tc in tool_calls {
                        content_blocks.extend(replayed_thinking(tc));
                        if let Some(text) = text.take() {
                            content_blocks.push(json!({ "type": "text", "text": text }));
                        }
                        let input: Value = serde_json::from_str(&tc.arguments).unwrap_or(json!({}));
                        content_blocks.push(json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": input
                        }));
                    }
                    messages.push(json!({
                        "role": "assistant",
                        "content": content_blocks
                    }));
                } else {
                    messages.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "text", "text": message.content }],
                    }));
                }
            }
            Role::User => {
                messages.push(json!({
                    "role": "user",
                    "content": [{ "type": "text", "text": message.content }],
                }));
            }
            Role::Tool => {
                // Tool result -> user message with tool_result block
                let tool_use_id = message
                    .tool_call_id
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string());
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": message.content
                    }]
                }));
            }
        }
    }
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_output_tokens,
        "stream": true,
    });
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    add_reasoning_effort(&mut body, &request.model, request.reasoning_effort)?;
    if let Some(text) = system {
        body["system"] = Value::String(text);
    }

    // Add tools if present
    if !request.tools.is_empty() {
        let tool_defs: Vec<crate::tools::ToolDefinition> = request
            .tools
            .iter()
            .map(|t| {
                crate::tools::ToolDefinition::new(&t.name, &t.description, t.parameters.clone())
            })
            .collect();
        body["tools"] = tools::to_anthropic_tools(&tool_defs);
    }
    Ok(body)
}

fn add_reasoning_effort(
    body: &mut Value,
    model: &str,
    effort: ReasoningEffort,
) -> Result<(), Failure> {
    let lower_model = model.to_ascii_lowercase();
    // Claude 4.5 models only take a fixed thinking budget ("adaptive" is a
    // 400 there); Claude 4.6 takes adaptive thinking with an effort level.
    let budget_only = ["claude-sonnet-4-5", "claude-opus-4-5", "claude-haiku-4-5"]
        .iter()
        .any(|prefix| lower_model.starts_with(prefix));
    let adaptive = ["claude-sonnet-4-6", "claude-opus-4-6"]
        .iter()
        .any(|prefix| lower_model.starts_with(prefix));
    if effort != ReasoningEffort::Auto && !budget_only && !adaptive {
        return Err(Failure::Fatal(format!(
            "reasoning effort controls are not configured for Anthropic model {model}"
        )));
    }
    let budget = match effort {
        ReasoningEffort::Auto => return Ok(()),
        ReasoningEffort::Off => {
            body["thinking"] = json!({"type": "disabled"});
            return Ok(());
        }
        // Each budget stays below the 8,192-token chat output cap.
        ReasoningEffort::Low => 1024,
        ReasoningEffort::Medium => 2048,
        ReasoningEffort::High => 4096,
    };
    // Thinking is incompatible with a custom temperature.
    body.as_object_mut().expect("request body is an object").remove("temperature");
    if budget_only {
        body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
    } else {
        body["thinking"] = json!({"type": "adaptive"});
        body["output_config"] = json!({"effort": effort.as_str()});
    }
    Ok(())
}

/// The reasoning blocks stored with `tc` by the stream parser, if any.
fn replayed_thinking(tc: &ToolCall) -> Vec<Value> {
    tc.signature
        .as_deref()
        .and_then(|signature| serde_json::from_str::<Vec<Value>>(signature).ok())
        .unwrap_or_default()
}

struct AnthropicToolBuilder {
    id: String,
    name: String,
    input_json: String,
    fallback_input: Option<String>,
    /// Reasoning blocks streamed right before this call.
    thinking: Vec<Value>,
}

impl AnthropicToolBuilder {
    fn build(self) -> ToolCall {
        let args = if self.input_json.is_empty() {
            self.fallback_input.unwrap_or_else(|| "{}".into())
        } else {
            self.input_json
        };
        let call = ToolCall::new(self.id, self.name, args);
        if self.thinking.is_empty() {
            call
        } else {
            call.with_signature(Value::Array(self.thinking).to_string())
        }
    }
}

impl ChatBackend for AnthropicBackend {
    fn list_models(&self) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + '_>> {
        Box::pin(self.list_models_inner())
    }

    fn stream_completion(
        &self,
        request: &CompletionRequest,
        tx: Sender<StreamEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Failure>> + Send + '_>> {
        Box::pin(self.stream_inner(request.clone(), tx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::ReasoningEffort;

    #[test]
    fn context_usage_includes_cached_input_and_merges_cumulative_output() {
        let start = json!({"type":"message_start","message":{"usage":{
            "input_tokens":20,"cache_read_input_tokens":1000,"cache_creation_input_tokens":200,"output_tokens":0}}});
        let first = parse_usage(&start, None).unwrap();
        assert_eq!(first.prompt_tokens, 1220);
        let end = json!({"type":"message_delta","usage":{"output_tokens":50}});
        let usage = parse_usage(&end, Some(first)).unwrap();
        assert_eq!(
            usage,
            TokenUsage {
                prompt_tokens: 1220,
                completion_tokens: 50
            }
        );
        assert_eq!(parse_usage(&end, Some(usage)), Some(usage));
        assert!(parse_usage(&json!({}), None).is_none());
    }

    #[test]
    fn context_payload_keeps_system_reference_and_tool_result_ids() {
        use crate::api::types::Message;
        let request = CompletionRequest::new(
            vec![
                Message::new(Role::System, "active policy"),
                Message::new(Role::User, "fallible reference notes"),
                Message::new(Role::Assistant, "reference acknowledged"),
                Message::new(Role::User, "current task"),
                Message::new(Role::Assistant, "").with_tool_calls(vec![ToolCall::new(
                    "c1",
                    "read_file",
                    "{}",
                )]),
                Message::tool_result("c1", "output"),
            ],
            "claude-sonnet-4-5".into(),
            None,
        );
        let body = request_body(&request).unwrap();
        assert_eq!(body["system"], "active policy");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][3]["content"][0]["id"], "c1");
        assert_eq!(body["messages"][4]["content"][0]["tool_use_id"], "c1");
        assert_eq!(body["max_tokens"], 8192);
    }

    #[test]
    fn reasoning_effort_maps_to_anthropic_thinking_controls() {
        let mut automatic = json!({});
        add_reasoning_effort(&mut automatic, "claude-sonnet-4-5", ReasoningEffort::Auto)
            .unwrap();
        assert!(automatic.get("thinking").is_none());
        assert!(automatic.get("output_config").is_none());

        let mut disabled = json!({});
        add_reasoning_effort(&mut disabled, "claude-sonnet-4-5", ReasoningEffort::Off)
            .unwrap();
        assert_eq!(disabled["thinking"]["type"], json!("disabled"));
        assert!(disabled.get("output_config").is_none());

        // Claude 4.5 rejects adaptive thinking: it gets a fixed budget.
        for (effort, budget) in [
            (ReasoningEffort::Low, 1024),
            (ReasoningEffort::Medium, 2048),
            (ReasoningEffort::High, 4096),
        ] {
            let mut body = json!({"temperature": 0.5});
            add_reasoning_effort(&mut body, "claude-sonnet-4-5", effort).unwrap();
            assert_eq!(body["thinking"], json!({"type": "enabled", "budget_tokens": budget}));
            assert!(body.get("output_config").is_none());
            assert!(body.get("temperature").is_none());
        }

        // Claude 4.6 uses adaptive thinking with an effort level.
        for (effort, expected) in [
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
        ] {
            let mut body = json!({});
            add_reasoning_effort(&mut body, "claude-sonnet-4-6", effort).unwrap();
            assert_eq!(body["thinking"]["type"], json!("adaptive"));
            assert_eq!(body["output_config"]["effort"], json!(expected));
        }

        let mut unknown_model = json!({});
        assert!(matches!(
            add_reasoning_effort(&mut unknown_model, "claude-3-7-sonnet", ReasoningEffort::High),
            Err(Failure::Fatal(message)) if message.contains("not configured")
        ));
    }

    #[test]
    fn reasoning_blocks_are_replayed_unmodified_before_their_tool_call() {
        use crate::api::types::Message;
        let thinking = json!([
            {"type": "thinking", "thinking": "plan", "signature": "sig-1"},
            {"type": "redacted_thinking", "data": "opaque"}
        ]);
        let request = CompletionRequest::new(
            vec![
                Message::new(Role::User, "task"),
                Message::new(Role::Assistant, "Let me look.").with_tool_calls(vec![
                    ToolCall::new("c1", "read_file", "{}").with_signature(thinking.to_string()),
                    ToolCall::new("c2", "list_files", "{}"),
                ]),
                Message::tool_result("c1", "a"),
                Message::tool_result("c2", "b"),
            ],
            "claude-sonnet-4-5".into(),
            None,
        );
        let body = request_body(&request).unwrap();
        let content = &body["messages"][1]["content"];
        assert_eq!(content[0], thinking[0]);
        assert_eq!(content[1], thinking[1]);
        assert_eq!(content[2], json!({"type": "text", "text": "Let me look."}));
        assert_eq!(content[3]["id"], "c1");
        assert_eq!(content[4]["id"], "c2");
    }

    /// Serve one canned SSE response on a local port. Each event is sent
    /// after its own pause.
    async fn serve_sse(events: Vec<(String, Duration)>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 64 * 1024];
            let _ = socket.read(&mut request).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
            for (event, pause) in events {
                tokio::time::sleep(pause).await;
                socket.write_all(format!("data: {event}\n\n").as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn long_thinking_counts_as_progress_and_is_kept_for_the_tool_call() {
        let now = Duration::ZERO;
        let mut events = vec![
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}}).to_string(),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "thinking", "thinking": "", "signature": ""}}).to_string(),
        ]
        .into_iter()
        .map(|event| (event, now))
        .collect::<Vec<_>>();
        // Five thinking pieces 300 ms apart: longer than the 1 s idle limit
        // in total, but never quiet for that long.
        for piece in ["a", "b", "c", "d", "e"] {
            events.push((
                json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "thinking_delta", "thinking": piece}}).to_string(),
                Duration::from_millis(300),
            ));
        }
        // The rest of the message follows at once, as it does in practice.
        events.extend([
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "signature_delta", "signature": "sig"}}).to_string(),
            json!({"type": "content_block_stop", "index": 0}).to_string(),
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "tool_use", "id": "c1", "name": "list_files", "input": {}}}).to_string(),
            json!({"type": "content_block_stop", "index": 1}).to_string(),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}).to_string(),
            json!({"type": "message_stop"}).to_string(),
        ].map(|event| (event, now)));
        let base_url = serve_sse(events).await;
        let backend = AnthropicBackend::new(
            "test-key".into(),
            base_url,
            HttpTimeouts { connect: Duration::from_secs(5), idle: Duration::from_secs(1) },
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let request = CompletionRequest::new(vec![], "claude-sonnet-4-5".into(), None);
        backend.stream_inner(request, tx).await.unwrap();

        let mut text = String::new();
        let mut reasoning = String::new();
        let mut calls = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                StreamEvent::Delta(delta) => text.push_str(&delta),
                StreamEvent::Reasoning(piece) => reasoning.push_str(&piece),
                StreamEvent::ToolCall(call) => calls.push(call),
                _ => {}
            }
        }
        assert_eq!(reasoning, "abcde");
        assert!(text.is_empty(), "reasoning must not reach the answer text: {text}");
        assert_eq!(calls.len(), 1);
        assert_eq!(
            replayed_thinking(&calls[0]),
            vec![json!({"type": "thinking", "thinking": "abcde", "signature": "sig"})]
        );
    }

    #[tokio::test]
    async fn junk_lines_in_the_stream_are_skipped_not_fatal() {
        let now = Duration::ZERO;
        let mut events: Vec<(String, Duration)> = (0..8).map(|_| ("not json".to_string(), now)).collect();
        events.extend([
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "ok"}}).to_string(),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}).to_string(),
            json!({"type": "message_stop"}).to_string(),
        ].map(|event| (event, now)));
        let backend = AnthropicBackend::new(
            "test-key".into(),
            serve_sse(events).await,
            HttpTimeouts { connect: Duration::from_secs(5), idle: Duration::from_secs(5) },
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let request = CompletionRequest::new(vec![], "claude-sonnet-4-5".into(), None);
        backend.stream_inner(request, tx).await.unwrap();
        assert!(matches!(rx.try_recv(), Ok(StreamEvent::Delta(text)) if text == "ok"));
    }
}
