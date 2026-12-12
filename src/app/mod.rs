//! Application state and the actions shared across all feature modules.
//!
//! `App` is the single source of truth for the TUI: the conversation
//! transcript (`cells`), the in-flight stream, the composer buffer, and the
//! open overlay. The feature modules add behaviour to `App` through their own
//! `impl App` blocks:
//!
//! - [`composer`]: text editing, cursor movement, paste and history recall
//! - [`commands`]: slash commands and the slash popup
//! - [`streaming`]: running a chat request, consuming its tokens, and the
//!   agent's tool rounds (which pause for the user's OK in manual approval)
//! - [`models`]: the `/model` picker and availability-based default models
//! - [`providers`]: the `/provider` picker and switching
//! - [`overlay`]: the full-screen popups (shortcuts, history, code, models)

pub mod commands;
pub mod composer;
mod context;
pub mod models;
pub mod overlay;
pub mod providers;
pub mod streaming;

pub use commands::SLASH_COMMANDS;
pub use models::ModelCatalog;
pub use overlay::Overlay;

use crate::api::types::{StreamEvent, ToolCall};
use crate::config::Config;
use crate::sandbox::os_isolation::OsIsolation;
use crate::sandbox::permissions::{PermissionMode, ToolKind};
use crate::sandbox::{Sandbox, SandboxConfig};
use crate::session::manager::SessionManager;
use anyhow::Result;
use std::collections::HashSet;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Receiver;
use tokio::task::JoinHandle;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PLACEHOLDER: &str = "Ask chatTUI to do anything";
pub const MAX_COMPOSER_ROWS: usize = 8;
pub const MAX_COMPOSER_BYTES: usize = 1024 * 1024;
/// Number of rows visible inside overlay lists (history / models / code); also
/// the page size for pgup/pgdn navigation within an overlay.
pub const OVERLAY_ROWS: usize = 12;
const QUIT_PRIME_WINDOW: Duration = std::time::Duration::from_secs(2);

/// Identical failing tool rounds in a row before the agent is stopped —
/// the stagnation guard. The same call failing repeatedly means the model
/// is looping, not working; three repetitions prove it within a few rounds
/// instead of letting it run to a step counter.
pub const AGENT_STAGNATION_LIMIT: usize = 3;
/// Consecutive rounds in which every tool result is an error before the
/// agent is stopped — the "nothing is working anymore" guard.
pub const AGENT_CONSECUTIVE_FAILURE_LIMIT: usize = 4;

/// A rendered entry of the conversation transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    User(String),
    Assistant(String),
    /// The reasoning shown before an assistant answer, and how many seconds
    /// it took when that was measured.
    Reasoning(String, Option<u64>),
    Error(String),
    Notice(String),
    ToolCall {
        name: String,
        args: String,
        id: String,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
}

/// What the status row shows while the API client waits out a retry backoff.
/// Set by `StreamEvent::Retry`, cleared as soon as tokens flow again, the
/// stream ends, or the user interrupts.
#[derive(Debug, Clone)]
pub struct RetryView {
    /// When the backoff started — the countdown is derived from this, so the
    /// animation needs no extra timer.
    pub started: Instant,
    /// How long the backoff lasts in total.
    pub wait: Duration,
    /// Which retry this is (1-based) and the maximum.
    pub attempt: u8,
    pub max: u8,
    /// Why the previous attempt failed, shown dimmed after the countdown.
    pub reason: String,
}

/// A clipboard request whose utility probe is still running on a worker.
pub(crate) struct ClipboardPending {
    pub text: String,
    pub lang: String,
    pub lines: usize,
}

/// One ordered agent tool round. Either parked on approval or polling one
/// background task; terminal input and redraws never await the task.
struct ToolRound {
    calls: Vec<ToolCall>,
    /// Index of the call that runs next — while parked, the one being asked about.
    next: usize,
    /// How many of the calls that already ran failed (feeds the health guards).
    failures: usize,
    /// The user's answer for `calls[next]`; `None` while the prompt is up.
    answer: Option<bool>,
    /// Page of a long command, URL or search query on the approval card.
    approval_page: usize,
    /// At most one tool at a time; results are recorded in model order.
    in_flight: Option<JoinHandle<Result<String>>>,
    /// Esc requests cancellation. The current file operation is allowed to
    /// finish so we can report its actual outcome before closing the round.
    cancelled: bool,
    cancel: Arc<AtomicBool>,
}

pub struct App {
    pub config: Config,
    pub sessions: SessionManager,
    pub cells: Vec<Cell>,
    pub response: String,
    /// Reasoning streamed so far for the in-flight answer.
    pub reasoning: String,
    /// When the in-flight reasoning started, and its length in seconds once
    /// the answer began.
    pub reasoning_started: Option<Instant>,
    pub reasoning_secs: Option<u64>,
    pub streaming: bool,
    pub context_preparing: bool,
    context_updates: Option<Receiver<context::ContextUpdate>>,
    context_view: Option<context::ContextView>,
    pub stream_started: Option<Instant>,
    pub tokens: Option<Receiver<StreamEvent>>,
    /// Handle for the in-flight LLM request task so `interrupt()` can abort
    /// it (dropping the request future closes the HTTP stream) instead of
    /// leaving it running after the user cancelled.
    stream_task: Option<JoinHandle<()>>,
    pub models: ModelCatalog,
    models_rx: Option<Receiver<Result<Vec<String>>>>,
    /// Whether the in-flight model-list fetch is a background
    /// availability-based default-model pick (`true`) rather than a fetch
    /// the `/model` picker explicitly requested (`false`).
    models_fetch_auto: bool,
    pub composer: String,
    /// Byte offset of the editing cursor inside `composer` (char boundary).
    pub cursor: usize,
    pub prompt_history: Vec<String>,
    pub history_nav: Option<(usize, String)>,
    pub scroll_from_bottom: u16,
    pub overlay: Option<Overlay>,
    pub slash_selected: usize,
    /// Keep finished reasoning blocks expanded in the transcript.
    pub show_thinking: bool,
    pub quit_primed_at: Option<Instant>,
    /// History row armed by a first `d`; a second `d` on it deletes.
    pub delete_armed: Option<usize>,
    pub should_quit: bool,
    // Agent / Sandbox state
    pub sandbox: Sandbox,
    pub pending_tool_calls: Vec<ToolCall>,
    pub agent_mode: bool,
    /// `/approve`: `false` = auto (no extra prompts; configured `ask-*`
    /// modes still ask), `true` = manual (the agent pauses for the user's OK
    /// before it writes, edits or runs shell commands). Starts in auto.
    pub manual_approval: bool,
    /// The tool round parked on an approval prompt, if any.
    tool_round: Option<ToolRound>,
    /// Fingerprint (sorted name+arguments) of the previous tool round —
    /// lets the stagnation guard recognize the same round coming back.
    pub agent_last_round_key: Option<String>,
    /// Identical failing rounds seen in a row so far.
    pub agent_repeat_failures: usize,
    /// Rounds in a row where every tool result was an error.
    pub agent_consecutive_failures: usize,
    /// Ids of tool calls whose arguments arrived unparseable (a stream cut
    /// mid-arguments). They get an explicit truncation error instead of a
    /// misleading "missing field", and are persisted with clean JSON.
    pub truncated_tool_calls: HashSet<String>,
    /// Live retry state for the animated status row; `None` outside a
    /// same-model retry backoff.
    pub retry_state: Option<RetryView>,
    /// Last persistence error, to avoid flooding the transcript while still
    /// making unsaved history impossible to mistake for a successful save.
    save_failure: Option<String>,
    pub(crate) clipboard_task: Option<JoinHandle<Option<String>>>,
    pub(crate) clipboard_pending: Option<ClipboardPending>,
}

impl App {
    pub fn new(config: Config, sessions: SessionManager) -> Self {
        // Build sandbox from config — never default to process cwd.
        // An explicit `permission_mode` wins; when it is unset the legacy
        // auto_approve/allow_shell flags decide. Their default true/true
        // combination retains the historical full-auto behavior.
        // An unknown mode fails closed to read-only until config is fixed.
        let (permission_mode, mode_error) = match config.sandbox.permission_mode.as_deref() {
            Some(raw) if !raw.trim().is_empty() => match PermissionMode::parse(raw) {
                Some(mode) => (mode, None),
                None => (
                    PermissionMode::ReadOnly,
                    Some(format!(
                        "unknown sandbox.permission_mode '{raw}' — valid modes: read-only, \
                         workspace-write, ask-before-write, ask-before-shell, full-auto"
                    )),
                ),
            },
            _ => (
                PermissionMode::from_legacy_flags(
                    config.sandbox.auto_approve,
                    config.sandbox.allow_shell,
                ),
                None,
            ),
        };
        // Kernel isolation for shell commands: auto (default) / require /
        // off. An unknown value falls back to auto and reports the typo.
        let (os_isolation, isolation_error) = match config.sandbox.os_isolation.as_deref() {
            Some(raw) if !raw.trim().is_empty() => match OsIsolation::parse(raw) {
                Some(mode) => (mode, None),
                None => (
                    OsIsolation::Auto,
                    Some(format!(
                        "unknown sandbox.os_isolation '{raw}' — valid values: auto, require, off"
                    )),
                ),
            },
            _ => (OsIsolation::Auto, None),
        };
        let sandbox_config = SandboxConfig {
            enabled: config.sandbox.enabled,
            workspace_root: PathBuf::new(),
            auto_approve: config.sandbox.auto_approve,
            allow_shell: config.sandbox.allow_shell,
            max_file_size: 1024 * 1024,
            shell_timeout: Duration::from_secs(config.bash_timeout_secs()),
            permission_mode,
            os_isolation,
            extra_sensitive_names: config.sandbox.extra_sensitive_names.clone(),
        };
        let mut sandbox = Sandbox::new(sandbox_config);
        let mut target_error = None;
        if !config.sandbox.workspace_root.trim().is_empty() {
            if let Err(error) = sandbox.set_target(&config.sandbox.workspace_root) {
                target_error = Some(error.to_string());
            }
        }

        let mut app = Self {
            config,
            sessions,
            cells: Vec::new(),
            response: String::new(),
            reasoning: String::new(),
            reasoning_started: None,
            reasoning_secs: None,
            streaming: false,
            context_preparing: false,
            context_updates: None,
            context_view: None,
            stream_started: None,
            tokens: None,
            stream_task: None,
            models: ModelCatalog::default(),
            models_rx: None,
            models_fetch_auto: false,
            composer: String::new(),
            cursor: 0,
            prompt_history: Vec::new(),
            history_nav: None,
            scroll_from_bottom: 0,
            overlay: None,
            slash_selected: 0,
            show_thinking: false,
            quit_primed_at: None,
            delete_armed: None,
            should_quit: false,
            sandbox,
            pending_tool_calls: Vec::new(),
            agent_mode: true, // Agent mode enabled by default when sandbox enabled
            manual_approval: false,
            tool_round: None,
            agent_last_round_key: None,
            agent_repeat_failures: 0,
            agent_consecutive_failures: 0,
            truncated_tool_calls: HashSet::new(),
            retry_state: None,
            save_failure: None,
            clipboard_task: None,
            clipboard_pending: None,
        };
        app.rebuild_cells();
        if let Some(error) = target_error {
            app.push_error(format!("sandbox target from config is invalid: {error}"));
        }
        if let Some(error) = mode_error {
            app.push_error(format!("sandbox {error}"));
        }
        if let Some(error) = isolation_error {
            app.push_error(format!("sandbox {error}"));
        }
        // For providers whose default model is availability-based (custom
        // providers without an explicit `model`),
        // resolve the default against the endpoint's live model list in the
        // background. Silently keeps the built-in default when the fetch
        // fails or no key is configured.
        app.request_available_default();
        app
    }

    pub(crate) fn rebuild_cells(&mut self) {
        self.context_view = None;
        self.cells = Vec::new();
        for message in self.sessions.current().messages.iter() {
            match message.role.as_str() {
                "assistant" => {
                    if let Some(reasoning) = &message.reasoning {
                        self.cells.push(Cell::Reasoning(reasoning.clone(), message.reasoning_secs));
                    }
                    if let Some(tool_calls) = &message.tool_calls {
                        // Show tool calls as cells
                        for tc in tool_calls {
                            self.cells.push(Cell::ToolCall {
                                name: tc.name.clone(),
                                args: tc.arguments.clone(),
                                id: tc.id.clone(),
                            });
                        }
                        if !message.content.is_empty() {
                            self.cells.push(Cell::Assistant(message.content.clone()));
                        }
                    } else if !message.content.is_empty() || message.reasoning.is_none() {
                        self.cells.push(Cell::Assistant(message.content.clone()));
                    }
                }
                "tool" => {
                    let id = message
                        .tool_call_id
                        .clone()
                        .unwrap_or_else(|| "unknown".to_string());
                    self.cells.push(Cell::ToolResult {
                        id,
                        content: message.content.clone(),
                        is_error: message.is_error,
                    });
                }
                "user" => {
                    self.cells.push(Cell::User(message.content.clone()));
                }
                _ => {
                    self.cells.push(Cell::User(message.content.clone()));
                }
            }
        }
    }

    // -- transient UI actions -------------------------------------------------

    /// `Esc`: close popups first, then interrupt a running stream, then clear the composer.
    pub fn escape(&mut self) {
        if self.overlay.take().is_some() {
            return;
        }
        if self.streaming {
            self.interrupt();
            return;
        }
        if !self.composer.is_empty() {
            self.clear_composer();
        }
    }

    pub fn interrupt(&mut self) {
        self.context_preparing = false;
        self.context_updates = None;
        if let Some(task) = self.stream_task.take() {
            task.abort();
        }
        self.tokens = None;
        // Do not pretend an in-flight file write was never run: the OS may
        // finish it even after its async future is dropped. Keep the round
        // and the UI alive until its result is known; the shell checks this
        // cancellation signal and kills its process group promptly.
        if let Some(round) = self.tool_round.as_mut() {
            round.cancelled = true;
            round.cancel.store(true, Ordering::SeqCst);
            if let Some(task) = &round.in_flight {
                // Drop the DNS/HTTP future immediately. Unlike a file write
                // there is no local mutation to wait for; the remote site may
                // already have seen the request.
                if ToolKind::from_tool_name(&round.calls[round.next].name) == Some(ToolKind::Web) {
                    task.abort();
                }
                self.push_notice("stopping agent — waiting for the current tool to finish".into());
                return;
            }
        }
        self.streaming = false;
        self.stream_started = None;
        self.pending_tool_calls.clear();
        if let Some(round) = self.tool_round.take() {
            for call in round.calls.iter().skip(round.next) {
                let note = "interrupted by the user before this tool could run".to_string();
                self.push_tool_result(call.id.clone(), note.clone(), true);
                let saved = self.sessions.add_tool_result(call.id.clone(), note, true);
                self.report_save(saved);
            }
        }
        self.reset_agent_health();
        self.truncated_tool_calls.clear();
        self.retry_state = None;
        self.finish_partial();
    }

    /// Reset the per-run agent health tracking (stagnation fingerprint,
    /// failure streaks). Called whenever an agent run ends —
    /// finished normally, stopped by a guard, or interrupted.
    pub(crate) fn reset_agent_health(&mut self) {
        self.agent_last_round_key = None;
        self.agent_repeat_failures = 0;
        self.agent_consecutive_failures = 0;
    }

    /// `ctrl+r`: expand / collapse completed reasoning blocks.
    pub fn toggle_thinking(&mut self) {
        self.show_thinking = !self.show_thinking;
    }

    /// The in-flight reasoning and answer: reasoning streamed as its own
    /// field, plus any a local model wrote inline at the start of its answer.
    pub fn live_output(&self) -> (String, &str) {
        let (inline, answer) = crate::api::types::split_inline_reasoning(&self.response);
        let streamed = self.reasoning.trim();
        let reasoning = match (streamed.is_empty(), inline.is_empty()) {
            (true, _) => inline,
            (false, true) => streamed.to_string(),
            (false, false) => format!("{streamed}\n\n{inline}"),
        };
        (reasoning, answer)
    }

    /// True while reasoning streams and no answer text has arrived yet.
    pub fn is_thinking(&self) -> bool {
        if !self.streaming {
            return false;
        }
        let (reasoning, answer) = self.live_output();
        !reasoning.is_empty() && answer.trim().is_empty()
    }

    /// Start the reasoning clock at the first reasoning token and stop it
    /// when the answer begins, for the "Thought for N seconds" summary.
    pub(crate) fn track_reasoning_time(&mut self) {
        if self.reasoning_secs.is_some() {
            return;
        }
        let (has_reasoning, has_answer) = {
            let (reasoning, answer) = self.live_output();
            (!reasoning.is_empty(), !answer.trim().is_empty())
        };
        if !has_reasoning {
            return;
        }
        let started = *self.reasoning_started.get_or_insert_with(Instant::now);
        if has_answer {
            self.reasoning_secs = Some(started.elapsed().as_secs());
        }
    }

    /// Take the in-flight reasoning, its duration and the answer, emptying
    /// the buffers. A reasoning-only turn is timed up to now.
    pub(crate) fn take_output(&mut self) -> (Option<String>, Option<u64>, String) {
        let (reasoning, answer) = self.live_output();
        let answer = answer.to_string();
        let secs = self
            .reasoning_secs
            .take()
            .or_else(|| self.reasoning_started.map(|at| at.elapsed().as_secs()));
        self.reasoning_started = None;
        self.response.clear();
        self.reasoning.clear();
        if reasoning.is_empty() {
            (None, None, answer)
        } else {
            (Some(reasoning), secs, answer)
        }
    }

    /// Transcript cells for one assistant turn: its reasoning, then its text.
    pub(crate) fn push_assistant_cells(
        &mut self,
        reasoning: Option<&str>,
        secs: Option<u64>,
        answer: &str,
    ) {
        if let Some(reasoning) = reasoning {
            self.cells.push(Cell::Reasoning(reasoning.to_string(), secs));
        }
        if !answer.is_empty() {
            self.cells.push(Cell::Assistant(answer.to_string()));
        }
    }

    pub fn scroll(&mut self, delta: i32) {
        let next = self.scroll_from_bottom as i32 + delta;
        self.scroll_from_bottom = next.clamp(0, u16::MAX as i32) as u16;
    }

    // -- quit flow --------------------------------------------------------------

    pub fn prime_quit(&mut self) {
        if self.quit_primed() {
            self.should_quit = true;
        } else {
            self.quit_primed_at = Some(Instant::now());
        }
    }

    /// Whether the screen can change without input (spinners, countdowns,
    /// background work landing), so the loop must keep redrawing.
    pub fn is_animating(&self) -> bool {
        self.streaming
            || self.context_preparing
            || self.tool_round.is_some()
            || self.models_rx.is_some()
            || self.clipboard_task.is_some()
            || self.retry_state.is_some()
            || self.quit_primed()
    }

    pub fn quit_primed(&self) -> bool {
        self.quit_primed_at
            .is_some_and(|at| at.elapsed() < QUIT_PRIME_WINDOW)
    }

    // -- transcript cells ---------------------------------------------------------

    /// Commit an in-flight assistant response (used on completion and interrupt).
    pub(crate) fn finish_partial(&mut self) {
        let (reasoning, secs, answer) = self.take_output();
        if reasoning.is_none() && answer.is_empty() {
            return;
        }
        self.push_assistant_cells(reasoning.as_deref(), secs, &answer);
        let saved = self.sessions.add_assistant(answer, reasoning, secs);
        self.report_save(saved);
    }

    pub(crate) fn report_save(&mut self, result: Result<()>) -> bool {
        match result {
            Ok(()) => {
                if self.save_failure.take().is_some() {
                    self.push_notice("conversation history is saving again".into());
                }
                true
            }
            Err(error) => {
                let detail = format!("{error:#}");
                if self.save_failure.as_deref() != Some(detail.as_str()) {
                    self.push_error(format!(
                        "HISTORY NOT SAVED: {detail} — changes remain in memory only"
                    ));
                }
                self.save_failure = Some(detail);
                false
            }
        }
    }

    pub(crate) fn push_error(&mut self, message: String) {
        self.cells.push(Cell::Error(message));
    }

    pub(crate) fn push_notice(&mut self, message: String) {
        self.cells.push(Cell::Notice(message));
    }

    pub(crate) fn push_tool_call(&mut self, tc: &ToolCall) {
        self.cells.push(Cell::ToolCall {
            name: tc.name.clone(),
            args: tc.arguments.clone(),
            id: tc.id.clone(),
        });
    }

    pub(crate) fn push_tool_result(&mut self, id: String, content: String, is_error: bool) {
        self.cells.push(Cell::ToolResult {
            id,
            content,
            is_error,
        });
    }

    /// The context summary shown on the right-hand side of the footer.
    pub fn context_summary(&self) -> String {
        let session = self.sessions.current();
        let messages = session.messages.len();
        let approval = if self.manual_approval {
            " · approve:manual"
        } else {
            ""
        };
        format!("{} · {messages} msgs{approval}", self.context_indicator())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(round) = &self.tool_round {
            round.cancel.store(true, Ordering::SeqCst);
            if let Some(task) = &round.in_flight {
                task.abort();
            }
        }
        if let Some(task) = &self.stream_task {
            task.abort();
        }
        if let Some(task) = &self.clipboard_task {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> App {
        App::new(Config::default(), SessionManager::for_tests())
    }

    #[test]
    fn escape_closes_overlay_before_stream() {
        let mut app = test_app();
        app.streaming = true;
        app.response = "partial".into();
        app.overlay = Some(Overlay::Shortcuts);
        app.escape();
        assert!(app.overlay.is_none());
        assert!(app.streaming);
        assert_eq!(app.response, "partial");
        assert!(app.cells.is_empty());
        app.escape();
        assert!(!app.streaming);
        assert!(matches!(app.cells.last(), Some(Cell::Assistant(_))));
    }

    #[test]
    fn escape_preserves_reasoning_and_partial_answers() {
        for (streamed, response, reasoning, answer) in [
            ("", "<think>unfinished reasoning", Some("unfinished reasoning"), ""),
            ("", "<think>finished reasoning</think>", Some("finished reasoning"), ""),
            ("", "<think>finished reasoning</think>Partial answer", Some("finished reasoning"), "Partial answer"),
            ("", "Partial answer", None, "Partial answer"),
            ("streamed reasoning", "Partial answer", Some("streamed reasoning"), "Partial answer"),
        ] {
            let mut app = test_app();
            app.streaming = true;
            app.stream_started = Some(Instant::now());
            app.reasoning = streamed.into();
            app.response = response.into();

            app.escape();

            let mut expected = Vec::new();
            if let Some(reasoning) = reasoning {
                expected.push(Cell::Reasoning(reasoning.into(), None));
            }
            if !answer.is_empty() {
                expected.push(Cell::Assistant(answer.into()));
            }
            assert!(!app.streaming);
            assert!(!app.is_thinking());
            assert!(app.stream_started.is_none());
            assert!(app.response.is_empty() && app.reasoning.is_empty());
            assert_eq!(app.cells, expected);
            let messages = &app.sessions.current().messages;
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].role, "assistant");
            assert_eq!(messages[0].content, answer);
            assert_eq!(messages[0].reasoning.as_deref(), reasoning);

            app.interrupt();
            assert_eq!(app.cells.len(), expected.len());
            assert_eq!(app.sessions.current().messages.len(), 1);
            app.rebuild_cells();
            assert_eq!(app.cells, expected);
        }
    }

    #[test]
    fn escape_before_output_does_not_add_an_assistant_message() {
        let mut app = test_app();
        app.streaming = true;
        app.escape();
        app.interrupt();
        assert!(!app.streaming);
        assert!(app.cells.is_empty());
        assert!(app.sessions.current().messages.is_empty());
    }

    #[tokio::test]
    async fn escape_aborts_thinking_and_discards_late_events() {
        let mut app = test_app();
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        app.streaming = true;
        app.stream_started = Some(Instant::now());
        app.tokens = Some(rx);
        tx.try_send(StreamEvent::Reasoning("saved reasoning".into()))
            .unwrap();
        app.receive_token().await;
        assert!(app.is_thinking());

        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel::<()>();
        app.stream_task = Some(tokio::spawn(async move {
            std::future::pending::<()>().await;
            let _ = stopped_tx.send(());
        }));
        tokio::task::yield_now().await;
        tx.try_send(StreamEvent::Reasoning("late reasoning".into()))
            .unwrap();
        app.retry_state = Some(RetryView {
            started: Instant::now(),
            wait: Duration::from_secs(1),
            attempt: 1,
            max: 3,
            reason: "retry".into(),
        });
        app.pending_tool_calls
            .push(ToolCall::new("c1", "write_file", "{}"));
        app.truncated_tool_calls.insert("c1".into());

        app.escape();
        app.receive_token().await;

        assert!(tokio::time::timeout(Duration::from_secs(1), stopped_rx)
            .await
            .expect("stream task should be aborted")
            .is_err());
        assert!(tx.is_closed());
        assert!(app.stream_task.is_none());
        assert!(app.tokens.is_none());
        assert!(app.retry_state.is_none());
        assert!(app.pending_tool_calls.is_empty());
        assert!(app.truncated_tool_calls.is_empty());
        assert!(matches!(
            app.cells.as_slice(),
            [Cell::Reasoning(text, Some(_))] if text == "saved reasoning"
        ));

        let (next_tx, next_rx) = tokio::sync::mpsc::channel(1);
        next_tx
            .try_send(StreamEvent::Delta("next answer".into()))
            .unwrap();
        drop(next_tx);
        app.streaming = true;
        app.tokens = Some(next_rx);
        app.receive_token().await;
        assert_eq!(app.cells.len(), 2);
        assert_eq!(app.cells[1], Cell::Assistant("next answer".into()));
    }

    #[test]
    fn quit_needs_double_ctrl_c() {
        let mut app = test_app();
        app.prime_quit();
        assert!(!app.should_quit);
        app.prime_quit();
        assert!(app.should_quit);
    }

    #[test]
    fn an_idle_app_needs_no_redraws_but_a_running_request_does() {
        let mut app = test_app();
        assert!(!app.is_animating());
        app.streaming = true;
        assert!(app.is_animating());
        app.streaming = false;
        app.prime_quit();
        assert!(app.is_animating(), "the quit hint must be drawn and later cleared");
    }
}
