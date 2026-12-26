//! The `/provider` picker: listing the configured providers (the three
//! built-ins plus the custom gateways from `config.json`), switching the
//! active one, and updating the model list when the provider changes.

use crate::app::models::ModelCatalog;
use crate::app::{App, Overlay};

pub(crate) fn display_endpoint(endpoint: &str) -> String {
    let Ok(mut url) = url::Url::parse(endpoint) else {
        return "(invalid endpoint)".into();
    };
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return "(invalid endpoint)".into();
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

impl App {
    pub fn current_provider_index(&self) -> usize {
        self.config
            .providers()
            .iter()
            .position(|p| p.id == self.config.provider)
            .unwrap_or(0)
    }

    pub fn open_providers(&mut self) {
        let selected = self.current_provider_index();
        self.overlay = Some(Overlay::Providers { selected });
    }

    pub fn move_provider_selection(&mut self, delta: i32) {
        let len = self.config.providers().len();
        if len == 0 {
            return;
        }
        if let Some(Overlay::Providers { selected }) = &mut self.overlay {
            let next = (*selected as i32 + delta).rem_euclid(len as i32);
            *selected = next as usize;
        }
    }

    pub fn apply_selected_provider(&mut self) {
        let Some(Overlay::Providers { selected }) = self.overlay else {
            return;
        };
        let providers = self.config.providers();
        if let Some(provider) = providers.get(selected) {
            let id = provider.id.clone();
            self.set_active_provider(&id);
        }
        self.overlay = None;
    }

    pub fn set_active_provider(&mut self, provider_id: &str) {
        let Some(provider) = self.config.find_provider(provider_id) else {
            self.push_error(format!("unknown provider: '{provider_id}'"));
            return;
        };
        if provider.id == self.config.provider {
            self.push_notice(format!("provider is already {}", provider.name));
            return;
        }
        if let Err(err) = self.config.set_provider(&provider.id) {
            self.push_error(err);
            return;
        }
        // Invalidate cached model list from previous provider
        self.models = ModelCatalog::default();
        self.models_rx = None;

        let status = if self.config.requires_api_key() && self.config.api_key.is_none() {
            format!(
                "no API key — set {} in config.json or env",
                provider.env_key
            )
        } else if self.config.model.trim().is_empty() {
            "choose a model with /model or /model <id>".into()
        } else {
            format!("model set to {}", self.config.model)
        };
        self.push_notice(format!(
            "switched provider to {} ({}) · {status}",
            provider.name,
            display_endpoint(&self.config.base_url)
        ));
    }

    pub fn active_provider_name(&self) -> String {
        self.config
            .find_provider(&self.config.provider)
            .map(|p| p.name)
            .unwrap_or_else(|| self.config.provider.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, Cell};
    use crate::config::{Config, CustomProvider};
    use crate::session::manager::SessionManager;

    fn test_app() -> App {
        App::new(Config::default(), SessionManager::for_tests())
    }

    #[test]
    fn provider_overlay_opens_and_navigates() {
        let mut app = test_app();
        let start = app.current_provider_index();
        app.open_providers();
        assert!(matches!(app.overlay, Some(Overlay::Providers { selected }) if selected == start));
        app.move_provider_selection(1);
        let next = (start + 1) % app.config.providers().len();
        assert!(matches!(app.overlay, Some(Overlay::Providers { selected }) if selected == next));
        app.apply_selected_provider();
        assert_eq!(app.config.provider, app.config.providers()[next].id);
        assert!(app.overlay.is_none());
    }

    #[test]
    fn switching_to_a_custom_provider_uses_its_endpoint() {
        let mut app = test_app();
        app.config.custom_providers.push(CustomProvider {
            protocol: Default::default(),
            api_type: Default::default(),
            id: "acme".into(),
            name: Some("Acme".into()),
            base_url: "https://api.acme.example/v1".into(),
            api_key: Some("acme-key".into()),
            model: Some("AcmeAI/acme-model-1".into()),
        });
        app.set_active_provider("acme");
        assert_eq!(app.config.provider, "acme");
        assert_eq!(app.config.base_url, "https://api.acme.example/v1");
        assert_eq!(app.config.model, "AcmeAI/acme-model-1");
        assert_eq!(app.config.api_key.as_deref(), Some("acme-key"));
        assert!(matches!(app.cells.last(), Some(Cell::Notice(_))));

        // Unknown ids (no such custom, no such built-in) are reported.
        app.set_active_provider("zeta");
        assert_eq!(app.config.provider, "acme");
        assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
    }

    #[test]
    fn switching_provider_notice_hides_endpoint_query_credentials() {
        let mut app = test_app();
        app.config.custom_providers.push(CustomProvider {
            protocol: Default::default(),
            api_type: Default::default(),
            id: "private-gateway".into(),
            name: Some("Private gateway".into()),
            base_url: "https://api.example.test/proxy/v1?token=secret".into(),
            api_key: Some("fixture".into()),
            model: Some("fixture-model".into()),
        });

        app.set_active_provider("private-gateway");

        let Cell::Notice(notice) = app.cells.last().unwrap() else {
            panic!("expected notice")
        };
        assert!(notice.contains("api.example.test/proxy/v1"));
        assert!(!notice.contains("token"));
        assert!(!notice.contains("secret"));
    }
}
