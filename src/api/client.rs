//! Protocol-agnostic chat orchestration, layered on top of [`ChatBackend`].
//!
//! This module owns everything that does not depend on a vendor's wire
//! format: same-model retries and the stream events a chat request
//! produces. Each [`ChatBackend`] only translates requests into its protocol
//! and parses deltas back out. It never switches to another model.

use crate::api::providers::ChatBackend;
use crate::api::types::{
    tool_arguments_fit, CompletedTurn, CompletionRequest, Failure, Message, StreamEvent,
    MAX_REQUEST_BYTES, MAX_RETRIES_PER_MODEL, MAX_TOOL_ARGUMENT_BYTES, MAX_TOOL_CALLS_PER_TURN,
};
use anyhow::{anyhow, Result};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::Sender;

/// A chat request bound to a backend, ready to be streamed.
///
/// `Arc<dyn ChatBackend>` keeps the client cheap to clone and share across
/// spawned tasks (e.g. the model-list fetch and the chat stream).
#[derive(Clone)]
pub struct ApiClient {
    backend: Arc<dyn ChatBackend>,
}

impl ApiClient {
    /// `backend` must be built with [`crate::api::providers::ProviderKind`].
    pub fn new(backend: Box<dyn ChatBackend>) -> Self {
        Self {
            backend: Arc::from(backend),
        }
    }

    /// The model ids the endpoint currently offers,
    /// sorted case-insensitively.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        self.backend.list_models().await
    }

    pub async fn summarize(
        &self,
        messages: Vec<Message>,
        model: &str,
    ) -> Result<(String, Option<crate::api::types::TokenUsage>, u64)> {
        let mut request = CompletionRequest::new(messages, model.into(), None);
        request.max_output_tokens = crate::context::SUMMARY_OUTPUT as u64;
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let backend = self.backend.clone();
        let run = async move {
            let producer = backend.stream_completion(&request, tx);
            let consumer = async move {
                let mut text = String::new();

                while let Some(event) = rx.recv().await {
                    if let StreamEvent::Delta(delta) = event {
                        anyhow::ensure!(
                            text.len().saturating_add(delta.len()) <= 32 * 1024,
                            "summary exceeded its output limit"
                        );
                        text.push_str(&delta);
                    }
                }
                Ok::<_, anyhow::Error>(text)
            };
            let (result, output) = tokio::join!(producer, consumer);
            let text = output?;
            let turn = result.map_err(|failure| {
                // Never print a provider's error body, which can echo private history.
                let cause = match failure {
                    Failure::ContextLimit(_) => "summary input exceeds the model context limit",
                    Failure::Transient(_) | Failure::RetryAfter(..) => {
                        "temporary provider or connection failure"
                    }
                    Failure::TruncatedTools(_) => "unexpected tool request",
                    Failure::OutputLimit => "summary reached the model's output length limit",
                    Failure::Fatal(_) => {
                        "provider rejected the request or returned an invalid response"
                    }
                };
                anyhow!("summary request failed ({cause}) — existing summary and history retained")
            })?;
            anyhow::ensure!(turn.calls.is_empty(), "summary requested a tool");
            let text = crate::api::types::split_inline_reasoning(&text).1.trim().to_string();
            anyhow::ensure!(
                !text.trim().is_empty(),
                "summary returned no reference notes"
            );
            Ok::<_, anyhow::Error>((text, turn.usage))
        };
        let started = std::time::Instant::now();
        let (text, usage) = tokio::time::timeout(Duration::from_secs(120), run)
            .await
            .map_err(|_| anyhow!("summary exceeded its 120s deadline"))??;
        Ok((text, usage, started.elapsed().as_millis() as u64))
    }

    /// Stream a chat completion on the requested model. Only
    /// [`Failure::Transient`] errors (network, idle timeouts, throttling)
    /// are retried, on the *same* model, up to [`MAX_RETRIES_PER_MODEL`]
    /// attempts with exponential backoff. Each retry is announced as
    /// [`StreamEvent::Retry`] (for the animated status row) plus a permanent
    /// [`StreamEvent::Notice`]. Every other failure ends the request; the
    /// user picks another model with `/model` if they want one.
    pub async fn stream_request(
        &self,
        request: CompletionRequest,
        tx: Sender<StreamEvent>,
    ) -> Result<CompletedTurn> {
        let model = &request.model;
        let mut attempt = 1;
        loop {
            // Only failures before visible output can retry this request.
            let result = tokio::select! {
                biased;
                _ = tx.closed() => return Err(anyhow!("request cancelled")),
                result = self.backend.stream_completion(&request, tx.clone()) => result,
            };
            let delay = match &result {
                Err(Failure::RetryAfter(_, seconds)) => Duration::from_secs((*seconds).min(8)),
                _ => Duration::ZERO,
            };
            match result {
                Ok(turn) => {
                    validate_batch(&request, &turn)?;
                    return Ok(turn);
                }
                Err(Failure::ContextLimit(_)) => {
                    return Err(crate::api::error::ContextLimitError.into())
                }
                Err(Failure::OutputLimit) => {
                    return Err(anyhow!(
                        "incomplete provider response (output token limit reached)"
                    ))
                }
                Err(Failure::TruncatedTools(calls)) => {
                    anyhow::ensure!(
                        calls.iter().all(|(_, name)| request.tools.iter().any(|t| &t.name == name)),
                        "the response requested a tool that was not offered"
                    );
                    return Err(crate::api::error::TruncatedTools(calls).into());
                }
                Err(Failure::Fatal(why)) => return Err(anyhow!(why)),
                Err(Failure::Transient(why) | Failure::RetryAfter(why, _))
                    if attempt == MAX_RETRIES_PER_MODEL =>
                {
                    return Err(anyhow!(
                        "{model} failed {MAX_RETRIES_PER_MODEL} times — last error: {why}"
                    ));
                }
                Err(Failure::Transient(why) | Failure::RetryAfter(why, _)) => {
                    let wait = backoff(attempt).max(delay);
                    let _ = tx
                        .send(StreamEvent::Retry {
                            attempt: attempt as u8,
                            max: MAX_RETRIES_PER_MODEL as u8,
                            wait_ms: wait.as_millis() as u64,
                            reason: why.clone(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Notice(format!(
                            "⚠ attempt {attempt}/{MAX_RETRIES_PER_MODEL} for {model} failed — {why} · retrying in {}s",
                            wait.as_secs()
                        )))
                        .await;
                    tokio::select! {
                        _ = tx.closed() => return Err(anyhow!("request cancelled")),
                        _ = tokio::time::sleep(wait) => {}
                    }
                    attempt += 1;
                }
            }
        }
    }
}

/// Validate the whole batch against the exact tools offered on this attempt.
fn validate_batch(request: &CompletionRequest, turn: &CompletedTurn) -> Result<()> {
    use anyhow::ensure;
    use serde_json::Value;
    ensure!(
        turn.calls.len() <= MAX_TOOL_CALLS_PER_TURN,
        "too many tool calls"
    );
    let mut total = 0;
    for (index, call) in turn.calls.iter().enumerate() {
        let signed = call.signature.as_ref().map_or(0, String::len);
        ensure!(
            !call.id.trim().is_empty()
                && call.id.len() <= 256
                && call.name.len() <= 256
                && tool_arguments_fit(&call.name, call.arguments.len())
                && signed <= MAX_TOOL_ARGUMENT_BYTES
                && !turn.calls[..index].iter().any(|prior| prior.id == call.id),
            "invalid, duplicate or oversized tool call — none were executed"
        );
        total += call.id.len() + call.name.len() + call.arguments.len() + signed;
        ensure!(
            total <= MAX_REQUEST_BYTES,
            "tool batch exceeded the size limit"
        );
        let tool = request
            .tools
            .iter()
            .find(|t| t.name == call.name)
            .ok_or_else(|| anyhow!("the response requested a tool that was not offered"))?;
        let args: serde_json::Map<String, Value> = serde_json::from_str(&call.arguments)
            .map_err(|_| anyhow!("tool arguments must be a complete JSON object"))?;
        if let Some(required) = tool.parameters["required"].as_array() {
            for field in required.iter().filter_map(Value::as_str) {
                ensure!(args.contains_key(field), "missing tool argument '{field}'");
            }
        }
        for (name, value) in &args {
            let valid = match tool.parameters["properties"][name]["type"].as_str() {
                Some("string") => value.is_string(),
                Some("integer") => value.is_u64(),
                Some("boolean") => value.is_boolean(),
                _ => false,
            };
            ensure!(valid, "unknown or invalid argument for tool {}", tool.name);
        }
        crate::tools::Arguments::parse(call)?;
    }
    Ok(())
}

/// Exponential backoff with a pinch of clock-derived jitter: ~1s, ~2s, ~4s,
/// capped at 8s. The jitter keeps several clients from retrying a shared
/// gateway in lockstep without pulling in an RNG crate.
fn backoff(attempt: usize) -> Duration {
    let base_secs = 1u64 << attempt.saturating_sub(1).min(3);
    let jitter_ms = u64::from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_millis())
            .unwrap_or(0)
            % 250,
    );
    Duration::from_millis(base_secs * 1000 + jitter_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::ReasoningEffort;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    #[test]
    fn backoff_grows_exponentially_and_stays_bounded() {
        for attempt in 1..=MAX_RETRIES_PER_MODEL {
            let wait = backoff(attempt);
            let base = 1u64 << (attempt - 1);
            assert!(wait >= Duration::from_secs(base), "attempt {attempt}");
            assert!(
                wait < Duration::from_secs(base) + Duration::from_millis(250),
                "attempt {attempt}"
            );
        }
        // Huge attempt counts must not overflow the cap.
        assert!(backoff(usize::MAX) <= Duration::from_secs(8) + Duration::from_millis(250));
    }

    type Attempts = Arc<Mutex<Vec<(String, ReasoningEffort)>>>;

    /// Replies with a fixed script and records every attempt. Asking it for
    /// the model list is a bug: the client never looks for another model.
    struct ScriptedBackend {
        replies: Mutex<Vec<Result<CompletedTurn, Failure>>>,
        attempts: Attempts,
    }

    impl ScriptedBackend {
        fn client(replies: Vec<Result<CompletedTurn, Failure>>) -> (ApiClient, Attempts) {
            let attempts = Arc::new(Mutex::new(Vec::new()));
            let backend = Self {
                replies: Mutex::new(replies),
                attempts: attempts.clone(),
            };
            (ApiClient::new(Box::new(backend)), attempts)
        }
    }

    impl ChatBackend for ScriptedBackend {
        fn list_models(&self) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + '_>> {
            Box::pin(async { panic!("the client must not look for another model") })
        }

        fn stream_completion(
            &self,
            request: &CompletionRequest,
            _tx: Sender<StreamEvent>,
        ) -> Pin<Box<dyn Future<Output = Result<CompletedTurn, Failure>> + Send + '_>> {
            self.attempts
                .lock()
                .unwrap()
                .push((request.model.clone(), request.reasoning_effort));
            let reply = self.replies.lock().unwrap().remove(0);
            Box::pin(async move { reply })
        }
    }

    #[tokio::test]
    async fn invalid_last_call_rejects_entire_batch_before_delivery() {
        use crate::api::types::{ToolCall, ToolDefinition};
        let request = CompletionRequest::new(vec![], "fixture".into(), None).with_tools(vec![
            ToolDefinition {
                name: "read_file".into(),
                description: String::new(),
                parameters: serde_json::json!({"type":"object", "required":["path"],
                    "properties":{"path":{"type":"string"}}}),
            },
        ]);
        let first = ToolCall::new("1", "read_file", r#"{"path":"ok"}"#);
        for bad in [
            first.clone(),
            ToolCall::new("2", "other", "{}"),
            ToolCall::new("2", "read_file", "[]"),
            ToolCall::new("2", "read_file", "{"),
            ToolCall::new("2", "read_file", r#"{"path":1}"#),
            ToolCall::new("2", "read_file", "{}"),
        ] {
            let (client, attempts) = ScriptedBackend::client(vec![Ok(CompletedTurn {
                calls: vec![first.clone(), bad],
                usage: None,
            })]);
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            assert!(client.stream_request(request.clone(), tx).await.is_err());
            assert!(rx.recv().await.is_none());
            assert_eq!(attempts.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn redesign_bash_accepts_only_explicit_reasoned_network_requests() {
        use crate::api::types::ToolCall;
        let request = CompletionRequest::new(vec![], "fixture".into(), None)
            .with_tools(crate::tools::all_tools());
        let valid = |args: &str| {
            validate_batch(
                &request,
                &CompletedTurn {
                    calls: vec![ToolCall::new("1", "bash", args)],
                    usage: None,
                },
            )
            .is_ok()
        };
        assert!(valid(
            r#"{"command":"true","network":true,"reason":"run local test"}"#
        ));
        assert!(valid(r#"{"command":"true","network":false}"#));
        assert!(valid(r#"{"command":"true"}"#));
        for args in [
            r#"{"command":"true","network":true}"#,
            r#"{"command":"true","network":"true","reason":"test"}"#,
            r#"{"command":"true","network":true,"reason":" "}"#,
            r#"{"command":"true","network":true,"reason":null}"#,
            r#"{"command":"true","network":true,"network":false}"#,
            r#"{"command":"true","elevated":true}"#,
        ] {
            assert!(!valid(args), "{args}");
        }
    }

    #[test]
    fn only_writes_can_use_the_larger_shared_batch_allowance() {
        use crate::api::types::ToolCall;
        let request = CompletionRequest::new(vec![], "fixture".into(), None)
            .with_tools(crate::tools::all_tools());
        let write = |id: &str| {
            let args = serde_json::json!({"path":id, "content":"x".repeat(MAX_REQUEST_BYTES / 2)});
            ToolCall::new(id, "write_file", args.to_string())
        };
        let mut turn = CompletedTurn {
            calls: vec![write("a")],
            usage: None,
        };
        validate_batch(&request, &turn).unwrap();
        turn.calls.push(write("b"));
        assert!(validate_batch(&request, &turn).is_err());
        let read = ToolCall::new("b", "read_file", r#"{"path":"b"}"#);
        turn.calls[1] = read
            .clone()
            .with_signature("s".repeat(MAX_TOOL_ARGUMENT_BYTES + 1));
        assert!(validate_batch(&request, &turn).is_err());
        turn.calls[1] = read;
        turn.calls[1].arguments =
            serde_json::json!({"path":"b".repeat(MAX_TOOL_ARGUMENT_BYTES)}).to_string();
        assert!(validate_batch(&request, &turn).is_err());
    }

    #[tokio::test]
    async fn a_rejected_request_is_reported_and_not_sent_to_another_model() {
        let (client, attempts) = ScriptedBackend::client(vec![Err(Failure::Fatal(
            "the request failed (HTTP 400: model not found)".into(),
        ))]);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = client
            .stream_request(CompletionRequest::new(vec![], "gpt-5".into(), None), tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("HTTP 400"));
        assert_eq!(attempts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_transient_failure_retries_the_same_model_with_the_same_effort() {
        let (client, attempts) = ScriptedBackend::client(vec![
            Err(Failure::Transient("HTTP 503".into())),
            Ok(CompletedTurn::default()),
        ]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        client
            .stream_request(
                CompletionRequest::new(vec![], "gpt-5".into(), None)
                    .with_reasoning_effort(ReasoningEffort::High),
                tx,
            )
            .await
            .unwrap();
        assert_eq!(
            *attempts.lock().unwrap(),
            vec![
                ("gpt-5".into(), ReasoningEffort::High),
                ("gpt-5".into(), ReasoningEffort::High),
            ]
        );
        assert!(matches!(rx.recv().await, Some(StreamEvent::Retry { attempt: 1, .. })));
    }

    #[tokio::test]
    async fn context_limit_errors_stay_typed_for_the_compact_and_retry_path() {
        let (client, attempts) =
            ScriptedBackend::client(vec![Err(Failure::ContextLimit("too long".into()))]);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = client
            .stream_request(CompletionRequest::new(vec![], "gpt-5".into(), None), tx)
            .await
            .unwrap_err();
        assert!(error.is::<crate::api::error::ContextLimitError>());
        assert_eq!(attempts.lock().unwrap().len(), 1);
    }
}
