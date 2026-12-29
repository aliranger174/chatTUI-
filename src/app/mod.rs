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
//!   agent's tool rounds (including one-call approvals)
//! - [`models`]: the `/model` picker and model selection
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

use crate::api::types::{CompletedTurn, StreamEvent, ToolCall};
use crate::config::Config;
use crate::sandbox::os_isolation::{OsIsolation, ShellStatus};
use crate::sandbox::permissions::{PermissionMode, ToolKind};
use crate::sandbox::{Approval, Sandbox, SandboxConfig, ToolOutcome};
use crate::session::manager::{SessionManager, WorkRecord};
use anyhow::Result;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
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
    /// Keep only the write summary here. The full body stays in history.
    Write {
        id: String,
        path: String,
        lines: usize,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// A finished tool-using run. Its `children` cells follow it and are
    /// drawn only while `expanded`.
    Work {
        record: WorkRecord,
        expanded: bool,
        children: usize,
    },
}

impl Cell {
    fn tool_call(name: &str, arguments: &str, id: &str) -> Self {
        if name == "write_file" {
            let args = serde_json::from_str::<serde_json::Value>(arguments).unwrap_or_default();
            let content = args["content"].as_str().unwrap_or_default();
            return Self::Write {
                id: id.into(),
                path: args["path"].as_str().unwrap_or("?").into(),
                lines: content.lines().count(),
            };
        }
        Self::ToolCall {
            name: name.into(),
            args: arguments.into(),
            id: id.into(),
        }
    }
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
struct ClipboardPending {
    task: JoinHandle<(String, Option<String>)>,
    /// A code block gets a transcript notice. Mouse copies use the footer.
    block: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Once,
    File,
    Deny,
}

/// One ordered agent tool round. Either parked on approval or polling one
/// background task; terminal input and redraws never await the task.
struct ToolRound {
    calls: Vec<ToolCall>,
    /// Index of the call that runs next — while parked, the one being asked about.
    next: usize,
    /// How many of the calls that already ran failed (feeds the health guards).
    failures: usize,
    pending: Option<Box<Approval>>,
    answer: Option<Answer>,
    /// Current page of the action review, reset after each answer.
    approval_page: usize,
    /// At most one tool at a time; results are recorded in model order.
    in_flight: Option<JoinHandle<Result<ToolOutcome>>>,
    /// Esc requests cancellation. The current file operation is allowed to
    /// finish so we can report its actual outcome before closing the round.
    cancelled: bool,
    cancel: Arc<AtomicBool>,
}

/// A run from its accepted submit until it ends. Only a run that uses a
/// tool gets a work row.
struct WorkRun {
    started: Instant,
    /// Index of the run's first cell: the one after its prompt.
    start: usize,
    tools: bool,
}

struct ShellProbe {
    task: JoinHandle<ShellStatus>,
    cancel: Arc<AtomicBool>,
}

impl Drop for ShellProbe {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.task.abort();
    }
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
    stream_task: Option<JoinHandle<Result<CompletedTurn>>>,
    pub models: ModelCatalog,
    models_rx: Option<Receiver<Result<Vec<String>>>>,
    pub composer: String,
    /// Byte offset of the editing cursor inside `composer` (char boundary).
    pub cursor: usize,
    pub prompt_history: Vec<String>,
    pub history_nav: Option<(usize, String)>,
    pub scroll_from_bottom: usize,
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
    shell_probe: Option<ShellProbe>,
    /// The tool round parked on an approval prompt, if any.
    tool_round: Option<ToolRound>,
    /// Fingerprint (sorted name+arguments) of the previous tool round —
    /// lets the stagnation guard recognize the same round coming back.
    pub agent_last_round_key: Option<String>,
    /// Identical failing rounds seen in a row so far.
    pub agent_repeat_failures: usize,
    /// Rounds in a row where every tool result was an error.
    pub agent_consecutive_failures: usize,
    /// Live retry state for the animated status row; `None` outside a
    /// same-model retry backoff.
    pub retry_state: Option<RetryView>,
    /// Last persistence error, to avoid flooding the transcript while still
    /// making unsaved history impossible to mistake for a successful save.
    save_failure: Option<String>,
    clipboard_pending: Option<ClipboardPending>,
    copy_feedback: Option<(String, Instant)>,
    /// The run in progress, timed from its accepted submit.
    work_run: Option<WorkRun>,
    /// Cell index of the work row selected with `ctrl+o`.
    pub work_nav: Option<usize>,
    /// Set when the selected work row may have scrolled out of view.
    pub work_reveal: bool,
}

impl App {
    pub fn new(config: Config, sessions: SessionManager) -> Self {
        // Translate the old switches once. A shell prohibition belongs to the
        // configuration, so changing the chat's mode cannot remove it.
        let settings = &config.sandbox;
        let mut allow_shell = settings.allow_shell;
        let mut mode_error = None;
        let mut migration = None;
        let permission_mode = match settings.permission_mode.as_deref().map(str::trim) {
            None => match settings.auto_approve {
                None => PermissionMode::Ask,
                Some(true) => PermissionMode::Auto,
                Some(false) => {
                    allow_shell = false;
                    PermissionMode::Ask
                }
            },
            Some(raw) => match raw.to_ascii_lowercase().as_str() {
                "workspace-write" => {
                    allow_shell = false;
                    PermissionMode::Auto
                }
                "ask-before-write" => {
                    allow_shell = false;
                    PermissionMode::Ask
                }
                "ask-before-shell" => {
                    migration = Some("ask-before-shell now uses Ask First. File writes and edits also require approval.");
                    PermissionMode::Ask
                }
                "full-auto" | "fullauto" => PermissionMode::Auto,
                _ => PermissionMode::parse(raw).unwrap_or_else(|| {
                    mode_error = Some(format!(
                        "unknown sandbox.permission_mode {raw:?} — using Read Only. Choose read-only, ask or auto."
                    ));
                    PermissionMode::ReadOnly
                }),
            },
        };
        let os_isolation = OsIsolation::parse(settings.os_isolation.as_deref().unwrap_or("auto"))
            .unwrap_or(OsIsolation::Invalid);
        let sandbox_config = SandboxConfig {
            enabled: settings.enabled,
            allow_shell,
            shell_timeout: Duration::from_secs(config.bash_timeout_secs()),
            permission_mode,
            os_isolation,
            extra_sensitive_names: settings.extra_sensitive_names.clone(),
            ..SandboxConfig::default()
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
            shell_probe: None,
            tool_round: None,
            agent_last_round_key: None,
            agent_repeat_failures: 0,
            agent_consecutive_failures: 0,
            retry_state: None,
            save_failure: None,
            copy_feedback: None,
            clipboard_pending: None,
            work_run: None,
            work_nav: None,
            work_reveal: false,
        };
        app.rebuild_cells();
        if let Some(error) = target_error {
            app.push_error(format!("sandbox target from config is invalid: {error}"));
        }
        if let Some(error) = mode_error {
            app.push_error(error);
        }
        if let Some(notice) = migration {
            app.push_notice(notice.into());
        }
        if os_isolation == OsIsolation::Invalid {
            app.push_error(
                "Shell blocked. Unknown sandbox.os_isolation. Choose auto, require or off.".into(),
            );
        }
        app
    }

    pub(crate) fn rebuild_cells(&mut self) {
        self.context_view = None;
        self.work_run = None;
        self.work_reveal = false;
        self.work_nav = None;
        self.cells = Vec::new();
        // Where the run whose prompt came last starts its steps.
        let mut run_start = None;
        for message in self.sessions.current().messages.iter() {
            match message.role.as_str() {
                "assistant" => {
                    if let Some(reasoning) = &message.reasoning {
                        self.cells.push(Cell::Reasoning(reasoning.clone(), message.reasoning_secs));
                    }
                    if !message.content.is_empty()
                        || (message.reasoning.is_none() && message.tool_calls.is_none())
                    {
                        self.cells.push(Cell::Assistant(message.content.clone()));
                    }
                    if let Some(calls) = &message.tool_calls {
                        for tc in calls {
                            self.cells
                                .push(Cell::tool_call(&tc.name, &tc.arguments, &tc.id));
                        }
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
                    run_start = Some(self.cells.len());
                }
                _ => {
                    self.cells.push(Cell::User(message.content.clone()));
                }
            }
            if let (Some(start), Some(record)) = (run_start, message.work) {
                // The last tool result belongs inside the fold. Only a final
                // assistant reply stays below it.
                let reply = message.role == "assistant" && !message.content.is_empty();
                let end = self.cells.len() - usize::from(reply);
                fold_work(&mut self.cells, start, end, record);
                run_start = None;
            }
        }
    }

    // -- transient UI actions -------------------------------------------------

    /// `Esc`: close popups first, then interrupt a running stream, then clear the composer.
    pub fn escape(&mut self) {
        if self.overlay.take().is_some() {
            return;
        }
        if self.work_nav.is_some() && !self.awaiting_approval() {
            self.work_nav = None;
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
        if let Some(round) = self.tool_round.take() {
            for call in round.calls.iter().skip(round.next) {
                let note = "interrupted by the user before this tool could run".to_string();
                self.push_tool_result(call.id.clone(), note.clone(), true);
                let saved = self.sessions.add_tool_result(call.id.clone(), note, true);
                self.report_save(saved);
            }
        }
        self.work_nav = None;
        self.finish_run();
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
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_add_signed(delta as isize);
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
        ((self.streaming || self.tool_round.is_some()) && !self.awaiting_approval())
            || self.context_preparing
            || self.models_rx.is_some()
            || self.clipboard_pending.is_some()
            || self.retry_state.is_some()
            || self.quit_primed()
    }

    pub fn quit_primed(&self) -> bool {
        self.quit_primed_at
            .is_some_and(|at| at.elapsed() < QUIT_PRIME_WINDOW)
    }

    // -- transcript cells ---------------------------------------------------------

    /// End a run once, after all started tools have recorded their outcomes.
    fn finish_run(&mut self) {
        self.streaming = false;
        self.stream_started = None;
        self.retry_state = None;
        self.agent_last_round_key = None;
        self.agent_repeat_failures = 0;
        self.agent_consecutive_failures = 0;

        let (reasoning, secs, answer) = self.take_output();
        self.push_assistant_cells(reasoning.as_deref(), secs, &answer);
        let work = self.work_run.take().filter(|run| run.tools).map(|run| {
            let record = WorkRecord {
                elapsed_ms: run.started.elapsed().as_millis() as u64,
                finished_at: unix_now(),
            };
            let end = self.cells.len() - usize::from(!answer.is_empty());
            fold_work(&mut self.cells, run.start, end, record);
            record
        });
        let saved = if reasoning.is_some() || !answer.is_empty() {
            self.sessions.add_assistant(answer, reasoning, secs, work)
        } else if let Some(record) = work {
            // No reply arrived. Keep the timing without inventing an assistant turn.
            let messages = &mut self.sessions.current_mut().messages;
            let Some(last) = messages.last_mut().filter(|m| m.role == "tool") else {
                return;
            };
            last.work = Some(record);
            self.sessions.save()
        } else {
            return;
        };
        // The previous warning may now be inside the collapsed steps.
        if work.is_some() && saved.is_err() {
            self.save_failure = None;
        }
        self.report_save(saved);
    }

    /// Start timing a run at its accepted submit. Its cells begin after the prompt.
    pub(crate) fn begin_work(&mut self) {
        self.work_run = Some(WorkRun {
            started: Instant::now(),
            start: self.cells.len(),
            tools: false,
        });
    }

    /// The run in progress has requested a tool. Only such runs get a work row.
    pub(crate) fn note_work_tools(&mut self) {
        if let Some(run) = self.work_run.as_mut() {
            run.tools = true;
        }
    }

    /// Expand or collapse one finished work row. Each row is independent.
    pub fn toggle_work(&mut self, index: usize) {
        if let Some(Cell::Work { expanded, .. }) = self.cells.get_mut(index) {
            *expanded = !*expanded;
        }
    }

    fn work_rows(&self) -> Vec<usize> {
        self.cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| matches!(cell, Cell::Work { .. }))
            .map(|(index, _)| index)
            .collect()
    }

    /// `ctrl+o`: start choosing finished work rows, or leave the mode.
    pub fn toggle_work_nav(&mut self) {
        if self.work_nav.take().is_some() {
            return;
        }
        if self.overlay.is_some() || self.awaiting_approval() {
            return;
        }
        match self.work_rows().last() {
            Some(&last) => {
                self.work_nav = Some(last);
                self.work_reveal = true;
            }
            None => self.push_notice("no finished work to browse yet".into()),
        }
    }

    /// Browsing owns the arrows and Enter, but only while no overlay or
    /// approval prompt is open. Those keep their own priority.
    pub fn work_nav_active(&self) -> bool {
        self.work_nav.is_some() && self.overlay.is_none() && !self.awaiting_approval()
    }

    /// Up (`-1`) and down (`1`) between finished work rows, stopping at the ends.
    pub fn move_work_selection(&mut self, delta: i32) {
        let Some(current) = self.work_nav else {
            return;
        };
        let rows = self.work_rows();
        if rows.is_empty() {
            self.work_nav = None;
            return;
        }
        let position = rows
            .iter()
            .position(|&index| index == current)
            .unwrap_or(rows.len() - 1);
        let next = (position as i64 + i64::from(delta)).clamp(0, rows.len() as i64 - 1);
        self.work_nav = Some(rows[next as usize]);
        self.work_reveal = true;
    }

    pub fn toggle_selected_work(&mut self) {
        if let Some(index) = self.work_nav {
            self.toggle_work(index);
            self.work_reveal = true;
        }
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
        self.cells
            .push(Cell::tool_call(&tc.name, &tc.arguments, &tc.id));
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
        format!("{} · {messages} msgs", self.context_indicator())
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
        if let Some(pending) = &self.clipboard_pending {
            pending.task.abort();
        }
    }
}

/// Put a work row in front of the `cells[start..end]` steps it summarizes.
fn fold_work(cells: &mut Vec<Cell>, start: usize, end: usize, record: WorkRecord) {
    if start <= end && end <= cells.len() {
        cells.insert(
            start,
            Cell::Work {
                record,
                expanded: false,
                children: end - start,
            },
        );
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
impl App {
    async fn set_stream_result(&mut self, result: Result<CompletedTurn>) {
        if let Some(task) = self.stream_task.take() {
            task.abort();
        }
        let task = tokio::spawn(std::future::ready(result));
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        self.stream_task = Some(task);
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
            Ok(CompletedTurn::default())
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
        assert!(matches!(
            app.cells.as_slice(),
            [Cell::Reasoning(text, Some(_))] if text == "saved reasoning"
        ));

        let (next_tx, next_rx) = tokio::sync::mpsc::channel(1);
        next_tx
            .try_send(StreamEvent::Delta("next answer".into()))
            .unwrap();
        drop(next_tx);
        app.set_stream_result(Ok(CompletedTurn::default())).await;
        app.streaming = true;
        app.tokens = Some(next_rx);
        app.receive_token().await;
        assert_eq!(app.cells.len(), 2);
        assert_eq!(app.cells[1], Cell::Assistant("next answer".into()));
    }

    #[test]
    fn a_saved_work_run_rebuilds_its_steps_under_one_row_and_plain_runs_stay_plain() {
        use crate::session::manager::{ToolCallRecord, WorkRecord};
        let mut app = test_app();
        let record = WorkRecord {
            elapsed_ms: 65_000,
            finished_at: 1_766_654_640,
        };
        app.sessions.add_message("user", "first").unwrap();
        app.sessions
            .add_assistant_with_tools(
                String::new(),
                None,
                None,
                vec![ToolCallRecord {
                    id: "c1".into(),
                    name: "list_files".into(),
                    arguments: "{}".into(),
                    signature: None,
                }],
                "openai",
                "m",
            )
            .unwrap();
        app.sessions.add_tool_result("c1", "a.txt", false).unwrap();
        app.sessions
            .add_assistant("answer".into(), None, None, Some(record))
            .unwrap();
        app.sessions.add_message("user", "second").unwrap();
        app.sessions
            .add_assistant("plain".into(), None, None, None)
            .unwrap();
        app.rebuild_cells();
        assert!(
            matches!(
                app.cells.as_slice(),
                [
                    Cell::User(first),
                    Cell::Work { record: saved, expanded: false, children: 2 },
                    Cell::ToolCall { .. },
                    Cell::ToolResult { .. },
                    Cell::Assistant(answer),
                    Cell::User(second),
                    Cell::Assistant(plain),
                ] if first == "first"
                    && *saved == record
                    && answer == "answer"
                    && second == "second"
                    && plain == "plain"
            ),
            "{:?}",
            app.cells
        );
    }

    #[test]
    fn work_browsing_moves_between_rows_and_escape_leaves_the_draft_and_the_stream_alone() {
        use crate::session::manager::WorkRecord;
        let record = WorkRecord {
            elapsed_ms: 1_000,
            finished_at: 0,
        };
        let mut app = test_app();
        app.cells = vec![
            Cell::User("a".into()),
            Cell::Work { record, expanded: false, children: 0 },
            Cell::Assistant("x".into()),
            Cell::Work { record, expanded: false, children: 0 },
            Cell::Assistant("y".into()),
        ];
        app.composer = "draft".into();
        app.streaming = true;
        app.toggle_work_nav();
        assert_eq!(app.work_nav, Some(3));
        app.move_work_selection(-1);
        assert_eq!(app.work_nav, Some(1));
        app.move_work_selection(-1);
        assert_eq!(app.work_nav, Some(1), "stops at the oldest row");
        app.move_work_selection(1);
        app.toggle_selected_work();
        assert!(matches!(app.cells[3], Cell::Work { expanded: true, .. }));
        assert!(matches!(app.cells[1], Cell::Work { expanded: false, .. }));
        app.overlay = Some(Overlay::Shortcuts);
        assert!(!app.work_nav_active());
        app.escape();
        assert!(app.overlay.is_none() && app.work_nav.is_some());
        app.escape();
        assert_eq!(app.work_nav, None);
        assert!(app.streaming, "esc leaves browsing before it can interrupt");
        assert_eq!(app.composer, "draft");
    }

    #[test]
    fn ctrl_o_without_finished_work_only_says_so() {
        let mut app = test_app();
        app.toggle_work_nav();
        assert_eq!(app.work_nav, None);
        assert!(matches!(
            app.cells.last(),
            Some(Cell::Notice(text)) if text.contains("no finished work")
        ));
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
