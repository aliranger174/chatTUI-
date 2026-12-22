//! Failure classification shared by every backend: turning an HTTP status and
//! a response body into a [`Failure`], and distilling the API's error text.

use crate::api::types::Failure;
use serde_json::Value;

#[derive(Debug)]
pub struct ContextLimitError;

impl std::fmt::Display for ContextLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("context limit reached; use /compact, shorten the current task, or configure context.model_windows")
    }
}
impl std::error::Error for ContextLimitError {}

/// A failed tool round that the model can correct on the next turn.
#[derive(Debug)]
pub struct TruncatedTools(pub Vec<(String, String)>);

impl std::fmt::Display for TruncatedTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tool calls were truncated and none ran")
    }
}
impl std::error::Error for TruncatedTools {}

/// Decide how the orchestrator should react to a failed chat attempt.
///
/// - [`Failure::Transient`] — the same model may answer fine if asked again:
///   network trouble, HTTP 408/429/5xx, or a "busy / overloaded" message.
///   The orchestrator retries the same model with backoff.
/// - [`Failure::ContextLimit`] — the conversation is too big for the model.
/// - [`Failure::Fatal`] — retrying will not help (rejected credentials, a
///   rejected request, an unknown model, protocol errors). The error is
///   shown to the user.
///
/// `status` is the HTTP status, or `0` when the API failed inside a 200-OK
/// stream and only the error text is known.
pub(crate) fn classify_failure(status: u16, body: &str) -> Failure {
    let lower = body.to_ascii_lowercase();
    let parsed = serde_json::from_str::<Value>(body).unwrap_or_default();
    let error = parsed.get("error").unwrap_or(&parsed);
    let kind = error["type"].as_str().unwrap_or_default();
    if kind == "insufficient_quota" || error["code"] == "insufficient_quota" {
        return Failure::Fatal(
            "the API quota is exhausted — check your usage and billing limits".into(),
        );
    }
    if status == 403 || kind == "permission_error" {
        return Failure::Fatal(
            "the API denied access — check your model and project permissions".into(),
        );
    }

    // Wrong credentials are fatal no matter which model is asked — and
    // retrying the same one is pointless.
    const AUTH: &[&str] = &[
        "invalid api key",
        "invalid_api_key",
        "incorrect api key",
        "missing api key",
        "api key not valid",
        "invalid x-api-key",
        "unauthorized",
        "authentication",
        "not authenticated",
        "forbidden",
    ];
    if status == 401 || AUTH.iter().any(|phrase| lower.contains(phrase)) {
        // Error messages can include the supplied key.
        return Failure::Fatal("the API rejected the credentials — check your API key".into());
    }

    // Server-side and transport trouble on a real HTTP status: timeouts,
    // throttling, and upstream outages. The same model may answer fine a few
    // seconds later, so these get same-model retries with backoff first.
    if status == 408 || status == 429 || (500..=599).contains(&status) {
        return Failure::Transient(compact_failure(
            "the API hit a transient error",
            status,
            body,
        ));
    }

    // An oversized conversation is not fixed by trying another model: it
    // repeats the same payload (sometimes with an even smaller window).
    if status == 413
        || (matches!(status, 0 | 400 | 422)
            && [
                "context length",
                "context_length",
                "context window",
                "maximum context",
                "too many tokens",
                "prompt too long",
                "prompt is too long",
                "input token count",
                "input too long",
                "payload too large",
                "request too large",
            ]
            .iter()
            .any(|phrase| lower.contains(phrase)))
    {
        return Failure::ContextLimit(compact_failure(
            "conversation exceeds the model's context or request limit — start a new session",
            status,
            body,
        ));
    }

    // A busy or overloaded model with no retry status (common for errors
    // inside a 200-OK stream): the same model may answer a moment later.
    const BUSY: &[&str] = &[
        "high demand",
        "overload",
        "at capacity",
        "temporarily unavailable",
        "try again",
        "rate limit",
        "too many requests",
    ];
    if matches!(kind, "api_error" | "rate_limit_error" | "overloaded_error")
        || BUSY.iter().any(|phrase| lower.contains(phrase))
    {
        return Failure::Transient(compact_failure("the model is busy", status, body));
    }

    Failure::Fatal(compact_failure("the request failed", status, body))
}

/// One-line reason for a failed attempt: prefer the API's own error message,
/// fall back to the raw body, and keep it short.
fn compact_failure(label: &str, status: u16, body: &str) -> String {
    let detail = error_detail(body);
    if status == 0 {
        format!("{label}: {detail}")
    } else {
        format!("{label} (HTTP {status}: {detail})")
    }
}

/// Extract a short error message from a failed response body: use the
/// OpenAI/Anthropic/Gemini `error.message` when present, otherwise the
/// trimmed body.
pub(crate) fn error_detail(body: &str) -> String {
    let trimmed = body.trim();
    let detail = serde_json::from_str::<Value>(trimmed)
        .ok()
        .and_then(|value| {
            value["error"]["message"]
                .as_str()
                .or_else(|| value["message"].as_str())
                .or_else(|| value["detail"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| trimmed.to_string());
    truncate_chars(detail.trim(), 200)
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_errors_are_typed_for_http_and_stream_rejections() {
        for (status, message) in [
            (400, "maximum context length"),
            (422, "prompt too long"),
            (400, "prompt is too long"),
            (400, "input token count exceeds the maximum number of tokens allowed"),
            (0, "context_length_exceeded"),
            (0, "input too long"),
            (413, "body too large"),
        ] {
            assert!(matches!(
                classify_failure(status, message),
                Failure::ContextLimit(_)
            ));
        }
        assert!(matches!(
            classify_failure(401, "invalid api key"),
            Failure::Fatal(_)
        ));
    }

    #[test]
    fn classifies_transient_and_fatal_failures() {
        // Server-side trouble and throttling → retry the same model first.
        assert!(matches!(
            classify_failure(503, "The model is currently experiencing high demand"),
            Failure::Transient(_)
        ));
        assert!(matches!(
            classify_failure(429, "slow down"),
            Failure::Transient(_)
        ));
        assert!(matches!(
            classify_failure(413, ""),
            Failure::ContextLimit(_)
        ));
        assert!(matches!(
            classify_failure(500, "oops"),
            Failure::Transient(_)
        ));
        assert!(matches!(
            classify_failure(408, "gateway timeout"),
            Failure::Transient(_)
        ));

        // A rejected request or unknown model is reported, never retried
        // and never sent to another model.
        assert!(matches!(
            classify_failure(400, "{\"error\":{\"message\":\"Model not found\"}}"),
            Failure::Fatal(_)
        ));

        // Credentials never get better by retrying or switching models.
        assert!(matches!(
            classify_failure(401, "{\"error\":{\"message\":\"Invalid API key\"}}"),
            Failure::Fatal(_)
        ));
        assert!(matches!(
            classify_failure(401, "{\"error\":{\"message\":\"invalid x-api-key\"}}"),
            Failure::Fatal(_)
        ));
        assert!(matches!(
            classify_failure(405, "method not allowed"),
            Failure::Fatal(_)
        ));
        assert!(matches!(
            classify_failure(
                403,
                "Project `proj_x` does not have access to model `acme-model-1`"
            ),
            Failure::Fatal(_)
        ));

        // Mid-stream failure texts (status 0): a busy model is retried,
        // unknown text is fatal.
        assert!(matches!(
            classify_failure(0, "Model is currently getting high demand, try later"),
            Failure::Transient(_)
        ));
        assert!(matches!(
            classify_failure(0, "unknown Explosion"),
            Failure::Fatal(_)
        ));
    }

    #[test]
    fn structured_errors_and_permanent_statuses_take_precedence_over_retry_hints() {
        for (status, body) in [
            (401, "key expired, try again"),
            (403, "access denied, try again later"),
            (
                429,
                r#"{"error":{"code":"insufficient_quota","message":"billing limit"}}"#,
            ),
            (
                0,
                r#"{"error":{"type":"permission_error","message":"try again"}}"#,
            ),
        ] {
            assert!(
                matches!(classify_failure(status, body), Failure::Fatal(_)),
                "{status} {body}"
            );
        }
        for kind in ["api_error", "rate_limit_error", "overloaded_error"] {
            let body = serde_json::json!({"error":{"type":kind,"message":"unavailable"}});
            assert!(
                matches!(
                    classify_failure(0, &body.to_string()),
                    Failure::Transient(_)
                ),
                "{kind}"
            );
        }
    }

    #[test]
    fn error_detail_prefers_the_api_message() {
        assert_eq!(error_detail("{\"error\":{\"message\":\"boom\"}}"), "boom");
        assert_eq!(error_detail("{\"detail\":\"detailed\"}"), "detailed");
        assert_eq!(error_detail(" plain text "), "plain text");
        assert_eq!(error_detail(""), "");
        assert!(error_detail(&"x".repeat(500)).chars().count() <= 201);
    }
}
