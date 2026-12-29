//! Background context preparation and content-free UI/persistence updates.
use super::App;
use crate::api::client::ApiClient;
use crate::api::types::{CompletedTurn, CompletionRequest, StreamEvent, TokenUsage};
use crate::context::{self, Budget, CompactionState, ContextInput, ContextReport};
use anyhow::Result;
use tokio::sync::mpsc::{error::TryRecvError, Receiver, Sender};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ContextIdentity {
    session: u64,
    provider: String,
    model: String,
    endpoint: String,
}

impl ContextIdentity {
    pub(super) fn new(app: &App) -> Self {
        Self {
            session: app.sessions.current().id,
            provider: app.config.provider.clone(),
            model: app.config.model.clone(),
            endpoint: app.config.base_url.clone(),
        }
    }
}

pub(super) struct ContextView {
    pub identity: ContextIdentity,
    pub report: ContextReport,
}

pub(super) struct ContextUpdate {
    identity: ContextIdentity,
    report: ContextReport,
    compaction: Option<CompactionState>,
}

pub(super) struct ContextJob {
    pub request: CompletionRequest,
    pub source: ContextInput,
    pub budget: Budget,
    pub focus: Option<String>,
    pub identity: ContextIdentity,
}

impl ContextJob {
    pub(super) async fn run(
        self,
        client: ApiClient,
        updates: Sender<ContextUpdate>,
        events: Sender<StreamEvent>,
    ) -> Result<CompletedTurn> {
        let Self {
            mut request,
            source,
            budget,
            focus,
            identity,
        } = self;
        let prepared =
            context::prepare(&client, &request, &source, budget, focus.as_deref()).await?;
        let mut report = prepared.report;
        updates
            .send(ContextUpdate {
                identity: identity.clone(),
                report: report.clone(),
                compaction: prepared.compaction,
            })
            .await?;
        request.messages = prepared.messages;
        if focus.is_some() {
            return Ok(CompletedTurn::default());
        }
        match client.stream_request(request.clone(), events.clone()).await {
            Err(error)
                if error
                    .downcast_ref::<crate::api::error::ContextLimitError>()
                    .is_some() =>
            {
                let _ = events
                    .send(StreamEvent::Notice(
                        "context limit reported — reducing input and retrying once".into(),
                    ))
                    .await;
                // The provider can have less room than estimated, even on the
                // first tool round when there is no older task to summarize.
                let omitted = context::prune_writes(&mut request.messages, report.input_tokens);
                let compaction = if omitted > 0 {
                    report.pruned += omitted;
                    report.input_tokens = context::estimate(&request.messages, &request.tools);
                    None
                } else {
                    let prepared =
                        context::prepare(&client, &request, &source, budget, Some("")).await?;
                    request.messages = prepared.messages;
                    report = prepared.report;
                    prepared.compaction
                };
                updates
                    .send(ContextUpdate {
                        identity,
                        report,
                        compaction,
                    })
                    .await?;
                client.stream_request(request, events).await
            }
            result => result,
        }
    }
}

impl App {
    pub(super) fn configure_context(&mut self, argument: &str) {
        if argument.is_empty() {
            self.push_notice(format!(
                "{} · /context <tokens> to set and save the window",
                self.context_indicator()
            ));
            return;
        }
        let window = match argument.parse::<usize>() {
            Ok(window) => window,
            Err(_) => {
                self.push_error("use /context <tokens> with a positive whole number".into());
                return;
            }
        };
        match self.config.set_context_window(window) {
            Ok(path) => {
                if let Some(view) = &mut self.context_view {
                    if let Ok(budget) = Budget::resolve(
                        &self.config.provider,
                        &self.config.model,
                        &self.config.context,
                        Some(window),
                    ) {
                        view.report.budget = budget;
                    }
                }
                self.push_notice(format!(
                    "context window set to {window} tokens; saved context_window in {}",
                    path.display()
                ));
            }
            Err(error) => self.push_error(format!("saving context window: {error:#}")),
        }
    }

    pub(super) fn receive_context_updates(&mut self) {
        let Some(mut rx): Option<Receiver<ContextUpdate>> = self.context_updates.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(update) => {
                    if update.identity != ContextIdentity::new(self) {
                        continue;
                    }
                    if let Some(state) = update.compaction {
                        let previous = self.sessions.current_mut().compaction.replace(state);
                        let saved = self.sessions.save();
                        if saved.is_err() {
                            self.sessions.current_mut().compaction = previous;
                        }
                        self.report_save(saved);
                        let cost = update
                            .report
                            .summary_usage
                            .map(|usage| {
                                format!(
                                    "{} input/{} output tokens",
                                    usage.prompt_tokens, usage.completion_tokens
                                )
                            })
                            .unwrap_or_else(|| "usage unavailable".into());
                        self.push_notice(format!("context compacted: {} request messages, ~{} input tokens; summary {cost}, {}ms",
                            update.report.kept, update.report.input_tokens, update.report.summary_ms));
                    }
                    if update.report.pruned > 0 {
                        self.push_notice(format!("omitted {} tool results or file bodies from API context; saved history retained", update.report.pruned));
                    }
                    self.context_view = Some(ContextView {
                        identity: update.identity,
                        report: update.report,
                    });
                    self.context_preparing = false;
                }
                Err(TryRecvError::Empty) => {
                    self.context_updates = Some(rx);
                    break;
                }
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    pub(super) fn record_context_usage(&mut self, usage: TokenUsage) {
        let identity = ContextIdentity::new(self);
        if let Some(view) = self
            .context_view
            .as_mut()
            .filter(|view| view.identity == identity)
        {
            // Shown in the footer; the next request is still budgeted from
            // its own estimate.
            view.report.input_tokens = usage.prompt_tokens as usize;
            view.report.reported = true;
        }
    }

    pub(super) fn context_indicator(&self) -> String {
        let budget = match Budget::resolve(
            &self.config.provider,
            &self.config.model,
            &self.config.context,
            self.config.context_window,
        ) {
            Ok(budget) => budget,
            Err(_) => return "ctx invalid budget".into(),
        };
        let view = self
            .context_view
            .as_ref()
            .filter(|view| view.identity == ContextIdentity::new(self));
        let usage = match view {
            Some(view) if view.report.reported => format!("{} reported", view.report.input_tokens),
            Some(view) => format!("~{}", view.report.input_tokens),
            None if self.sessions.current().messages.is_empty() => "~0".into(),
            None => "—".into(),
        };
        let budget = view.map_or(budget, |view| view.report.budget);
        let assumed = if budget.assumed { " assumed" } else { "" };
        let status = if self.context_preparing {
            " · preparing"
        } else if self.sessions.current().compaction.is_some()
            || view.is_some_and(|view| view.report.compacted)
        {
            " · compacted"
        } else if view.is_some_and(|view| view.report.pruned > 0) {
            " · pruned"
        } else {
            ""
        };
        let percent = view
            .map(|view| {
                format!(
                    " {}%",
                    view.report.input_tokens.saturating_mul(100) / view.report.budget.limit
                )
            })
            .unwrap_or_default();
        format!("ctx {usage}/{}{assumed}{percent}{status}", budget.limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::Role;
    use crate::app::Cell;
    use crate::config::Config;
    use crate::context::fixtures;
    use crate::session::manager::{Message as SavedMessage, SessionManager};

    fn app_with_source(source: &ContextInput) -> App {
        let mut config: Config = serde_json::from_str("{}").unwrap();
        config.model = "fixture-model".into();
        let mut app = App::new(config, SessionManager::for_tests());
        app.sessions.current_mut().messages = source
            .messages
            .iter()
            .map(|m| SavedMessage {
                role: match m.role {
                    Role::System => "system",
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                }
                .into(),
                content: m.content.clone(),
                tool_call_id: m.tool_call_id.clone(),
                tool_calls: None,
                replay_scope: None,
                is_error: false,
                reasoning: None,
                reasoning_secs: None,
                work: None,
            })
            .collect();
        app.rebuild_cells();
        app
    }

    #[test]
    fn changing_context_window_updates_existing_reported_usage_immediately() {
        let source = fixtures::long_chat();
        let mut app = app_with_source(&source);
        let root =
            std::env::temp_dir().join(format!("chat-tui-context-report-{}", std::process::id()));
        app.config.config_path = Some(root.join("config.json"));
        app.context_view = Some(ContextView {
            identity: ContextIdentity::new(&app),
            report: ContextReport {
                budget: fixtures::budget(),
                input_tokens: 16384,
                reported: true,
                pruned: 0,
                kept: source.messages.len(),
                compacted: false,
                summary_usage: None,
                summary_ms: 0,
            },
        });
        app.set_composer_text("/context 65536".into());
        app.submit();
        let indicator = app.context_indicator();
        assert!(indicator.contains("16384 reported/65536"));
        assert!(indicator.contains("25%"));
        assert!(!indicator.contains("assumed"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn context_updates_persist_notes_but_keep_all_original_messages_and_render_reported_usage(
    ) {
        let source = fixtures::long_chat();
        let mut app = app_with_source(&source);
        let before = serde_json::to_value(&app.sessions.current().messages).unwrap();
        let (client, captures) = fixtures::client(false, 0);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(8);
        let turn = ContextJob {
            request: fixtures::request(&source),
            source,
            budget: fixtures::budget(),
            focus: None,
            identity: ContextIdentity::new(&app),
        }
        .run(client, update_tx, event_tx)
        .await
        .unwrap();
        app.context_updates = Some(update_rx);
        app.set_stream_result(Ok(turn)).await;
        app.tokens = Some(event_rx);
        app.streaming = true;
        app.context_preparing = true;
        app.receive_token().await;
        assert!(app.sessions.current().compaction.is_some());
        let saved = &app.sessions.current().messages;
        assert_eq!(
            serde_json::to_value(&saved[..saved.len() - 1]).unwrap(),
            before
        );
        assert_eq!(saved.last().unwrap().content, "fixture answer");
        assert!(app.context_indicator().contains("reported"));
        assert!(app.context_indicator().contains("compacted"));
        assert!(!app.streaming);
        assert!(!app.context_preparing);
        assert_eq!(captures.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn manual_context_compaction_sends_no_chat_request_or_summary_text_to_the_transcript() {
        let source = fixtures::long_chat();
        let mut app = app_with_source(&source);
        let before = serde_json::to_value(&app.sessions.current().messages).unwrap();
        let (client, captures) = fixtures::client(false, 0);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(8);
        let turn = ContextJob {
            request: fixtures::request(&source),
            source,
            budget: fixtures::budget(),
            focus: Some("preserve errors".into()),
            identity: ContextIdentity::new(&app),
        }
        .run(client, update_tx, event_tx)
        .await
        .unwrap();
        app.context_updates = Some(update_rx);
        app.set_stream_result(Ok(turn)).await;
        app.tokens = Some(event_rx);
        app.streaming = true;
        app.receive_token().await;
        assert_eq!(
            serde_json::to_value(&app.sessions.current().messages).unwrap(),
            before
        );
        assert!(app.sessions.current().compaction.is_some());
        assert!(app.context_indicator().contains("~"));
        assert!(!app.context_indicator().contains("reported"));
        assert_eq!(captures.lock().unwrap().len(), 1);
        assert!(!app.cells.iter().any(
            |cell| matches!(cell, Cell::Assistant(text) if text.contains("Reference summary:"))
        ));
    }

    #[tokio::test]
    async fn provider_overflow_after_one_write_retries_with_the_result_and_no_file_body() {
        use crate::api::types::{Message, ToolCall};
        let args = serde_json::json!({"path":"a", "content":"a".repeat(32_000)});
        let source = ContextInput {
            messages: vec![
                Message::new(Role::User, "write a file"),
                Message::new(Role::Assistant, "").with_tool_calls(vec![ToolCall::new(
                    "w",
                    "write_file",
                    args.to_string(),
                )]),
                Message::tool_result("w", "wrote a (+1)"),
            ],
            boundaries: vec![(0, 0), (1, 1)],
            previous: None,
        };
        let app = app_with_source(&source);
        let (client, captures) = fixtures::client(false, 1);
        let (update_tx, mut updates) = tokio::sync::mpsc::channel(4);
        let (event_tx, _events) = tokio::sync::mpsc::channel(8);
        ContextJob {
            request: fixtures::request(&source),
            source,
            budget: fixtures::budget(),
            focus: None,
            identity: ContextIdentity::new(&app),
        }
        .run(client, update_tx, event_tx)
        .await
        .unwrap();
        let calls = captures.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let first = &calls[0].messages;
        let retry = &calls[1].messages;
        assert_eq!(
            first[1].tool_calls.as_ref().unwrap()[0].arguments,
            args.to_string()
        );
        assert_eq!(retry[0], first[0]);
        assert_eq!(retry[2..], first[2..]);
        let call = &retry[1].tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.id, "w");
        assert!(call.arguments.contains("32000 bytes"));
        assert_eq!(updates.try_recv().unwrap().report.pruned, 0);
        let update = updates.try_recv().unwrap();
        assert_eq!(update.report.pruned, 1);
        assert!(update.compaction.is_none());
        assert_eq!(update.report.input_tokens, context::estimate(retry, &[]));
    }

    #[tokio::test]
    async fn context_overflow_compacts_and_retries_only_once() {
        for overflows in [1, 2] {
            let source = fixtures::long_chat();
            let app = app_with_source(&source);
            let (client, captures) = fixtures::client(false, overflows);
            let (update_tx, _updates) = tokio::sync::mpsc::channel(4);
            let (event_tx, _events) = tokio::sync::mpsc::channel(8);
            let result = ContextJob {
                request: fixtures::request(&source),
                source,
                budget: fixtures::budget(),
                    focus: None,
                identity: ContextIdentity::new(&app),
            }
            .run(client, update_tx, event_tx)
            .await;
            assert_eq!(result.is_ok(), overflows == 1);
            let calls = captures.lock().unwrap();
            assert_eq!(
                calls
                    .iter()
                    .filter(|r| r.max_output_tokens == context::SUMMARY_OUTPUT as u64)
                    .count(),
                2
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|r| r.max_output_tokens != context::SUMMARY_OUTPUT as u64)
                    .count(),
                2
            );
        }
    }

    #[tokio::test]
    async fn a_failed_context_summary_ends_the_request_and_leaves_saved_state_untouched() {
        let source = fixtures::long_chat();
        let mut app = app_with_source(&source);
        let original_len = app.sessions.current().messages.len();
        let (client, captures) = fixtures::client(true, 0);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, _events) = tokio::sync::mpsc::channel(8);
        let result = ContextJob {
            request: fixtures::request(&source),
            source,
            budget: fixtures::budget(),
            focus: None,
            identity: ContextIdentity::new(&app),
        }
        .run(client, update_tx, event_tx)
        .await;
        assert!(result.unwrap_err().to_string().contains("context summary failed"));
        // Only the failed summary call was made; no chat request followed.
        assert_eq!(captures.lock().unwrap().len(), 1);
        app.context_updates = Some(update_rx);
        app.receive_context_updates();
        assert!(app.sessions.current().compaction.is_none());
        assert_eq!(app.sessions.current().messages.len(), original_len);
    }

    #[tokio::test]
    async fn queued_context_update_cannot_overwrite_another_session_or_provider() {
        for switch_session in [true, false] {
            let source = fixtures::long_chat();
            let mut app = app_with_source(&source);
            let (client, _) = fixtures::client(false, 0);
            let (update_tx, update_rx) = tokio::sync::mpsc::channel(4);
            let (event_tx, _events) = tokio::sync::mpsc::channel(8);
            ContextJob {
                request: fixtures::request(&source),
                source,
                budget: fixtures::budget(),
                    focus: Some("".into()),
                identity: ContextIdentity::new(&app),
            }
            .run(client, update_tx, event_tx)
            .await
            .unwrap();
            app.context_updates = Some(update_rx);
            if switch_session {
                app.sessions.new_session().unwrap();
            } else {
                app.config.provider = "different-provider".into();
            }
            app.receive_context_updates();
            assert!(app.sessions.current().compaction.is_none());
            assert!(app.context_view.is_none());
        }
    }

    #[tokio::test]
    async fn escape_aborts_inflight_context_summarization_without_committing_a_partial_summary() {
        use crate::api::providers::ChatBackend;
        use crate::api::types::Failure;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        struct Gate {
            started: Arc<tokio::sync::Notify>,
            dropped: Arc<AtomicBool>,
        }
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        impl ChatBackend for Gate {
            fn list_models(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + '_>> {
                unreachable!()
            }
            fn stream_completion(
                &self,
                _request: &CompletionRequest,
                _tx: Sender<StreamEvent>,
            ) -> Pin<Box<dyn Future<Output = Result<CompletedTurn, Failure>> + Send + '_>>
            {
                Box::pin(async move {
                    let _flag = DropFlag(self.dropped.clone());
                    self.started.notify_one();
                    std::future::pending().await
                })
            }
        }
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let client = ApiClient::new(Box::new(Gate {
            started: started.clone(),
            dropped: dropped.clone(),
        }));
        let source = fixtures::long_chat();
        let mut app = app_with_source(&source);
        let count = app.sessions.current().messages.len();
        let identity = ContextIdentity::new(&app);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(8);
        let request = fixtures::request(&source);
        app.stream_task = Some(tokio::spawn(async move {
            ContextJob {
                request,
                source,
                budget: fixtures::budget(),
                    focus: None,
                identity,
            }
            .run(client, update_tx, event_tx)
            .await
        }));
        app.context_updates = Some(update_rx);
        app.tokens = Some(event_rx);
        app.streaming = true;
        app.context_preparing = true;
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        app.escape();
        tokio::task::yield_now().await;
        assert!(dropped.load(Ordering::SeqCst));
        assert!(!app.streaming);
        assert!(!app.context_preparing);
        assert!(app.context_updates.is_none());
        assert!(app.sessions.current().compaction.is_none());
        assert_eq!(app.sessions.current().messages.len(), count);
    }
}
