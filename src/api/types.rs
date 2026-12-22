//! Protocol-neutral request/response vocabulary shared by every chat backend.

/// Requested model reasoning effort. `Auto` leaves the provider's default
/// behavior untouched; the other levels are mapped by each protocol adapter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    #[default]
    Auto,
    Off,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// A tool call requested by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String, // JSON string
    /// The provider's opaque reasoning signature for this call, when it
    /// gives one (Gemini's `thoughtSignature` on the functionCall part).
    /// It is the only carrier of the model's private reasoning state and
    /// must be echoed back verbatim when replaying the call, or Gemini's
    /// thinking models reject the turn with 400. Other providers leave it
    /// `None`.
    pub signature: Option<String>,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
            signature: None,
        }
    }

    /// Attach the provider's opaque reasoning signature. Treated as a black
    /// box: never parsed, never modified, only round-tripped.
    pub fn with_signature(mut self, signature: impl Into<String>) -> Self {
        self.signature = Some(signature.into());
        self
    }
}

pub use crate::tools::ToolDefinition;

/// Normalized counts for one completed provider request, including cached input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// Only a confirmed provider finish may return calls for validation and execution.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CompletedTurn {
    pub calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
}

/// Provisional updates. The task result determines completion.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A piece of assistant text.
    Delta(String),
    /// A piece of the model's reasoning: shown apart from the answer, saved
    /// in its own field, never sent back to the API.
    Reasoning(String),
    /// Progress information, shown as a quiet transcript row.
    Notice(String),
    /// A same-model retry starts after a backoff. The UI shows a countdown.
    Retry {
        attempt: u8,
        max: u8,
        wait_ms: u64,
        reason: String,
    },
}

/// Why a chat attempt failed, and what the orchestrator may do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    ContextLimit(String),
    /// The provider ended generation at its output token limit.
    OutputLimit,
    /// Only call IDs and names survive a cut-off tool batch. Never retry the
    /// original request or pass these entries to the tool executor.
    TruncatedTools(Vec<(String, String)>),
    /// The same model may answer fine if asked again: network failures,
    /// connect problems, idle timeouts, HTTP 408/429/5xx, a busy model. The
    /// orchestrator retries the *same* model with backoff.
    Transient(String),
    /// A transient response with a server-provided delay in seconds.
    RetryAfter(String, u64),
    /// Retrying will not help: rejected credentials, a rejected request or
    /// unknown model, protocol errors, a stream that broke after output
    /// started. The request ends with this error.
    Fatal(String),
}

/// Whole-pipeline limits. Do not rely on SSE framing or the tool's display
/// truncation alone: builders and UI buffers retain their own copies.
pub const MAX_RESPONSE_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TOOL_ARGUMENT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TOOL_CALLS_PER_TURN: usize = 32;
pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

/// Full-file writes share the batch budget. Other tools have a smaller
/// per-call allowance. Apply the same policy to streaming and history.
pub fn tool_arguments_fit(name: &str, bytes: usize) -> bool {
    bytes <= MAX_REQUEST_BYTES && (name == "write_file" || bytes <= MAX_TOOL_ARGUMENT_BYTES)
}

/// How many attempts a single message gets on [`Failure::Transient`] errors
/// (network, timeouts, throttling) before the error is reported.
pub const MAX_RETRIES_PER_MODEL: usize = 3;

/// A message's speaker. Each backend maps these onto its own wire roles
/// (OpenAI `system/assistant/user`, Anthropic's top-level `system` + content
/// blocks, Gemini `user/model` + `systemInstruction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    Assistant,
    User,
    Tool,
}

impl From<&str> for Role {
    fn from(role: &str) -> Self {
        match role {
            "system" => Role::System,
            "assistant" => Role::Assistant,
            "tool" => Role::Tool,
            _ => Role::User,
        }
    }
}

/// One message in a conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub tool_call_id: Option<String>,
    pub tool_calls: Option<Vec<ToolCall>>,
}

impl Message {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_call_id: None,
            tool_calls: None,
        }
    }

    pub fn with_tool_call_id(mut self, id: impl Into<String>) -> Self {
        self.tool_call_id = Some(id.into());
        self
    }

    pub fn with_tool_calls(mut self, calls: Vec<ToolCall>) -> Self {
        self.tool_calls = Some(calls);
        self
    }

    /// Helper for tool result messages — used to backfill a missing result so
    /// a replayed history keeps its assistant/tool pairing.
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: None,
        }
    }
}

/// Everything a backend needs to run one completion.
#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub messages: Vec<Message>,
    pub model: String,
    /// `None` leaves the provider's own default in place.
    pub temperature: Option<f32>,
    pub reasoning_effort: ReasoningEffort,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<String>, // "auto", "none", etc.
    pub max_output_tokens: u64,
}

impl CompletionRequest {
    pub fn new(messages: Vec<Message>, model: String, temperature: Option<f32>) -> Self {
        Self {
            messages,
            model,
            temperature,
            reasoning_effort: ReasoningEffort::Auto,
            tools: Vec::new(),
            tool_choice: None,
            max_output_tokens: crate::context::OUTPUT_RESERVE as u64,
        }
    }

    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        if !self.tools.is_empty() {
            self.tool_choice = Some("auto".to_string());
        }
        self
    }

    pub fn offers_write_file(&self) -> bool {
        self.tools.iter().any(|tool| tool.name == "write_file")
    }

    pub fn with_reasoning_effort(mut self, reasoning_effort: ReasoningEffort) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }
}

/// Split reasoning that a model wrote inline at the very start of its answer
/// (`<think>…</think>answer`, as local reasoning models do) from the answer.
/// Only leading blocks count: a `<think>` later in an answer is plain text.
/// An unclosed leading block is all reasoning.
pub fn split_inline_reasoning(text: &str) -> (String, &str) {
    let mut reasoning = String::new();
    let mut rest = text;
    while let Some(inner) = rest.trim_start().strip_prefix("<think>") {
        let (thought, after) = inner.split_once("</think>").unwrap_or((inner, ""));
        let thought = thought.trim();
        if !thought.is_empty() {
            if !reasoning.is_empty() {
                reasoning.push_str("\n\n");
            }
            reasoning.push_str(thought);
        }
        rest = after;
    }
    let answer = if rest.len() < text.len() { rest.trim_start() } else { text };
    (reasoning, answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_effort_defaults_to_auto_and_has_stable_config_values() {
        assert_eq!(ReasoningEffort::default(), ReasoningEffort::Auto);
        for (json, effort, label) in [
            ("\"auto\"", ReasoningEffort::Auto, "auto"),
            ("\"off\"", ReasoningEffort::Off, "off"),
            ("\"low\"", ReasoningEffort::Low, "low"),
            ("\"medium\"", ReasoningEffort::Medium, "medium"),
            ("\"high\"", ReasoningEffort::High, "high"),
            ("\"xhigh\"", ReasoningEffort::XHigh, "xhigh"),
            ("\"max\"", ReasoningEffort::Max, "max"),
        ] {
            assert_eq!(serde_json::from_str::<ReasoningEffort>(json).unwrap(), effort);
            assert_eq!(effort.as_str(), label);
        }
        assert!(serde_json::from_str::<ReasoningEffort>("\"extreme\"").is_err());
    }

    #[test]
    fn completion_request_keeps_reasoning_effort() {
        let request = CompletionRequest::new(vec![], "model".into(), None)
            .with_reasoning_effort(ReasoningEffort::High);
        assert_eq!(request.reasoning_effort, ReasoningEffort::High);
    }

    #[test]
    fn only_leading_think_blocks_are_split_off_as_reasoning() {
        assert_eq!(split_inline_reasoning("<think>plan</think>\nAnswer"), ("plan".into(), "Answer"));
        assert_eq!(split_inline_reasoning("<think>still going"), ("still going".into(), ""));
        assert_eq!(
            split_inline_reasoning("<think>a</think><think>b</think>done"),
            ("a\n\nb".into(), "done")
        );
        // A <think> later in the answer is ordinary text.
        let quoted = "Wrap it in <think>…</think> tags.";
        assert_eq!(split_inline_reasoning(quoted), (String::new(), quoted));
        assert_eq!(split_inline_reasoning("plain"), (String::new(), "plain"));
    }
}
