//! Provider configuration and the chat interface used by the genai backend.

mod genai;

use crate::api::types::{CompletedTurn, CompletionRequest, Failure, ReasoningEffort, StreamEvent};
use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::mpsc::Sender;

/// HTTP timeouts for the provider client.
///
/// Deliberately no blanket whole-request timeout: it would include reading
/// the streamed body and cut long generations off mid-answer. Streams are
/// instead guarded by a progress deadline that ignores keep-alive frames.
/// Request headers and small response bodies have their own bounds.
#[derive(Debug, Clone, Copy)]
pub struct HttpTimeouts {
    /// How long establishing the connection may take before giving up.
    pub connect: Duration,
    /// Maximum gap without answer text or tool-call data. SSE keep-alive
    /// frames do not reset this timer.
    pub idle: Duration,
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(15),
            idle: Duration::from_secs(90),
        }
    }
}

/// HTTP error/model-list responses are not SSE. Never collect them with
/// `response.text()` / `response.json()` without a size or progress bound.
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;

/// Append a protocol path below the configured directory, keeping the query intact.
fn endpoint_url(base: &str, path: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base)?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "provider URL must use HTTP(S) without embedded credentials or a fragment"
    );
    url.path_segments_mut()
        .map_err(|_| anyhow!("invalid provider URL"))?
        .pop_if_empty()
        .extend(path.trim_start_matches('/').split('/'));
    Ok(url)
}

async fn bounded_body(response: reqwest::Response, idle: Duration) -> Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    let deadline = std::time::Instant::now() + idle.min(Duration::from_secs(30));
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let chunk = tokio::time::timeout(remaining, stream.next())
            .await
            .map_err(|_| anyhow!("HTTP response body stalled or exceeded its 30s deadline"))?;
        match chunk {
            Some(Ok(chunk)) => {
                if body.len().saturating_add(chunk.len()) > MAX_HTTP_BODY_BYTES {
                    anyhow::bail!("HTTP response body exceeded 1 MiB");
                }
                body.extend_from_slice(&chunk);
            }
            Some(Err(error)) => return Err(error.without_url().into()),
            None => return Ok(body),
        }
    }
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn http_failure(status: u16, body: &str, headers: &reqwest::header::HeaderMap) -> Failure {
    let failure = crate::api::error::classify_failure(status, body);
    if let Failure::Transient(reason) = failure {
        if headers
            .get("x-should-retry")
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"false"))
        {
            return Failure::Fatal(reason);
        }
        return match retry_after(headers) {
            Some(seconds) => Failure::RetryAfter(reason, seconds),
            None => Failure::Transient(reason),
        };
    }
    failure
}

/// The wire protocol selected by the provider profile, independent of model name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    OpenAICompatible,
    OpenAIResponses,
    Anthropic,
    Gemini,
    Ollama,
}

impl ProviderKind {
    /// Build the backend for this protocol, bound to a key, endpoint and
    /// timeout policy.
    pub fn build(
        self,
        api_key: String,
        base_url: String,
        timeouts: HttpTimeouts,
    ) -> Box<dyn ChatBackend> {
        Box::new(genai::GenaiBackend::new(self, api_key, base_url, timeouts))
    }
}

fn claude_budget_only(name: &str) -> bool {
    ["claude-sonnet-4-5", "claude-opus-4-5", "claude-haiku-4-5"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

pub(crate) fn gemini_model_id(model: &str) -> &str {
    model
        .strip_prefix("publishers/google/models/")
        .or_else(|| model.strip_prefix("models/"))
        .unwrap_or(model)
}

pub(crate) fn validate_model_id(
    kind: ProviderKind,
    model: &str,
    effort: ReasoningEffort,
) -> Result<(), Failure> {
    let model = if kind == ProviderKind::Gemini {
        let name = gemini_model_id(model);
        if name.contains(['/', '?', '#', '\\', '%']) {
            return Err(Failure::Fatal("invalid Gemini model ID".into()));
        }
        name
    } else {
        model
    };
    if model.trim().is_empty() {
        return Err(Failure::Fatal("select a model with /model".into()));
    }
    // The SDK interprets namespaces and effort suffixes even on an explicit target.
    if model.contains("::")
        || (kind != ProviderKind::Ollama
            && effort == ReasoningEffort::Auto
            && ::genai::chat::ReasoningEffort::from_model_name(model)
                .0
                .is_some())
    {
        return Err(Failure::Fatal(format!(
            "the provider library would change the literal model ID '{model}'"
        )));
    }
    Ok(())
}

pub(crate) fn validate_effort(
    kind: ProviderKind,
    model: &str,
    effort: ReasoningEffort,
) -> Result<(), Failure> {
    use ReasoningEffort::{Auto, Max, Off, XHigh};
    if effort == Auto {
        return Ok(());
    }
    let extended = matches!(effort, XHigh | Max);
    let unknown = || {
        Failure::Fatal(format!(
            "reasoning effort controls are not configured for {model} — choose /effort auto"
        ))
    };
    let unsupported = match kind {
        ProviderKind::Anthropic => {
            let name = model.to_ascii_lowercase();
            if name.starts_with("claude-sonnet-5-5") {
                effort == Off
            } else if name.starts_with("claude-opus-4-8") {
                false
            } else if claude_budget_only(&name)
                || name.starts_with("claude-sonnet-4-6")
                || name.starts_with("claude-opus-4-6")
            {
                extended
            } else {
                return Err(unknown());
            }
        }
        ProviderKind::Gemini => {
            let name = gemini_model_id(model).to_ascii_lowercase();
            let pro = name.starts_with("gemini-2.5-pro");
            if !pro && !name.starts_with("gemini-2.5-flash") && !name.starts_with("gemini-3") {
                return Err(unknown());
            }
            extended || (pro && effort == Off)
        }
        ProviderKind::Ollama => extended,
        ProviderKind::OpenAICompatible | ProviderKind::OpenAIResponses => false,
    };
    if unsupported {
        return Err(Failure::Fatal(format!(
            "reasoning effort '{}' is unsupported for {model} — choose /effort auto",
            effort.as_str()
        )));
    }
    Ok(())
}

/// One provider attempt. Buffer calls until positive completion and never
/// request a retry after emitting text or reasoning.
pub trait ChatBackend: Send + Sync {
    /// The model ids the endpoint currently offers, sorted case-insensitively.
    fn list_models(&self) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + '_>>;

    /// Send progress only. Return a single confirmed outcome or a classified error.
    fn stream_completion(
        &self,
        request: &CompletionRequest,
        tx: Sender<StreamEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<CompletedTurn, Failure>> + Send + '_>>;
}

#[cfg(test)]
/// Serve one canned SSE response on a local port. Each event is sent
/// after its own pause.
pub(crate) async fn serve_sse(events: Vec<(String, Duration)>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = vec![0u8; 64 * 1024];
        let _ = socket.read(&mut request).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        for (event, pause) in events {
            tokio::time::sleep(pause).await;
            socket
                .write_all(format!("data: {event}\n\n").as_bytes())
                .await
                .unwrap();
            socket.flush().await.unwrap();
        }
    });
    format!("http://{address}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProviderKind::{Gemini, Ollama, OpenAICompatible};
    use ReasoningEffort::{Auto, Low};

    #[test]
    fn gemini_accepts_only_known_model_paths() {
        for model in [
            "gemini-3-flash",
            "models/gemini-3-flash",
            "publishers/google/models/gemini-3-flash",
        ] {
            assert_eq!(gemini_model_id(model), "gemini-3-flash");
            assert!(validate_model_id(Gemini, model, Auto).is_ok());
            assert!(validate_effort(Gemini, model, Low).is_ok());
        }
        for model in [
            "models/",
            "publishers/google/models/",
            "models/models/gemini-3-flash",
            "publishers/other/models/gemini-3-flash",
            "models/gemini-3-flash?query",
        ] {
            assert!(validate_model_id(Gemini, model, Auto).is_err(), "{model}");
        }
        assert!(validate_model_id(OpenAICompatible, "vendor/model", Auto).is_ok());
    }

    #[test]
    fn automatic_effort_never_rewrites_literal_model_names() {
        for model in ["custom-high", "custom-xhigh", "custom-max", "other::model"] {
            assert!(validate_model_id(OpenAICompatible, model, Auto).is_err());
        }
        assert!(validate_model_id(OpenAICompatible, "custom-high", Low).is_ok());
        assert!(validate_model_id(Ollama, "custom-high", Auto).is_ok());
        assert!(validate_model_id(Ollama, "other::model", Auto).is_err());
    }
}
