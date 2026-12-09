//! Protocol-agnostic chat orchestration, layered on top of [`ChatBackend`].
//!
//! This module owns everything that does not depend on a vendor's wire
//! format: the model-fallback loop, family-first ordering of fallbacks and
//! the stream events a chat request produces. Each [`ChatBackend`] only
//! translates requests into its protocol and parses deltas back out.

use crate::api::providers::ChatBackend;
use crate::api::types::{
    CompletionRequest, Failure, Message, StreamEvent, MAX_MODELS_PER_SEND, MAX_RETRIES_PER_MODEL,
};
use anyhow::{anyhow, Result};
use std::collections::HashSet;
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
        let mut request = CompletionRequest::new(messages, model.into(), 0.0);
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
            let text = crate::ui::thinking::strip(&text);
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

    /// Stream a chat completion with two layers of resilience:
    ///
    /// 1. **Same-model retries** — [`Failure::Transient`] errors (network,
    ///    idle timeouts, throttling) retry the *same* model up to
    ///    [`MAX_RETRIES_PER_MODEL`] times with exponential backoff. Each
    ///    retry is announced as [`StreamEvent::Retry`] (for the animated
    ///    status row) plus a permanent [`StreamEvent::Notice`].
    /// 2. **Model fallback** — [`Failure::Retryable`] errors (and transient
    ///    errors that exhausted their retries) fall back to other models the
    ///    endpoint offers, as before.
    ///
    /// Every fallback switch is announced as a [`StreamEvent::Notice`] so the
    /// transcript can tell the user which model actually answered.
    pub async fn stream_request(
        &self,
        request: CompletionRequest,
        tx: Sender<StreamEvent>,
    ) -> Result<()> {
        let mut tried: Vec<String> = vec![request.model.clone()];
        let mut fallbacks: Option<Vec<String>> = None;
        // Bound retry/fallback setup time, not a healthy stream that keeps
        // generating. Backends enforce their own meaningful-progress gap.
        let retry_deadline = std::time::Instant::now() + Duration::from_secs(300);

        loop {
            let current = tried.last().cloned().unwrap_or_default();

            // -- Layer 1: retry the same model on transient failures. ----
            // The backend already returned Fatal if any text was emitted
            // (see the `ChatBackend` fallback contract), so every failure
            // reaching this loop means no answer was spliced.
            let mut reason = String::new();
            for attempt in 1..=MAX_RETRIES_PER_MODEL {
                if std::time::Instant::now() >= retry_deadline {
                    return Err(anyhow!("retry/fallback time budget exhausted before a model could answer"));
                }
                let mut attempt_request = request.clone();
                attempt_request.model = current.clone();
                if let Some((provider, config, context_window)) = &attempt_request.context {
                    let budget = crate::context::Budget::resolve(
                        provider,
                        &current,
                        config,
                        *context_window,
                    )?;
                    anyhow::ensure!(
                        crate::context::estimate(&attempt_request.messages, &attempt_request.tools)
                            <= budget.input,
                        "fallback context budget exceeded; use /compact or adjust /context <tokens> for the model"
                    );
                }
                tx.send(StreamEvent::RequestModel(current.clone()))
                    .await
                    .map_err(|_| anyhow!("stream receiver closed"))?;
                match self
                    .backend
                    .stream_completion(&attempt_request, tx.clone())
                    .await
                {
                    Err(Failure::ContextLimit(_)) => {
                        return Err(crate::api::error::ContextLimitError.into())
                    }
                    Ok(()) => return Ok(()),
                    Err(Failure::Fatal(fatal)) => return Err(anyhow!(fatal)),
                    Err(Failure::Retryable(why)) => {
                        // This model specifically is the problem: go straight
                        // to the fallback layer.
                        reason = why;
                        break;
                    }
                    Err(Failure::Transient(why)) => {
                        if attempt == MAX_RETRIES_PER_MODEL {
                            // Retries exhausted: give another model a chance.
                            reason = why;
                            break;
                        }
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
                                "⚠ attempt {attempt}/{MAX_RETRIES_PER_MODEL} for {current} failed — {why} · retrying in {}s",
                                wait.as_secs()
                            )))
                            .await;
                        // `why` stays owned until both events have used it.
                        reason = why;
                        if std::time::Instant::now() + wait >= retry_deadline {
                            return Err(anyhow!("retry/fallback time budget exhausted: {reason}"));
                        }
                        tokio::time::sleep(wait).await;
                    }
                }
            }

            // -- Layer 2: fall back to another model. ----------------------
            if fallbacks.is_none() {
                let _ = tx
                    .send(StreamEvent::Notice(format!(
                        "{current} is unavailable — {reason}"
                    )))
                    .await;
                fallbacks = Some(match self.backend.list_models().await {
                    Ok(models) => order_fallbacks(models, &current),
                    Err(list_error) => {
                        return Err(anyhow!(
                            "{current} is unavailable — {reason}; fetching the fallback model list failed too ({list_error})"
                        ));
                    }
                });
            }
            let list = fallbacks.as_ref().expect("fallback list loaded above");
            let Some(next) = list.iter().find(|id| !tried.contains(*id)) else {
                return Err(anyhow!(
                    "all {} available model(s) failed — last error: {reason}",
                    tried.len()
                ));
            };
            if tried.len() >= MAX_MODELS_PER_SEND {
                return Err(anyhow!(
                    "tried {} models without success — last error: {reason}",
                    tried.len()
                ));
            }
            let next = next.clone();
            let _ = tx
                .send(StreamEvent::Notice(format!("switching to {next}")))
                .await;
            tried.push(next);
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

/// Rank the models left after a failure: models from the same family (the
/// namespace before the `/`, e.g. `AcmeAI/…`) first, since a sibling
/// model is the likeliest drop-in replacement; everything else keeps the
/// API's own order. The failed model and duplicates are dropped.
fn order_fallbacks(models: Vec<String>, failed: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let family = failed.split('/').next().unwrap_or("").to_ascii_lowercase();
    let mut kin = Vec::new();
    let mut rest = Vec::new();
    for id in models {
        if id.eq_ignore_ascii_case(failed) || !seen.insert(id.clone()) {
            continue;
        }
        let same_family = !family.is_empty()
            && id
                .split('/')
                .next()
                .unwrap_or("")
                .eq_ignore_ascii_case(&family);
        if same_family {
            kin.push(id);
        } else {
            rest.push(id);
        }
    }
    kin.extend(rest);
    kin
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

    #[test]
    fn fallback_order_prefers_the_same_family() {
        let ordered = order_fallbacks(
            vec![
                "OtherOrg/other-model".into(),
                "Acmeai/acme-model-1".into(),
                "AcmeAI/acme-model-2".into(),
                "OtherOrg/other-model".into(),
                "AcmeAI/acme-model-2".into(),
            ],
            "AcmeAI/acme-model-3",
        );
        assert_eq!(
            ordered,
            vec![
                "Acmeai/acme-model-1",
                "AcmeAI/acme-model-2",
                "OtherOrg/other-model"
            ]
        );
    }

    struct EffortBackend {
        models: Vec<String>,
        attempts: Arc<Mutex<Vec<(String, ReasoningEffort)>>>,
    }

    impl ChatBackend for EffortBackend {
        fn list_models(&self) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + '_>> {
            let models = self.models.clone();
            Box::pin(async move { Ok(models) })
        }

        fn stream_completion(
            &self,
            request: &CompletionRequest,
            _tx: Sender<StreamEvent>,
        ) -> Pin<Box<dyn Future<Output = Result<(), Failure>> + Send + '_>> {
            let model = request.model.clone();
            self.attempts
                .lock()
                .unwrap()
                .push((model.clone(), request.reasoning_effort));
            Box::pin(async move {
                if model == "gpt-5" {
                    Err(Failure::Retryable("model unavailable".into()))
                } else {
                    Ok(())
                }
            })
        }
    }

    #[tokio::test]
    async fn context_budget_is_rechecked_before_a_smaller_fallback_model_is_sent() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let client = ApiClient::new(Box::new(EffortBackend {
            models: vec!["gpt-5-mini".into()],
            attempts: attempts.clone(),
        }));
        let mut request = CompletionRequest::new(
            vec![Message::new(
                crate::api::types::Role::User,
                "x".repeat(50000),
            )],
            "gpt-5".into(),
            0.7,
        );
        let mut config = crate::context::ContextConfig::default();
        config.model_windows.insert("fixture/gpt-5".into(), 65000);
        config
            .model_windows
            .insert("fixture/gpt-5-mini".into(), 16000);
        request.context = Some(("fixture".into(), config, None));
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = client.stream_request(request, tx).await.unwrap_err();
        assert!(error.to_string().contains("fallback context budget"));
        assert_eq!(attempts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn explicit_context_window_is_used_when_checking_fallback_models() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let client = ApiClient::new(Box::new(EffortBackend {
            models: vec!["gpt-5-mini".into()],
            attempts: attempts.clone(),
        }));
        let mut request = CompletionRequest::new(
            vec![Message::new(
                crate::api::types::Role::User,
                "x".repeat(50000),
            )],
            "gpt-5".into(),
            0.7,
        );
        let mut config = crate::context::ContextConfig::default();
        config
            .model_windows
            .insert("fixture/gpt-5-mini".into(), 16000);
        request.context = Some(("fixture".into(), config, Some(65536)));
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        client.stream_request(request, tx).await.unwrap();
        assert_eq!(attempts.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn reasoning_effort_is_preserved_across_model_fallback() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let client = ApiClient::new(Box::new(EffortBackend {
            models: vec!["gpt-5".into(), "gpt-5-mini".into()],
            attempts: attempts.clone(),
        }));
        let (tx, _rx) = tokio::sync::mpsc::channel(8);

        client
            .stream_request(
                CompletionRequest::new(vec![], "gpt-5".into(), 0.7)
                    .with_reasoning_effort(ReasoningEffort::High),
                tx,
            )
            .await
            .unwrap();

        assert_eq!(
            *attempts.lock().unwrap(),
            vec![
                ("gpt-5".into(), ReasoningEffort::High),
                ("gpt-5-mini".into(), ReasoningEffort::High),
            ]
        );
    }
}
