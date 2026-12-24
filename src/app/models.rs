//! The /model picker and explicit model selection.

use crate::app::{App, Overlay};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, error::TryRecvError};

/// How long a fetched model list stays fresh before `/model` refetches it.
const MODELS_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// The API's model list, fetched in the background for the `/model` picker.
#[derive(Debug, Default)]
pub struct ModelCatalog {
    pub ids: Vec<String>,
    pub loading: bool,
    pub error: Option<String>,
    pub fetched_at: Option<Instant>,
}

impl App {
    pub fn model_label(&self) -> &str {
        if self.config.model.trim().is_empty() {
            "/model to choose"
        } else {
            &self.config.model
        }
    }

    /// Index of the active model in the catalog, or `0` when unknown.
    fn current_model_index(&self) -> usize {
        self.models
            .ids
            .iter()
            .position(|id| *id == self.config.model)
            .unwrap_or(0)
    }

    /// Resolve a `/model <arg>` argument against the cached model list:
    /// exact (case-insensitive) first, then a unique prefix, then a unique
    /// suffix, so `acmeai/acme-model-1` and even `acme-model-1` both find
    /// `AcmeAI/acme-model-1`. Anything ambiguous or unknown comes back
    /// exactly as typed.
    pub(crate) fn lookup_model(&self, argument: &str) -> String {
        if let Some(id) = self
            .models
            .ids
            .iter()
            .find(|id| id.eq_ignore_ascii_case(argument))
        {
            return id.clone();
        }
        let lower = argument.to_ascii_lowercase();
        let starts: Vec<&String> = self
            .models
            .ids
            .iter()
            .filter(|id| id.to_ascii_lowercase().starts_with(&lower))
            .collect();
        if starts.len() == 1 {
            return starts[0].clone();
        }
        let ends: Vec<&String> = self
            .models
            .ids
            .iter()
            .filter(|id| id.to_ascii_lowercase().ends_with(&lower))
            .collect();
        if ends.len() == 1 {
            return ends[0].clone();
        }
        argument.to_string()
    }

    /// `/model` with no argument: open the picker backed by the API's model
    /// list and fetch it in the background if there is no fresh copy.
    pub fn open_models(&mut self) {
        if self.config.requires_api_key()
            && self
                .config
                .api_key
                .as_deref()
                .is_none_or(|key| key.trim().is_empty())
        {
            let env_key = self
                .config
                .find_provider(&self.config.provider)
                .map(|p| p.env_key)
                .unwrap_or_else(|| "API_KEY".to_string());
            self.push_error(format!(
                "set {env_key} in config.json or environment to list models"
            ));
            return;
        }
        let selected = self.current_model_index();
        self.overlay = Some(Overlay::Models { selected });
        self.ensure_models();
    }

    /// Fetch the model list unless a fetch is running or the cache is fresh.
    fn ensure_models(&mut self) {
        if self.models_rx.is_some() || self.models.loading {
            return;
        }
        if self
            .models
            .fetched_at
            .is_some_and(|at| at.elapsed() < MODELS_CACHE_TTL)
        {
            return;
        }
        self.request_models();
    }

    /// Force a re-fetch (`r` inside the picker).
    pub fn refresh_models(&mut self) {
        if self.models_rx.is_some() {
            return;
        }
        self.request_models();
    }

    fn request_models(&mut self) {
        if self.config.requires_api_key() && self.config.api_key.is_none() {
            self.models.loading = false;
            self.models.error = Some("no API key configured".into());
            return;
        }
        let client = self.config.api_client();
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let _ = tx.send(client.list_models().await).await;
        });
        self.models_rx = Some(rx);
        self.models.loading = true;
        self.models.error = None;
    }

    /// Drain the background model-list fetch, if one finished.
    pub fn receive_models(&mut self) {
        if self.models_rx.is_none() {
            return;
        }
        let mut rx = self.models_rx.take().expect("checked above");
        match rx.try_recv() {
            Ok(Ok(ids)) => {
                self.models.ids = ids;
                self.models.loading = false;
                self.models.error = None;
                self.models.fetched_at = Some(Instant::now());
                // The fetch sends exactly one message and then closes the
                // channel: drop the receiver with it, so a later poll
                // can't mistake that close for a failed fetch.
                self.retarget_models_overlay();
            }
            Ok(Err(error)) => {
                self.models.loading = false;
                self.models.error = Some(error.to_string());
            }
            Err(TryRecvError::Empty) => {
                // Still in flight; poll again next frame.
                self.models_rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                // Only reachable when the task ended without sending a
                // result at all (it always sends one), so this is a real
                // failure and not the normal end of a completed fetch.
                self.models.loading = false;
                self.models.error = Some("model list fetch ended unexpectedly".into());
            }
        }
    }

    /// Point the picker's selection at the active model when fresh data lands.
    fn retarget_models_overlay(&mut self) {
        if !matches!(self.overlay, Some(Overlay::Models { .. })) {
            return;
        }
        let index = self.current_model_index();
        if let Some(Overlay::Models { selected }) = &mut self.overlay {
            *selected = index;
        }
    }

    pub(super) fn choose_model(&mut self, model: &str) {
        if let Err(error) = self.config.select_model(model) {
            self.push_error(format!(
                "using {model} for this session, unable to save the choice — {error:#}"
            ));
        } else if !self.models.ids.is_empty() && !self.models.ids.iter().any(|id| id == model) {
            self.push_notice(format!(
                "model set to {model} — not in the API's model list"
            ));
        } else {
            self.push_notice(format!("model set to {model}"));
        }
    }

    pub fn move_model_selection(&mut self, delta: i32) {
        let len = self.models.ids.len();
        if len == 0 {
            return;
        }
        if let Some(Overlay::Models { selected }) = &mut self.overlay {
            *selected = (*selected as i32 + delta).rem_euclid(len as i32) as usize;
        }
    }

    /// `Enter` in the picker: make the highlighted model the active one.
    pub fn apply_selected_model(&mut self) {
        let Some(Overlay::Models { selected }) = self.overlay else {
            return;
        };
        let Some(id) = self.models.ids.get(selected).cloned() else {
            self.overlay = None;
            return;
        };
        if id != self.config.model {
            self.choose_model(&id);
        }
        self.overlay = None;
    }
}

#[cfg(test)]
mod tests {
    use crate::app::{App, Cell, Overlay};
    use crate::config::Config;
    use crate::session::manager::SessionManager;

    fn test_app() -> App {
        App::new(Config::default(), SessionManager::for_tests())
    }

    #[test]
    fn no_model_keeps_the_draft_until_the_user_selects_one() {
        let config: Config = serde_json::from_str(
            r#"{
            "provider":"local",
            "custom_providers":[{"id":"local","base_url":"http://127.0.0.1:9","protocol":"ollama"}]
        }"#,
        )
        .unwrap();
        let mut app = App::new(config, SessionManager::for_tests());
        assert!(app.models_rx.is_none());
        assert!(app.model_label().contains("/model"));
        app.set_composer_text("keep my message".into());
        app.models.ids = vec!["a/1".into(), "free/b".into()];
        app.models.fetched_at = Some(std::time::Instant::now());
        app.submit();
        assert!(app.config.model.is_empty());
        assert_eq!(app.composer, "keep my message");
        assert!(app.sessions.current().messages.is_empty());
        assert!(matches!(app.overlay, Some(Overlay::Models { selected: 0 })));
        app.move_model_selection(1);
        app.apply_selected_model();
        assert_eq!(app.config.model, "free/b");
        assert_eq!(app.model_label(), "free/b");
        assert_eq!(app.composer, "keep my message");
        assert!(!app.streaming);
    }

    #[test]
    fn manual_entry_works_when_both_model_listing_and_saving_fail() {
        let config: Config = serde_json::from_str(
            r#"{
            "provider":"fixture_model",
            "custom_providers":[{"id":"fixture_model","base_url":"http://127.0.0.1:9/v1"}]
        }"#,
        )
        .unwrap();
        let mut app = App::new(config, SessionManager::for_tests());
        let path = std::env::temp_dir().join(format!("chat-tui-model-{}.json", std::process::id()));
        std::fs::write(&path, "{broken").unwrap();
        app.config.config_path = Some(path.clone());
        app.models.error = Some("HTTP 404".into());
        app.set_composer_text("/model my-choice".into());
        app.submit();
        assert_eq!(app.config.model, "my-choice");
        assert!(
            matches!(app.cells.last(), Some(Cell::Error(text)) if text.contains("unable to save"))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn model_picker_needs_an_api_key() {
        let mut app = test_app();
        app.config.api_key = None;
        app.open_models();
        assert!(app.overlay.is_none());
        assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
    }

    #[tokio::test]
    async fn model_picker_opens_and_retargets_when_models_arrive() {
        let mut app = test_app();
        app.config.model = "b/2".into();
        app.config.api_key = Some("key".into());
        // Keep the background fetch away from the network.
        app.config.base_url = "http://127.0.0.1:9".into();
        app.open_models();
        assert!(matches!(app.overlay, Some(Overlay::Models { selected: 0 })));
        assert!(app.models.loading);

        // Simulate the background fetch completing (list_models already
        // sorted the ids).
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(Ok(vec!["a/1".into(), "b/2".into(), "c/3".into()]))
            .await
            .unwrap();
        drop(tx);
        app.models_rx = Some(rx);
        app.receive_models();
        assert_eq!(app.models.ids, vec!["a/1", "b/2", "c/3"]);
        assert!(!app.models.loading);
        assert!(app.models.error.is_none());
        // The selection jumped to the active model, `b/2`.
        assert!(matches!(app.overlay, Some(Overlay::Models { selected: 1 })));

        // A later poll sees the fetch's closed channel. It must NOT be read
        // as a failure and wipe the freshly loaded list.
        app.receive_models();
        assert!(app.models.error.is_none());
        assert_eq!(app.models.ids, vec!["a/1", "b/2", "c/3"]);
        assert!(!app.models.loading);
    }

    #[tokio::test]
    async fn model_picker_reports_a_failed_fetch() {
        let mut app = test_app();
        app.config.api_key = Some("key".into());
        app.config.base_url = "http://127.0.0.1:9".into();
        app.open_models();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(Err(anyhow::anyhow!("HTTP 401"))).await.unwrap();
        drop(tx);
        app.models_rx = Some(rx);
        app.receive_models();
        assert!(!app.models.loading);
        assert_eq!(app.models.error.as_deref(), Some("HTTP 401"));
        // A later poll over the closed channel keeps the original error.
        app.receive_models();
        assert_eq!(app.models.error.as_deref(), Some("HTTP 401"));
    }

    #[tokio::test]
    async fn model_picker_selection_wraps_and_applies() {
        let mut app = test_app();
        app.config.api_key = Some("key".into());
        app.config.base_url = "http://127.0.0.1:9".into();
        app.models.ids = vec!["a/1".into(), "b/2".into(), "c/3".into()];
        app.overlay = Some(Overlay::Models { selected: 2 });
        app.move_model_selection(1); // wraps to the top
        assert!(matches!(app.overlay, Some(Overlay::Models { selected: 0 })));
        app.apply_selected_model();
        assert_eq!(app.config.model, "a/1");
        assert!(app.overlay.is_none());
        assert!(matches!(app.cells.last(), Some(Cell::Notice(_))));

        // Re-applying the already-active model stays quiet.
        let notices = app.cells.len();
        app.open_models();
        assert!(matches!(app.overlay, Some(Overlay::Models { selected: 0 })));
        app.apply_selected_model();
        assert_eq!(app.cells.len(), notices);
        assert_eq!(app.config.model, "a/1");
    }

    #[test]
    fn model_lookup_resolves_exact_prefix_and_suffix() {
        let mut app = test_app();
        app.models.ids = vec![
            "AcmeAI/acme-model-1".into(),
            "AcmeAI/acme-model-2".into(),
            "OtherOrg/other-model".into(),
        ];
        assert_eq!(
            app.lookup_model("otherorg/other-model"),
            "OtherOrg/other-model"
        );
        assert_eq!(
            app.lookup_model("acmeai/acme-model-1"),
            "AcmeAI/acme-model-1"
        );
        // Unique suffix shorthand.
        assert_eq!(app.lookup_model("acme-model-2"), "AcmeAI/acme-model-2");
        // Ambiguous prefixes/suffixes stay untouched.
        assert_eq!(app.lookup_model("acme"), "acme");
        assert_eq!(app.lookup_model("nonexistent"), "nonexistent");
        // No catalog → as typed.
        app.models.ids.clear();
        assert_eq!(app.lookup_model("anything"), "anything");
    }
}
