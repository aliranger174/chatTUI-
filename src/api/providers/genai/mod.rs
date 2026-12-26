//! Chat, tool follow-ups and summaries share one genai client implementation.
mod convert;
#[cfg(test)]
mod tests;

use super::{
    bounded_body, endpoint_url, validate_effort, ChatBackend, HttpTimeouts, ProviderKind,
    MAX_HTTP_BODY_BYTES,
};
use crate::api::error::classify_failure;
use crate::api::types::{
    tool_arguments_fit, CompletedTurn, CompletionRequest, Failure, StreamEvent, TokenUsage,
    MAX_REQUEST_BYTES, MAX_RESPONSE_TEXT_BYTES, MAX_TOOL_ARGUMENT_BYTES, MAX_TOOL_CALLS_PER_TURN,
};
use anyhow::{ensure, Result};
use futures_util::StreamExt;
use genai::adapter::AdapterKind;
use genai::chat::{ChatStreamEvent, StreamEnd};
use genai::resolver::{AuthData, Endpoint};
use genai::{Client, Error, ModelIden, ServiceTarget};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::Sender;
use tokio::time::{timeout, timeout_at, Instant};

pub(super) struct GenaiBackend {
    kind: ProviderKind,
    key: String,
    base: String,
    timeouts: HttpTimeouts,
    http: reqwest::Client,
}

impl GenaiBackend {
    pub(super) fn new(
        kind: ProviderKind,
        key: String,
        base: String,
        timeouts: HttpTimeouts,
    ) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(timeouts.connect)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("HTTP client");
        Self {
            kind,
            key,
            base,
            timeouts,
            http,
        }
    }

    // The SDK list helper loses gateway queries and Ollama authentication.
    // Share one bounded request across all protocols for the model picker.
    async fn models(&self) -> Result<Vec<String>> {
        use ProviderKind::*;
        let path = if self.kind == Ollama {
            "api/tags"
        } else {
            "models"
        };
        let get = self.http.get(endpoint_url(&self.base, path)?);
        let get = match self.kind {
            Anthropic => get
                .header("x-api-key", &self.key)
                .header("anthropic-version", "2023-06-01"),
            Gemini => get.header("x-goog-api-key", &self.key),
            Ollama if self.key.is_empty() => get,
            OpenAICompatible | OpenAIResponses | Ollama => get.bearer_auth(&self.key),
        };
        let response = timeout(self.timeouts.idle, get.send())
            .await
            .map_err(|_| anyhow::anyhow!("model list request timed out"))?
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status().is_success(),
            "model list request failed (HTTP {})",
            response.status()
        );
        let bytes = bounded_body(response, self.timeouts.idle).await?;
        let body: Value = serde_json::from_slice(&bytes)?;
        let (entries, field) = match self.kind {
            OpenAICompatible | OpenAIResponses if body.is_array() => (&body, "id"),
            OpenAICompatible | OpenAIResponses | Anthropic => (&body["data"], "id"),
            Gemini | Ollama => (&body["models"], "name"),
        };
        let mut names: Vec<_> = entries
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| match (self.kind, entry[field].as_str()) {
                (Gemini, None) => entry["displayName"].as_str(),
                (_, name) => name,
            })
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        ensure!(!names.is_empty(), "the endpoint returned no models");
        names.sort_by_key(|name| name.to_ascii_lowercase());
        Ok(names)
    }

    fn target(&self, model: &str) -> Result<ServiceTarget> {
        let kind = match self.kind {
            ProviderKind::OpenAICompatible => AdapterKind::OpenAI,
            ProviderKind::OpenAIResponses => AdapterKind::OpenAIResp,
            ProviderKind::Anthropic => AdapterKind::Anthropic,
            ProviderKind::Gemini => AdapterKind::Gemini,
            ProviderKind::Ollama => AdapterKind::Ollama,
        };
        let model = if kind == AdapterKind::Gemini {
            super::gemini_model_id(model)
        } else {
            model
        };
        ensure!(
            kind == AdapterKind::Ollama || !self.key.trim().is_empty(),
            "an API key is required"
        );
        let base = endpoint_url(&self.base, "")?;
        let openai_path = match kind {
            AdapterKind::OpenAI => "chat/completions",
            AdapterKind::OpenAIResp => "responses",
            _ => "",
        };
        // Relative URL joining in this SDK drops a gateway query string.
        let auth = if base.query().is_some() {
            ensure!(
                matches!(kind, AdapterKind::OpenAI | AdapterKind::OpenAIResp),
                "this SDK adapter cannot preserve a base URL query"
            );
            AuthData::RequestOverride {
                url: endpoint_url(&self.base, openai_path)?.into(),
                headers: ("Authorization", format!("Bearer {}", self.key)).into(),
            }
        } else if self.key.is_empty() {
            AuthData::None
        } else {
            AuthData::from_single(&self.key)
        };
        Ok(ServiceTarget {
            endpoint: Endpoint::from_owned(base.as_str()),
            auth,
            model: ModelIden::new(kind, model.to_owned()),
        })
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        tx: Sender<StreamEvent>,
    ) -> Result<CompletedTurn, Failure> {
        super::validate_model_id(self.kind, &req.model, req.reasoning_effort)?;
        validate_effort(self.kind, &req.model, req.reasoning_effort)?;
        let target = self
            .target(&req.model)
            .map_err(|e| Failure::Fatal(e.to_string()))?;
        let kind = target.model.adapter_kind;
        let direct = kind == AdapterKind::OpenAI
            && endpoint_url(&self.base, "chat/completions").is_ok_and(|u| is_direct_openai(&u));
        let (chat, mut options) = convert::request(kind, &req, direct)?;
        if kind == AdapterKind::Ollama && !self.key.is_empty() {
            options = options.with_extra_headers(("Authorization", format!("Bearer {}", self.key)));
        }
        // The SDK exposes the converted request, but not its final wire bytes.
        let size = serde_json::to_vec(&chat)
            .map_err(|_| Failure::Fatal("cannot serialize request".into()))?
            .len();
        if size.saturating_add(req.model.len()) > MAX_REQUEST_BYTES {
            return Err(Failure::ContextLimit("request exceeds 8 MiB".into()));
        }
        let checks = Arc::new(Mutex::new(FrameChecks::default()));
        let frames = checks.clone();
        let frame_limit = if req.offers_write_file() {
            MAX_REQUEST_BYTES
        } else {
            MAX_RESPONSE_TEXT_BYTES
        };
        options = options.with_raw_frame_fn(move |_, frame| {
            let mut checks = frames.lock().expect("provider frame checks");
            if checks.failure.is_none() {
                checks.failure = if frame.data.len() > frame_limit {
                    let mib = frame_limit / (1024 * 1024);
                    Some(Failure::Fatal(format!("provider frame exceeded {mib} MiB")))
                } else {
                    checks.inspect(kind, frame.event, frame.data).err()
                };
            }
        });
        let client = Client::builder()
            .with_reqwest(self.http.clone())
            .build()
            .map_err(|_| Failure::Fatal("cannot initialize provider client".into()))?;
        let mut stream = client
            .exec_chat_stream(target, chat, Some(&options))
            .await
            .map_err(|e| classify(&e))?
            .stream;
        let idle = self.timeouts.idle;
        let mut deadline = Instant::now() + idle;
        let mut visible_bytes = 0usize;
        let mut answered = false;
        let mut tool_sizes = HashMap::<String, usize>::new();
        loop {
            let next = timeout_at(deadline, stream.next()).await;
            let event = {
                let mut checks = checks.lock().expect("provider frame checks");
                if let Some(failure) = checks.failure.take() {
                    return Err(after_output(failure, visible_bytes));
                }
                match next {
                    Err(_) => {
                        return Err(checks.interrupted(after_output(
                            Failure::Transient("response stalled".into()),
                            visible_bytes,
                        )))
                    }
                    Ok(None) => return checks.eof(kind, direct, answered),
                    Ok(Some(Err(Error::StreamParse { .. }))) if checks.keepalive => continue,
                    Ok(Some(Err(error))) => {
                        let failure = after_output(classify(&error), visible_bytes);
                        return Err(match error {
                            Error::WebStream { .. } => checks.interrupted(failure),
                            Error::StreamParse { .. } if kind == AdapterKind::OpenAIResp => {
                                checks.interrupted(failure)
                            }
                            Error::StreamParse { serde_error, .. } if serde_error.is_eof() => {
                                checks.interrupted(failure)
                            }
                            _ => failure,
                        });
                    }
                    Ok(Some(Ok(event))) => event,
                }
            };
            use ChatStreamEvent::*;
            let (text, reasoning) = match event {
                Start | Heartbeat | ThoughtSignatureChunk(_) => continue,
                End(end) => {
                    if matches!(kind, AdapterKind::OpenAI | AdapterKind::OpenAIResp) {
                        let checks = checks.lock().expect("provider frame checks");
                        let has_calls = match kind {
                            AdapterKind::OpenAI => !tool_sizes.is_empty(),
                            AdapterKind::OpenAIResp => !checks.openai_calls.is_empty(),
                            _ => false,
                        };
                        // genai leaves unparseable OpenAI arguments as a string.
                        if has_calls
                            && (matches!(
                                checks.finish_reason.as_deref(),
                                Some("length" | "max_output_tokens")
                            ) || end.captured_tool_calls().is_some_and(|calls| {
                                calls.iter().any(|call| call.fn_arguments.is_string())
                            }))
                        {
                            return Err(checks
                                .interrupted(Failure::Fatal("incomplete tool response".into())));
                        }
                    }
                    return finish(kind, end, answered);
                }
                ToolCallChunk(chunk) => {
                    // Tool deltas in this SDK carry accumulated arguments.
                    let call = chunk.tool_call;
                    // At End the SDK may copy a later signature onto an unsigned first call.
                    if kind == AdapterKind::Gemini && tool_sizes.is_empty() {
                        let signature = call.thought_signatures.as_ref().and_then(|v| v.first());
                        check_first_signature(&req.model, signature.map(String::as_str))?;
                    }
                    let size = call
                        .fn_arguments
                        .as_str()
                        .map_or_else(|| call.fn_arguments.to_string().len(), str::len);
                    if !tool_arguments_fit(&call.fn_name, size)
                        || call.call_id.len() > 256
                        || call.fn_name.len() > 256
                    {
                        return Err(Failure::Fatal("oversized tool call".into()));
                    }
                    if tool_sizes
                        .get(&call.call_id)
                        .is_none_or(|&previous| size > previous)
                    {
                        tool_sizes.insert(call.call_id, size);
                        deadline = Instant::now() + idle;
                    }
                    if tool_sizes.len() > MAX_TOOL_CALLS_PER_TURN {
                        return Err(Failure::Fatal("too many tool calls".into()));
                    }
                    if tool_sizes.values().sum::<usize>() > MAX_REQUEST_BYTES {
                        return Err(Failure::Fatal("tool batch exceeded 8 MiB".into()));
                    }
                    continue;
                }
                ReasoningChunk(chunk) => (chunk.content, true),
                Chunk(chunk) => (chunk.content, false),
            };
            if text.is_empty() {
                continue;
            }
            visible_bytes = visible_bytes.saturating_add(text.len());
            if visible_bytes > MAX_RESPONSE_TEXT_BYTES {
                return Err(Failure::Fatal("response exceeded 2 MiB".into()));
            }
            answered |= !reasoning && !text.trim().is_empty();
            let event = if reasoning {
                StreamEvent::Reasoning(text)
            } else {
                StreamEvent::Delta(text)
            };
            tx.send(event)
                .await
                .map_err(|_| Failure::Fatal("request cancelled".into()))?;
            deadline = Instant::now() + idle;
        }
    }
}

fn is_direct_openai(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("api.openai.com")
        && url.port().is_none()
        && url.path() == "/v1/chat/completions"
}

/// Gemini 3+ signs the first function call of a parallel batch. The SDK
/// would otherwise fill the missing signature with a placeholder on replay.
fn check_first_signature(model: &str, signature: Option<&str>) -> Result<(), Failure> {
    let Some((_, version)) = model.split_once("gemini-") else {
        return Ok(());
    };
    let digits = version
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap_or_default();
    if digits
        .parse::<u32>()
        .is_ok_and(|generation| generation >= 3)
        && signature.is_none_or(|s| s.trim().is_empty() || s.trim_start().starts_with('['))
    {
        return Err(Failure::Fatal(
            "missing Gemini tool signature — start a new exchange".into(),
        ));
    }
    Ok(())
}

fn finish(kind: AdapterKind, end: StreamEnd, answered: bool) -> Result<CompletedTurn, Failure> {
    let reason = end
        .captured_stop_reason
        .as_ref()
        .map(|r| r.raw())
        .unwrap_or("missing finish reason");
    if matches!(
        reason,
        "length" | "max_tokens" | "MAX_TOKENS" | "max_output_tokens"
    ) {
        return Err(Failure::OutputLimit);
    }
    let calls = convert::calls(kind, &end)?;
    let complete = match (kind, calls.is_empty()) {
        (AdapterKind::OpenAI, true) | (AdapterKind::Ollama, _) => reason == "stop",
        (AdapterKind::OpenAI, false) => reason == "tool_calls",
        (AdapterKind::OpenAIResp, _) => reason == "completed",
        (AdapterKind::Anthropic, true) => matches!(reason, "end_turn" | "stop_sequence"),
        (AdapterKind::Anthropic, false) => reason == "tool_use",
        (AdapterKind::Gemini, _) => reason == "STOP",
        _ => false,
    };
    if !complete || (!answered && calls.is_empty()) {
        return Err(Failure::Fatal(format!(
            "incomplete provider response ({})",
            reason.chars().take(80).collect::<String>()
        )));
    }
    let usage = end.captured_usage.and_then(|u| {
        Some(TokenUsage {
            prompt_tokens: u.prompt_tokens?.try_into().ok()?,
            completion_tokens: u.completion_tokens.unwrap_or_default().try_into().ok()?,
        })
    });
    Ok(CompletedTurn { calls, usage })
}

#[derive(Clone, Copy)]
enum AnthropicBlock {
    Text,
    Thinking,
    Redacted,
    Tool,
}

// Reject wire shapes that the SDK silently drops or rewrites. The SDK owns
// framing and assembly. Never keep a second copy of the stream or arguments.
#[derive(Default)]
struct FrameChecks {
    failure: Option<Failure>,
    finish_reason: Option<String>,
    keepalive: bool,
    usage: Option<TokenUsage>,
    openai_calls: BTreeMap<u32, (String, String)>,
    ollama_identified: Option<bool>,
    anthropic_next: Option<u64>,
    anthropic_block: Option<AnthropicBlock>,
    signature_bytes: usize,
}

impl FrameChecks {
    fn eof(
        &self,
        kind: AdapterKind,
        direct: bool,
        answered: bool,
    ) -> Result<CompletedTurn, Failure> {
        // The SDK only emits End on [DONE]. Some gateways close cleanly after stop.
        if kind == AdapterKind::OpenAI
            && !direct
            && answered
            && self.openai_calls.is_empty()
            && self.finish_reason.as_deref() == Some("stop")
        {
            return Ok(CompletedTurn {
                calls: Vec::new(),
                usage: self.usage,
            });
        }
        let reason = self
            .finish_reason
            .as_deref()
            .unwrap_or("missing finish reason");
        Err(self.interrupted(Failure::Fatal(format!(
            "stream closed before completion ({reason})"
        ))))
    }

    fn interrupted(&self, failure: Failure) -> Failure {
        if !self.openai_calls.is_empty()
            && matches!(
                self.finish_reason.as_deref(),
                None | Some("tool_calls" | "length" | "stop" | "max_output_tokens")
            )
        {
            return Failure::TruncatedTools(self.openai_calls.values().cloned().collect());
        }
        failure
    }

    fn inspect(
        &mut self,
        kind: AdapterKind,
        event: Option<&str>,
        data: &str,
    ) -> Result<(), Failure> {
        let error = event == Some("error");
        self.keepalive = false;
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            self.keepalive = kind == AdapterKind::OpenAI
                && matches!(data.trim(), "ping" | "pong" | "keep-alive" | "keepalive");
            return if error {
                Err(classify_failure(0, data))
            } else if kind == AdapterKind::Anthropic {
                // The SDK doesn't parse control events such as message_stop.
                Err(Failure::Fatal("invalid JSON in Anthropic stream".into()))
            } else {
                Ok(())
            };
        };
        if error || !value["error"].is_null() {
            return Err(classify_failure(0, data));
        }
        if !value.is_object() {
            return Err(Failure::Fatal("invalid provider stream frame".into()));
        }
        match kind {
            AdapterKind::OpenAI => self.inspect_openai(&value)?,
            AdapterKind::OpenAIResp => self.inspect_openai_responses(&value)?,
            AdapterKind::Anthropic => self.inspect_anthropic(event, &value)?,
            AdapterKind::Gemini => self.inspect_gemini(&value)?,
            AdapterKind::Ollama => self.inspect_ollama(&value)?,
            _ => {}
        }
        // The SDK retains only the last finish reason, even after truncation.
        let reason = match kind {
            AdapterKind::OpenAI => value["choices"][0]["finish_reason"]
                .as_str()
                .filter(|s| !s.is_empty()),
            AdapterKind::OpenAIResp => match value["type"].as_str() {
                Some("response.completed") => Some("completed"),
                Some("response.incomplete") => value["response"]["incomplete_details"]["reason"]
                    .as_str()
                    .or(Some("incomplete")),
                _ => None,
            },
            AdapterKind::Anthropic => value["delta"]["stop_reason"].as_str(),
            _ => None,
        };
        if let Some(reason) = reason {
            if reason.len() > 80
                || self
                    .finish_reason
                    .as_deref()
                    .is_some_and(|prev| prev != reason)
            {
                return Err(Failure::Fatal(
                    "invalid or conflicting finish reasons".into(),
                ));
            }
            self.finish_reason.get_or_insert_with(|| reason.to_owned());
        }
        Ok(())
    }

    // Anthropic groups its thinking blocks into a single replay signature.
    // Gemini can return a separate signature per call in the same batch.
    fn record_signature(&mut self, signature: &str, total_limit: usize) -> Result<(), Failure> {
        self.signature_bytes = self.signature_bytes.saturating_add(signature.len());
        if signature.len() > MAX_TOOL_ARGUMENT_BYTES || self.signature_bytes > total_limit {
            return Err(Failure::Fatal("oversized provider signature".into()));
        }
        Ok(())
    }

    fn inspect_anthropic(&mut self, event: Option<&str>, value: &Value) -> Result<(), Failure> {
        use AnthropicBlock::*;
        let invalid = || Failure::Fatal("invalid or out-of-order Anthropic stream event".into());
        let event = event
            .filter(|&name| value["type"] == name)
            .ok_or_else(invalid)?;
        match event {
            "ping" => return Ok(()),
            "message_start" if self.anthropic_next.is_none() && value["message"].is_object() => {
                // The SDK takes only usage from this header.
                let message = &value["message"];
                if !message["stop_reason"].is_null()
                    || message
                        .get("content")
                        .is_some_and(|c| !c.as_array().is_some_and(Vec::is_empty))
                {
                    return Err(invalid());
                }
                self.anthropic_next = Some(0);
                return Ok(());
            }
            _ => {}
        }
        let next = self.anthropic_next.ok_or_else(invalid)?;
        let block = self.anthropic_block;
        match event {
            "message_delta" if block.is_none() && value["delta"].is_object() => {
                let reason = &value["delta"]["stop_reason"];
                if !reason.is_null() && !reason.is_string() {
                    return Err(invalid());
                }
            }
            "message_stop" if block.is_none() && self.finish_reason.is_some() => {}
            _ if self.finish_reason.is_some() || value["index"].as_u64() != Some(next) => {
                return Err(invalid());
            }
            "content_block_start" if block.is_none() => {
                let content = &value["content_block"];
                self.anthropic_block =
                    Some(match content["type"].as_str().ok_or_else(invalid)? {
                        "tool_use"
                            if content["input"].as_object().is_some_and(|v| v.is_empty()) =>
                        {
                            Tool
                        }
                        "text" if content.get("text").is_none_or(|v| v == "") => Text,
                        "thinking" if content.get("thinking").is_none_or(Value::is_string) => {
                            if let Some(signature) = content.get("signature") {
                                self.record_signature(
                                    signature.as_str().ok_or_else(invalid)?,
                                    MAX_TOOL_ARGUMENT_BYTES,
                                )?;
                            }
                            Thinking
                        }
                        "redacted_thinking" => {
                            let data = content["data"].as_str().ok_or_else(invalid)?;
                            self.record_signature(data, MAX_TOOL_ARGUMENT_BYTES)?;
                            Redacted
                        }
                        _ => return Err(invalid()),
                    });
            }
            "content_block_delta" => {
                let delta = &value["delta"];
                match (block, delta["type"].as_str()) {
                    (Some(Tool), Some("input_json_delta")) if delta["partial_json"].is_string() => {
                    }
                    (Some(Text), Some("text_delta")) if delta["text"].is_string() => {}
                    (Some(Text), Some("citations_delta")) => {}
                    (Some(Thinking), Some("thinking_delta")) if delta["thinking"].is_string() => {}
                    (Some(Thinking), Some("signature_delta")) => {
                        let signature = delta["signature"].as_str().ok_or_else(invalid)?;
                        self.record_signature(signature, MAX_TOOL_ARGUMENT_BYTES)?;
                    }
                    _ => return Err(invalid()),
                }
            }
            "content_block_stop" if block.is_some() => {
                self.anthropic_block = None;
                self.anthropic_next = Some(next + 1);
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }

    fn inspect_gemini(&mut self, value: &Value) -> Result<(), Failure> {
        let invalid = || Failure::Fatal("invalid or incomplete Gemini candidate".into());
        let candidates = value["candidates"].as_array().ok_or_else(invalid)?;
        let Some(candidate) = candidates.first() else {
            return Ok(());
        };
        if candidates.len() != 1
            || !candidate.is_object()
            || candidate.get("index").is_some_and(|index| index != 0)
            || candidate
                .get("finishReason")
                .is_some_and(|r| !r.is_string())
        {
            return Err(invalid());
        }
        // Usage and finish-only frames may omit content entirely.
        let Some(content) = candidate.get("content") else {
            return Ok(());
        };
        if candidate.get("finishReason").is_some()
            && content
                .as_object()
                .is_some_and(|v| v.keys().all(|k| k == "role"))
        {
            return Ok(());
        }
        let parts = content["parts"].as_array().ok_or_else(invalid)?;
        for part in parts {
            // genai prioritizes hosted tools over functionCall in a mixed
            // part. This client requests only text and local functions.
            if part.get("thought").is_some_and(|v| !v.is_boolean())
                || part.get("text").is_some_and(|v| !v.is_string())
                || [
                    "toolCall",
                    "toolResponse",
                    "executableCode",
                    "codeExecutionResult",
                    "inlineData",
                ]
                .iter()
                .any(|key| part.get(key).is_some())
            {
                return Err(invalid());
            }
            if let Some(signature) = part.get("thoughtSignature") {
                self.record_signature(signature.as_str().ok_or_else(invalid)?, MAX_REQUEST_BYTES)?;
            }
            if let Some(call) = part.get("functionCall") {
                // The SDK consumes whole calls. It cannot assemble partialArgs.
                if !call["args"].is_object()
                    || !call["name"].is_string()
                    || call.get("id").is_some_and(|id| !id.is_string())
                    || call.get("willContinue").is_some_and(|v| v != false)
                    || call.get("partialArgs").is_some()
                    || part.get("text").is_some()
                {
                    return Err(invalid());
                }
            } else if part.get("text").is_none() && part.get("thoughtSignature").is_none() {
                return Err(invalid());
            }
        }
        Ok(())
    }

    fn inspect_ollama(&mut self, value: &Value) -> Result<(), Failure> {
        if value.get("done").is_some_and(|done| !done.is_boolean())
            || (!value["done_reason"].is_null()
                && value["done_reason"] != ""
                && value["done"] != true)
        {
            return Err(Failure::Fatal("invalid Ollama completion marker".into()));
        }
        let invalid = || Failure::Fatal("invalid or ambiguous Ollama tool calls".into());
        if value.get("message").is_some_and(|m| !m.is_object()) {
            return Err(invalid());
        }
        let calls = &value["message"]["tool_calls"];
        if calls.is_null() {
            return Ok(());
        }
        let calls = calls.as_array().ok_or_else(invalid)?;
        if calls.is_empty() {
            return Ok(());
        }
        // Without IDs a later snapshot cannot be distinguished from new calls.
        // Whole-turn validation checks uniqueness across all frames.
        let mut identified = true;
        for call in calls {
            match call.get("id") {
                Some(Value::String(id)) if !id.trim().is_empty() => {}
                None => identified = false,
                _ => return Err(invalid()),
            }
        }
        if self
            .ollama_identified
            .is_some_and(|prior| !prior || !identified)
        {
            return Err(invalid());
        }
        self.ollama_identified = Some(identified);
        Ok(())
    }

    fn inspect_openai(&mut self, value: &Value) -> Result<(), Failure> {
        if let Some(prompt_tokens) = value["usage"]["prompt_tokens"].as_u64() {
            self.usage = Some(TokenUsage {
                prompt_tokens,
                completion_tokens: value["usage"]["completion_tokens"]
                    .as_u64()
                    .unwrap_or_default(),
            });
        }
        let Some(choices) = value.get("choices") else {
            return Ok(());
        };
        let choices = choices
            .as_array()
            .ok_or_else(|| Failure::Fatal("invalid stream choices".into()))?;
        let Some(choice) = choices.first() else {
            return Ok(());
        };
        if choices.len() != 1
            || !choice.is_object()
            || (!choice["index"].is_null() && choice["index"] != 0)
            || (!choice["delta"].is_null() && !choice["delta"].is_object())
            || (!choice["finish_reason"].is_null() && !choice["finish_reason"].is_string())
        {
            return Err(Failure::Fatal("expected a single stream choice".into()));
        }
        let delta = &choice["delta"];
        if self.finish_reason.is_some()
            && delta.as_object().is_some_and(|d| {
                d.values()
                    .any(|v| !v.is_null() && v != "" && !v.as_array().is_some_and(Vec::is_empty))
            })
        {
            return Err(Failure::Fatal(
                "received output after the finish reason".into(),
            ));
        }
        if !choice["message"]["tool_calls"].is_null()
            || !choice["message"]["function_call"].is_null()
            || !delta["function_call"].is_null()
        {
            return Err(Failure::Fatal("expected streamed delta.tool_calls".into()));
        }
        let calls = &delta["tool_calls"];
        if !calls.is_null()
            && !calls
                .as_array()
                .is_some_and(|calls| calls.iter().all(|call| self.valid_delta(call)))
        {
            return Err(Failure::Fatal(
                "invalid or ambiguous tool call delta".into(),
            ));
        }
        Ok(())
    }

    fn inspect_openai_responses(&mut self, value: &Value) -> Result<(), Failure> {
        let invalid = || Failure::Fatal("invalid OpenAI Responses stream frame".into());
        if self.finish_reason.is_some() {
            return Err(Failure::Fatal(
                "received output after the finish reason".into(),
            ));
        }
        let event = value["type"].as_str().ok_or_else(invalid)?;
        match event {
            "response.output_text.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta" => {
                if !value["delta"].is_string() {
                    return Err(invalid());
                }
            }
            "response.function_call_arguments.delta" => {
                let index = value["output_index"]
                    .as_u64()
                    .and_then(|index| u32::try_from(index).ok())
                    .ok_or_else(invalid)?;
                if !value["delta"].is_string() || !self.openai_calls.contains_key(&index) {
                    return Err(invalid());
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                let index = value["output_index"]
                    .as_u64()
                    .and_then(|index| u32::try_from(index).ok())
                    .ok_or_else(invalid)?;
                let item = value
                    .get("item")
                    .filter(|item| item.is_object())
                    .ok_or_else(invalid)?;
                self.record_response_tool_call(index, item)?;
            }
            "response.completed" | "response.incomplete" => {
                let response = value
                    .get("response")
                    .filter(|response| response.is_object())
                    .ok_or_else(invalid)?;
                let expected_status = if event == "response.completed" {
                    "completed"
                } else {
                    "incomplete"
                };
                if response["status"] != expected_status {
                    return Err(invalid());
                }
                if let Some(output) = response.get("output") {
                    let output = output.as_array().ok_or_else(invalid)?;
                    for (index, item) in output.iter().enumerate() {
                        let index = u32::try_from(index).map_err(|_| invalid())?;
                        self.record_response_tool_call(index, item)?;
                    }
                }
            }
            "response.failed" => {
                return Err(Failure::Fatal("OpenAI Responses request failed".into()));
            }
            "error" => return Err(classify_failure(0, &value.to_string())),
            "response.created" if !value["response"].is_object() => return Err(invalid()),
            _ => {}
        }
        Ok(())
    }

    fn record_response_tool_call(&mut self, index: u32, item: &Value) -> Result<(), Failure> {
        if !item.is_object() {
            return Err(Failure::Fatal(
                "invalid OpenAI Responses output item".into(),
            ));
        }
        let item_type = item["type"].as_str().unwrap_or_default();
        if item_type == "custom_tool_call" {
            return Err(Failure::Fatal(
                "custom tools are not supported by this client".into(),
            ));
        }
        if item_type != "function_call" {
            return Ok(());
        }
        let id = item["call_id"]
            .as_str()
            .ok_or_else(|| Failure::Fatal("invalid OpenAI Responses function call".into()))?;
        let name = item["name"]
            .as_str()
            .ok_or_else(|| Failure::Fatal("invalid OpenAI Responses function call".into()))?;
        if id.trim().is_empty()
            || name.trim().is_empty()
            || id.len() > 256
            || name.len() > 256
            || item
                .get("arguments")
                .is_some_and(|arguments| !arguments.is_string())
        {
            return Err(Failure::Fatal(
                "invalid OpenAI Responses function call".into(),
            ));
        }
        if let Some((known_id, known_name)) = self.openai_calls.get(&index) {
            if known_id != id || known_name != name {
                return Err(Failure::Fatal(
                    "invalid or ambiguous OpenAI Responses function call".into(),
                ));
            }
            return Ok(());
        }
        if self
            .openai_calls
            .values()
            .any(|(known_id, _)| known_id == id)
            || self.openai_calls.len() >= MAX_TOOL_CALLS_PER_TURN
        {
            return Err(Failure::Fatal(
                "invalid or ambiguous OpenAI Responses function call".into(),
            ));
        }
        self.openai_calls
            .insert(index, (id.to_owned(), name.to_owned()));
        Ok(())
    }

    // The SDK merges arguments by slot and can overwrite the original name and ID.
    // Retain just these identities for validation and failed-round feedback.
    fn valid_delta(&mut self, call: &Value) -> bool {
        let function = &call["function"];
        let name = function["name"].as_str().unwrap_or_default();
        let id = call["id"].as_str().unwrap_or_default();
        if (!call["type"].is_null() && call["type"] != "function")
            || (!call["id"].is_null() && !call["id"].is_string())
            || id.len() > 256
            || (!function["name"].is_null() && !function["name"].is_string())
            || name.len() > 256
            || (!name.is_empty() && id.is_empty())
            || ((name.is_empty() || function.get("arguments").is_some())
                && !function["arguments"].is_string())
        {
            return false;
        }
        let calls = &mut self.openai_calls;
        let prior = calls
            .iter()
            .find_map(|(&slot, (known, _))| (known == id).then_some(slot));
        let slot = if call["index"].is_null() {
            if id.is_empty() {
                // The SDK appends an anonymous continuation to the last slot.
                return calls.len() == 1;
            }
            prior.or_else(|| match calls.last_key_value() {
                Some((&last, _)) => last.checked_add(1),
                None => Some(0),
            })
        } else {
            call["index"].as_u64().and_then(|n| u32::try_from(n).ok())
        };
        let Some(slot) = slot else {
            return false;
        };
        if let Some((known_id, known_name)) = calls.get(&slot) {
            return (id.is_empty() || id == known_id) && (name.is_empty() || name == known_name);
        }
        if prior.is_some()
            || id.trim().is_empty()
            || name.trim().is_empty()
            || calls.len() >= MAX_TOOL_CALLS_PER_TURN
        {
            return false;
        }
        calls.insert(slot, (id.to_owned(), name.to_owned()));
        true
    }
}

fn after_output(failure: Failure, visible_bytes: usize) -> Failure {
    match failure {
        Failure::Transient(reason)
        | Failure::RetryAfter(reason, _)
        | Failure::ContextLimit(reason)
            if visible_bytes > 0 =>
        {
            Failure::Fatal(format!("{reason} — partial output retained"))
        }
        other => other,
    }
}

fn classify(error: &Error) -> Failure {
    match error {
        Error::StreamParse { .. } => {
            return Failure::Fatal("invalid JSON in provider stream".into())
        }
        Error::WebStream { error, .. } => {
            if let Some(inner) = error.downcast_ref::<Error>() {
                return classify(inner);
            }
            if error.is::<reqwest::Error>() || error.is::<genai::webc::StreamTimeout>() {
                return Failure::Transient("provider connection failed".into());
            }
        }
        Error::HttpError {
            status,
            body,
            headers,
            ..
        } => {
            if body.len() > MAX_HTTP_BODY_BYTES {
                return Failure::Fatal("provider error exceeded 1 MiB".into());
            }
            return super::http_failure(status.as_u16(), body, headers);
        }
        Error::ChatResponse { body, .. } => return classify_failure(0, &body.to_string()),
        Error::WebModelCall {
            webc_error: genai::webc::Error::Reqwest(_),
            ..
        } => return Failure::Transient("provider connection failed".into()),
        _ => {}
    }
    // Debug and Display can include the full request, endpoint or credentials.
    Failure::Fatal("invalid provider response or unsupported request".into())
}

impl ChatBackend for GenaiBackend {
    fn list_models(&self) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + '_>> {
        Box::pin(self.models())
    }
    fn stream_completion(
        &self,
        request: &CompletionRequest,
        tx: Sender<StreamEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<CompletedTurn, Failure>> + Send + '_>> {
        Box::pin(self.stream(request.clone(), tx))
    }
}
