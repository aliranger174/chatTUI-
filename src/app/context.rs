//! Background context preparation and content-free UI/persistence updates.
use super::App;
use crate::api::client::ApiClient;
use crate::api::types::{CompletionRequest, StreamEvent, TokenUsage};
use crate::context::{self, Budget, CompactionState, ContextInput, ContextReport, UsageAnchor};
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
    pub anchor: Option<UsageAnchor>,
    request_anchor: UsageAnchor,
    actual_model: String,
}

pub(super) struct ContextUpdate {
    identity: ContextIdentity,
    report: ContextReport,
    compaction: Option<CompactionState>,
    anchor: UsageAnchor,
}

pub(super) struct ContextJob {
    pub request: CompletionRequest,
    pub source: ContextInput,
    pub budget: Budget,
    pub anchor: Option<UsageAnchor>,
    pub focus: Option<String>,
    pub identity: ContextIdentity,
}

impl ContextJob {
    pub(super) async fn run(
        self,
        client: ApiClient,
        updates: Sender<ContextUpdate>,
        events: Sender<StreamEvent>,
    ) -> Result<()> {
        let Self {
            mut request,
            mut source,
            budget,
            anchor,
            focus,
            identity,
        } = self;
        let prepared = context::prepare(
            &client,
            &request,
            &source,
            budget,
            anchor.as_ref(),
            focus.as_deref(),
        )
        .await?;
        if let Some(state) = &prepared.compaction {
            source.advance(state);
        }
        let request_anchor =
            UsageAnchor::new(TokenUsage::default(), &prepared.messages, &request.tools);
        updates
            .send(ContextUpdate {
                identity: identity.clone(),
                report: prepared.report,
                compaction: prepared.compaction,
                anchor: request_anchor,
            })
            .await?;
        request.messages = prepared.messages;
        if focus.is_some() {
            return Ok(());
        }
        match client.stream_request(request.clone(), events.clone()).await {
            Err(error)
                if error
                    .downcast_ref::<crate::api::error::ContextLimitError>()
                    .is_some() =>
            {
                let _ = events
                    .send(StreamEvent::Notice(
                        "context limit reported; compacting and retrying once".into(),
                    ))
                    .await;
                // A typed context error is emitted only before answer/tool output.
                let prepared =
                    context::prepare(&client, &request, &source, budget, None, Some("")).await?;
                let request_anchor =
                    UsageAnchor::new(TokenUsage::default(), &prepared.messages, &request.tools);
                updates
                    .send(ContextUpdate {
                        identity,
                        report: prepared.report,
                        compaction: prepared.compaction,
                        anchor: request_anchor,
                    })
                    .await?;
                request.messages = prepared.messages;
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
                    // The override applies to the selected model and its fallbacks.
                    if let Ok(budget) = Budget::resolve(
                        &self.config.provider,
                        &view.actual_model,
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
                        self.push_notice(format!("omitted {} old tool-result bodies from API context; saved history retained", update.report.pruned));
                    }
                    if update.report.fallback {
                        self.push_notice("context summary unavailable; using a bounded recent-history request; prior summary and saved history retained".into());
                    }
                    self.context_view = Some(ContextView {
                        identity: update.identity,
                        report: update.report,
                        anchor: None,
                        request_anchor: update.anchor,
                        actual_model: self.config.model.clone(),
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

    pub(super) fn record_context_model(&mut self, model: String) {
        let identity = ContextIdentity::new(self);
        if let Some(view) = self
            .context_view
            .as_mut()
            .filter(|view| view.identity == identity)
        {
            if let Ok(budget) = Budget::resolve(
                &self.config.provider,
                &model,
                &self.config.context,
                self.config.context_window,
            ) {
                view.report.budget = budget;
            }
            view.actual_model = model;
        }
    }

    pub(super) fn record_context_usage(&mut self, usage: TokenUsage) {
        let identity = ContextIdentity::new(self);
        if let Some(view) = self
            .context_view
            .as_mut()
            .filter(|view| view.identity == identity)
        {
            view.request_anchor.usage = usage;
            view.anchor =
                (view.actual_model == view.identity.model).then(|| view.request_anchor.clone());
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
        } else if view.is_some_and(|view| view.report.fallback) {
            " · recent fallback"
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
                is_error: false,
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
        let request_anchor = UsageAnchor::new(TokenUsage::default(), &source.messages, &[]);
        app.context_view = Some(ContextView {
            identity: ContextIdentity::new(&app),
            report: ContextReport {
                budget: fixtures::budget(),
                input_tokens: 16384,
                reported: true,
                pruned: 0,
                kept: source.messages.len(),
                compacted: false,
                fallback: false,
                summary_usage: None,
                summary_ms: 0,
            },
            anchor: Some(request_anchor.clone()),
            request_anchor,
            actual_model: app.config.model.clone(),
        });
        app.set_composer_text("/context 65536".into());
        app.submit();
        let indicator = app.context_indicator();
        assert!(indicator.contains("16384 reported/65536"));
        assert!(indicator.contains("25%"));
        assert!(app.context_view.as_ref().unwrap().anchor.is_some());
        assert!(!indicator.contains("assumed"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn fallback_usage_uses_its_actual_budget_and_does_not_anchor_a_different_model() {
        let source = fixtures::long_chat();
        let mut app = app_with_source(&source);
        let (client, _) = fixtures::client(false, 0);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, _events) = tokio::sync::mpsc::channel(8);
        ContextJob {
            request: fixtures::request(&source),
            source,
            budget: fixtures::budget(),
            anchor: None,
            focus: Some("".into()),
            identity: ContextIdentity::new(&app),
        }
        .run(client, update_tx, event_tx)
        .await
        .unwrap();
        app.context_updates = Some(update_rx);
        app.receive_context_updates();
        app.config
            .context
            .model_windows
            .insert(format!("{}/other-model", app.config.provider), 50000);
        app.record_context_model("other-model".into());
        app.record_context_usage(TokenUsage {
            prompt_tokens: 1234,
            completion_tokens: 20,
        });
        let view = app.context_view.as_ref().unwrap();
        assert!(view.anchor.is_none());
        assert_eq!(view.report.budget.limit, 50000);
        assert!(app.context_indicator().contains("1234 reported/50000"));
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
        ContextJob {
            request: fixtures::request(&source),
            source,
            budget: fixtures::budget(),
            anchor: None,
            focus: None,
            identity: ContextIdentity::new(&app),
        }
        .run(client, update_tx, event_tx)
        .await
        .unwrap();
        app.context_updates = Some(update_rx);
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
        assert!(app.context_view.as_ref().unwrap().anchor.is_some());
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
        ContextJob {
            request: fixtures::request(&source),
            source,
            budget: fixtures::budget(),
            anchor: None,
            focus: Some("preserve errors".into()),
            identity: ContextIdentity::new(&app),
        }
        .run(client, update_tx, event_tx)
        .await
        .unwrap();
        app.context_updates = Some(update_rx);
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
                anchor: None,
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
    async fn failed_context_summary_leaves_saved_state_untouched_and_reports_the_recent_fallback() {
        let source = fixtures::long_chat();
        let mut app = app_with_source(&source);
        let original_len = app.sessions.current().messages.len();
        let (client, _) = fixtures::client(true, 0);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(8);
        ContextJob {
            request: fixtures::request(&source),
            source,
            budget: fixtures::budget(),
            anchor: None,
            focus: None,
            identity: ContextIdentity::new(&app),
        }
        .run(client, update_tx, event_tx)
        .await
        .unwrap();
        app.context_updates = Some(update_rx);
        app.tokens = Some(event_rx);
        app.streaming = true;
        app.receive_token().await;
        assert!(app.sessions.current().compaction.is_none());
        assert_eq!(app.sessions.current().messages.len(), original_len + 1);
        assert!(app.context_indicator().contains("recent fallback"));
        assert!(app.cells.iter().any(
            |cell| matches!(cell, Cell::Notice(text) if text.contains("bounded recent-history"))
        ));
        assert!(!app.cells.iter().any(
            |cell| matches!(cell, Cell::Assistant(text) if text.contains("partial, unusable"))
        ));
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
                anchor: None,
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
            ) -> Pin<Box<dyn Future<Output = Result<(), Failure>> + Send + '_>> {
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
            let _ = ContextJob {
                request,
                source,
                budget: fixtures::budget(),
                anchor: None,
                focus: None,
                identity,
            }
            .run(client, update_tx, event_tx)
            .await;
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
