//! Protocol-agnostic chat orchestration, layered on top of [`ChatBackend`].
//!
//! This module owns everything that does not depend on a vendor's wire
//! format: same-model retries and the stream events a chat request
//! produces. Each [`ChatBackend`] only translates requests into its protocol
//! and parses deltas back out. It never switches to another model.

use crate::api::providers::ChatBackend;
use crate::api::types::{CompletionRequest, Failure, Message, StreamEvent, MAX_RETRIES_PER_MODEL};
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

    /// The model ids the endpoint currently offers (`GET /models`),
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
                let mut usage = None;
                while let Some(event) = rx.recv().await {
                    match event {
                        StreamEvent::Delta(delta) => {
                            anyhow::ensure!(
                                text.len().saturating_add(delta.len()) <= 32 * 1024,
                                "summary exceeded its output limit"
                            );
                            text.push_str(&delta);
                        }
                        StreamEvent::Usage(next) => usage = Some(next),
                        StreamEvent::ToolCall(_) | StreamEvent::Error(_) => {
                            anyhow::bail!("summary did not complete safely")
                        }
                        _ => {}
                    }
                }
                Ok::<_, anyhow::Error>((text, usage))
            };
            let (result, output) = tokio::join!(producer, consumer);
            result.map_err(|_| {
                anyhow!("summary request failed; existing summary and history retained")
            })?;
            let (text, usage) = output?;
            let text = crate::api::types::split_inline_reasoning(&text).1.trim().to_string();
            anyhow::ensure!(
                !text.trim().is_empty(),
                "summary returned no reference notes"
            );
            Ok::<_, anyhow::Error>((text, usage))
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
    ) -> Result<()> {
        let model = &request.model;
        let mut attempt = 1;
        loop {
            // The backend returns Fatal once any text was emitted (see the
            // `ChatBackend` contract), so a retry never splices answers.
            match self.backend.stream_completion(&request, tx.clone()).await {
                Ok(()) => return Ok(()),
                Err(Failure::ContextLimit(_)) => {
                    return Err(crate::api::error::ContextLimitError.into())
                }
                Err(Failure::Fatal(why)) => return Err(anyhow!(why)),
                Err(Failure::Transient(why)) if attempt == MAX_RETRIES_PER_MODEL => {
                    return Err(anyhow!(
                        "{model} failed {MAX_RETRIES_PER_MODEL} times — last error: {why}"
                    ));
                }
                Err(Failure::Transient(why)) => {
                    let wait = backoff(attempt);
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
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
            }
        }
    }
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
        replies: Mutex<Vec<Result<(), Failure>>>,
        attempts: Attempts,
    }

    impl ScriptedBackend {
        fn client(replies: Vec<Result<(), Failure>>) -> (ApiClient, Attempts) {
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
        ) -> Pin<Box<dyn Future<Output = Result<(), Failure>> + Send + '_>> {
            self.attempts
                .lock()
                .unwrap()
                .push((request.model.clone(), request.reasoning_effort));
            let reply = self.replies.lock().unwrap().remove(0);
            Box::pin(async move { reply })
        }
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
            Ok(()),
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
