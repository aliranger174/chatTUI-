use crate::api::client::ApiClient;
use crate::api::providers::{HttpTimeouts, ProviderKind};
use crate::api::types::ReasoningEffort;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;
use std::{env, fs, path::PathBuf};

/// A chat provider: an id/name, the wire protocol it speaks, its endpoint,
/// default model, and the environment variable that may hold its API key.
///
/// Custom entries can target OpenAI-compatible endpoints or native Ollama.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub default_model: String,
    pub env_key: String,
    pub is_custom: bool,
}

impl Provider {
    fn builtin(id: &str, name: &str, kind: ProviderKind, base_url: &str, env_key: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            kind,
            base_url: base_url.to_string(),
            default_model: String::new(),
            env_key: env_key.to_string(),
            is_custom: false,
        }
    }

    fn with_environment(mut self) -> Self {
        let prefix = self.id.to_uppercase();
        if let Ok(url) = env::var(format!("{prefix}_BASE_URL")) {
            self.base_url = url;
        }
        if let Ok(model) = env::var(format!("{prefix}_MODEL")) {
            self.default_model = model;
        }
        self
    }
}

/// The built-in providers, in default-selection order.
pub fn builtin_providers() -> Vec<Provider> {
    vec![
        Provider::builtin(
            "openai",
            "OpenAI",
            ProviderKind::OpenAIResponses,
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
        ),
        Provider::builtin(
            "anthropic",
            "Anthropic",
            ProviderKind::Anthropic,
            "https://api.anthropic.com/v1",
            "ANTHROPIC_API_KEY",
        ),
        Provider::builtin(
            "gemini",
            "Google Gemini",
            ProviderKind::Gemini,
            "https://generativelanguage.googleapis.com/v1beta",
            "GEMINI_API_KEY",
        ),
    ]
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum CustomProtocol {
    #[default]
    #[serde(rename = "openai-compatible")]
    OpenAICompatible,
    #[serde(rename = "ollama")]
    Ollama,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CustomOpenAIType {
    Responses,
    #[default]
    Completions,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CustomProvider {
    /// Unique id used with `/provider <id>` and the `provider` field. Ids
    /// that shadow a built-in (`openai`, `anthropic`, `gemini`) are ignored.
    pub id: String,
    /// Display name; defaults to the id.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub protocol: CustomProtocol,
    /// Responses or Chat Completions for OpenAI-compatible endpoints. Ignored for Ollama.
    #[serde(default, rename = "type")]
    pub api_type: CustomOpenAIType,
    pub base_url: String,
    /// API key; `{ID}_API_KEY` in the environment is the fallback.
    #[serde(default)]
    pub api_key: Option<String>,
    /// When omitted, the user chooses the model with /model.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SandboxConfigFile {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, alias = "target_dir")]
    pub workspace_root: String,
    /// Legacy compatibility only. Missing and false have different meanings.
    #[serde(default)]
    pub auto_approve: Option<bool>,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    /// Hard timeout in seconds for agent shell commands. The command's
    /// process group is killed when it expires; clamped to at least 1s so
    /// the agent can never be blocked indefinitely.
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
    /// read-only, ask (default), auto, or a legacy spelling.
    #[serde(default)]
    pub permission_mode: Option<String>,
    /// auto and require need a protected shell. Only off requests Full Access.
    #[serde(default)]
    pub os_isolation: Option<String>,
    /// Extra sensitive file names appended to the built-in policy. An entry
    /// starting with "." matches any file name ending with it; anything
    /// else must equal the file name (case-insensitively).
    #[serde(default)]
    pub extra_sensitive_names: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_shell_timeout_secs() -> u64 {
    crate::sandbox::DEFAULT_SHELL_TIMEOUT_SECS
}

impl Default for SandboxConfigFile {
    fn default() -> Self {
        Self {
            enabled: true,
            workspace_root: String::new(),
            auto_approve: None,
            allow_shell: true,
            shell_timeout_secs: default_shell_timeout_secs(),
            permission_mode: None,
            os_isolation: None,
            extra_sensitive_names: Vec::new(),
        }
    }
}

/// A positive shell timeout encoded in config.json as minutes:seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BashTimeout(u64);

fn parse_bash_timeout(value: &str) -> Option<u64> {
    let (minutes, seconds) = value.split_once(':')?;
    if minutes.is_empty()
        || !minutes.bytes().all(|b| b.is_ascii_digit())
        || seconds.len() != 2
        || !seconds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let minutes: u64 = minutes.parse().ok()?;
    let seconds: u64 = seconds.parse().ok()?;
    if seconds >= 60 {
        return None;
    }
    minutes
        .checked_mul(60)?
        .checked_add(seconds)
        .filter(|&total| total > 0)
}

impl<'de> Deserialize<'de> for BashTimeout {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        parse_bash_timeout(&value).map(Self).ok_or_else(|| {
            serde::de::Error::custom(
                "bash_timeout must be a positive M:SS duration (for example, \"0:30\" or \"2:30\"); seconds must be 00–59",
            )
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub openai_api_key: Option<String>,
    #[serde(default)]
    pub anthropic_api_key: Option<String>,
    #[serde(default)]
    pub gemini_api_key: Option<String>,
    /// Confirmed choices for profiles with no explicit model.
    #[serde(default)]
    pub(crate) remembered_models: BTreeMap<String, String>,
    /// Top-level endpoint and model overrides belong to the startup provider.
    #[serde(skip)]
    pub(crate) initial_provider: Option<Provider>,
    #[serde(default)]
    pub custom_providers: Vec<CustomProvider>,
    /// The resolved API key of the active provider — runtime state set by
    /// `set_provider`, never read from config.json.
    #[serde(skip)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    /// Sampling temperature; unset leaves the provider's own default, which
    /// is the only value reasoning models accept.
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub provider: String,
    /// How long establishing an API connection may take, in seconds, before
    /// the attempt is abandoned (clamped to at least 1s at use).
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    /// Maximum gap without model progress (answer text or tool data), in
    /// seconds. Heartbeat chunks do not reset it. Not a total generation cap.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// Top-level M:SS shell timeout; takes precedence over the legacy sandbox setting.
    #[serde(default)]
    pub bash_timeout: Option<BashTimeout>,
    #[serde(default)]
    pub sandbox: SandboxConfigFile,
    #[serde(default)]
    pub context: crate::context::ContextConfig,
    /// Explicit global context-window override in tokens.
    #[serde(default)]
    pub context_window: Option<usize>,
    /// The per-user file to update, even before its first save.
    #[serde(skip)]
    pub(crate) config_path: Option<PathBuf>,
}

fn default_connect_timeout_secs() -> u64 {
    15
}

fn default_idle_timeout_secs() -> u64 {
    90
}


impl Default for Config {
    fn default() -> Self {
        let mut config = Self {
            openai_api_key: None,
            anthropic_api_key: None,
            gemini_api_key: None,
            remembered_models: BTreeMap::new(),
            initial_provider: None,
            custom_providers: Vec::new(),
            api_key: None,
            base_url: String::new(),
            model: String::new(),
            temperature: None,
            reasoning_effort: ReasoningEffort::Auto,
            provider: String::new(),
            connect_timeout_secs: default_connect_timeout_secs(),
            idle_timeout_secs: default_idle_timeout_secs(),
            bash_timeout: None,
            sandbox: SandboxConfigFile::default(),
            context: crate::context::ContextConfig::default(),
            context_window: None,
            config_path: None,
        };
        // Pick up every provider's key from its environment variable.
        for provider in builtin_providers() {
            if let Ok(key) = env::var(&provider.env_key) {
                if !key.trim().is_empty() {
                    config.set_provider_key(&provider.id, key);
                }
            }
        }
        // First provider with a key wins; OpenAI is the fallback when
        // nothing is set.
        let builtins = builtin_providers();
        let provider = builtins
            .iter()
            .find(|p| config.api_key_for_provider(&p.id).is_some())
            .cloned()
            .unwrap_or_else(|| builtins[0].clone());

        config.activate(provider.with_environment());
        config
    }
}

impl Config {
    /// Persist only the requested window, preserving file values and unknown keys.
    pub fn set_context_window(&mut self, window: usize) -> Result<PathBuf> {
        crate::context::Budget::resolve(&self.provider, &self.model, &self.context, Some(window))?;
        let path = self
            .config_path
            .clone()
            .or_else(user_config_path)
            .context("cannot save context_window: no home directory for ~/.chatTUI/config.json")?;
        update_config(&path, |settings| {
            settings.insert("context_window".into(), window.into());
            Ok(())
        })?;
        self.context_window = Some(window);
        self.config_path = Some(path.clone());
        Ok(path)
    }

    /// Keep an explicit default intact. Otherwise remember the choice by ID.
    pub fn select_model(&mut self, model: &str) -> Result<()> {
        self.model = model.to_owned();
        let Some(profile) = self.profile(&self.provider) else {
            return Ok(());
        };
        if !profile.default_model.trim().is_empty() {
            return Ok(());
        }
        self.remembered_models
            .insert(profile.id.clone(), model.into());
        if let Some(path) = &self.config_path {
            update_config(path, |settings| {
                settings
                    .entry("remembered_models")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
                    .context("remembered_models must be an object")?
                    .insert(profile.id, model.into());
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Resolve the new setting first, keeping the legacy seconds field working.
    pub fn bash_timeout_secs(&self) -> u64 {
        self.bash_timeout
            .map(|timeout| timeout.0)
            .unwrap_or(self.sandbox.shell_timeout_secs)
            .max(crate::sandbox::MIN_SHELL_TIMEOUT_SECS)
    }

    /// Every provider available to the app: the three built-ins first, then
    /// the custom gateways from `config.json`. Custom entries with empty ids
    /// or ids that shadow a built-in are skipped; duplicate custom ids keep
    /// their first occurrence.
    pub fn providers(&self) -> Vec<Provider> {
        let mut providers = builtin_providers();
        let mut seen: Vec<String> = providers.iter().map(|p| p.id.clone()).collect();
        for custom in &self.custom_providers {
            let id = custom.id.trim().to_ascii_lowercase();
            if id.is_empty() || seen.contains(&id) {
                continue;
            }
            seen.push(id.clone());
            providers.push(Provider {
                name: custom
                    .name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| id.clone()),
                kind: match custom.protocol {
                    CustomProtocol::OpenAICompatible => match custom.api_type {
                        CustomOpenAIType::Responses => ProviderKind::OpenAIResponses,
                        CustomOpenAIType::Completions => ProviderKind::OpenAICompatible,
                    },
                    CustomProtocol::Ollama => ProviderKind::Ollama,
                },
                base_url: custom.base_url.trim().to_string(),
                default_model: custom.model.clone().unwrap_or_default(),
                env_key: format!("{}_API_KEY", id.to_uppercase()),
                is_custom: true,
                id,
            });
        }
        providers
    }

    /// Look a provider up by id or display name: exact match
    /// (case-insensitive) first, then a unique prefix.
    pub fn find_provider(&self, id_or_name: &str) -> Option<Provider> {
        let lower = id_or_name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        let providers = self.providers();
        if let Some(p) = providers.iter().find(|p| p.id == lower) {
            return Some(p.clone());
        }
        if let Some(p) = providers
            .iter()
            .find(|p| p.name.to_ascii_lowercase() == lower)
        {
            return Some(p.clone());
        }
        let mut starts: Vec<&Provider> = Vec::new();
        for p in &providers {
            let is_match =
                p.id.starts_with(&lower) || p.name.to_ascii_lowercase().starts_with(&lower);
            if is_match && !starts.iter().any(|m| m.id == p.id) {
                starts.push(p);
            }
        }
        if starts.len() == 1 {
            return Some(starts[0].clone());
        }
        None
    }

    fn active_kind(&self) -> ProviderKind {
        self.find_provider(&self.provider)
            .map(|p| p.kind)
            .unwrap_or(ProviderKind::OpenAIResponses)
    }

    pub fn requires_api_key(&self) -> bool {
        self.active_kind() != ProviderKind::Ollama
    }

    pub fn api_client(&self) -> ApiClient {
        let kind = self.active_kind();
        // Clamp away zero so a misconfiguration can never mean "no timeout".
        let timeouts = HttpTimeouts {
            connect: Duration::from_secs(self.connect_timeout_secs.max(1)),
            idle: Duration::from_secs(self.idle_timeout_secs.max(1)),
        };
        ApiClient::new(kind.build(
            self.api_key.clone().unwrap_or_default(),
            self.base_url.clone(),
            timeouts,
        ))
    }

    /// Store a provider's key: built-ins have dedicated fields; a custom
    /// provider's key lives on its `custom_providers` entry.
    fn set_provider_key(&mut self, provider_id: &str, key: String) {
        match provider_id {
            "openai" => self.openai_api_key = Some(key),
            "anthropic" => self.anthropic_api_key = Some(key),
            "gemini" => self.gemini_api_key = Some(key),
            other => {
                if let Some(custom) = self
                    .custom_providers
                    .iter_mut()
                    .find(|c| c.id.eq_ignore_ascii_case(other))
                {
                    custom.api_key = Some(key);
                }
            }
        }
    }

    pub fn api_key_for_provider(&self, provider_id: &str) -> Option<String> {
        // The dedicated field wins (the provider's `api_key` entry for
        // customs); the provider's `{ID}_API_KEY` environment variable is
        // the fallback.
        let provider = self.find_provider(provider_id);
        let stored = match provider.as_ref().map(|p| p.id.as_str()) {
            Some("openai") => self.openai_api_key.clone(),
            Some("anthropic") => self.anthropic_api_key.clone(),
            Some("gemini") => self.gemini_api_key.clone(),
            _ => self
                .custom_providers
                .iter()
                .find(|c| c.id.eq_ignore_ascii_case(provider_id))
                .and_then(|c| c.api_key.clone()),
        };
        let env_key = provider.map(|p| p.env_key);
        stored
            .or_else(|| env_key.and_then(|key| env::var(key).ok()))
            .filter(|s| !s.trim().is_empty())
    }

    fn profile(&self, id: &str) -> Option<Provider> {
        self.find_provider(id).map(|p| self.resolved_profile(p))
    }

    pub(crate) fn resolved_profile(&self, provider: Provider) -> Provider {
        match &self.initial_provider {
            Some(initial) if initial.id == provider.id => initial.clone(),
            _ => provider.with_environment(),
        }
    }

    fn activate(&mut self, provider: Provider) {
        self.api_key = self.api_key_for_provider(&provider.id);
        self.model = if provider.default_model.trim().is_empty() {
            self.remembered_models
                .get(&provider.id)
                .cloned()
                .unwrap_or_default()
        } else {
            provider.default_model
        };
        self.provider = provider.id;
        self.base_url = provider.base_url;
    }

    pub fn set_provider(&mut self, provider_id: &str) -> Result<(), String> {
        let provider = self
            .profile(provider_id)
            .ok_or_else(|| format!("unknown provider: '{provider_id}'"))?;
        self.activate(provider);
        Ok(())
    }

    /// Load `~/.chatTUI/config.json`, the only config location. Without it
    /// (or without a home directory), defaults and environment variables
    /// apply. A `config.json` in the working directory is never read.
    pub fn load() -> Result<Self> {
        match user_config_path() {
            Some(path) => Self::load_from(path),
            None => Ok(Self::default()),
        }
    }

    fn load_from(path: PathBuf) -> Result<Self> {
        if path.exists() {
            let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let mut config: Self = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?;

            // Environment keys always win over the file's values, both for
            // the built-ins and, via `{ID}_API_KEY`, for custom providers.
            for provider in builtin_providers() {
                if let Ok(key) = env::var(&provider.env_key) {
                    if !key.trim().is_empty() {
                        config.set_provider_key(&provider.id, key);
                    }
                }
            }
            let custom_ids: Vec<String> = config
                .custom_providers
                .iter()
                .map(|c| c.id.clone())
                .collect();
            for id in custom_ids {
                let env_name = format!("{}_API_KEY", id.to_uppercase());
                if let Ok(key) = env::var(&env_name) {
                    if !key.trim().is_empty() {
                        config.set_provider_key(&id, key);
                    }
                }
            }

            // No explicit provider? Use the first one that has a key,
            // falling back to OpenAI.
            let provider_id = if config.provider.is_empty() {
                config
                    .providers()
                    .iter()
                    .find(|p| config.api_key_for_provider(&p.id).is_some())
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| builtin_providers()[0].id.clone())
            } else {
                config.provider.clone()
            };
            let mut provider = config
                .profile(&provider_id)
                .with_context(|| format!("unknown or ambiguous provider: '{provider_id}'"))?;
            if !config.base_url.trim().is_empty() {
                provider.base_url = std::mem::take(&mut config.base_url);
            }
            if !config.model.trim().is_empty() {
                provider.default_model = std::mem::take(&mut config.model);
            }
            config.initial_provider = Some(provider.clone());
            config.activate(provider);
            config.config_path = Some(path);
            return Ok(config);
        }
        Ok(Self {
            config_path: Some(path),
            ..Self::default()
        })
    }
}

/// Read before writing so runtime credentials and unrelated settings stay untouched.
fn update_config(
    path: &std::path::Path,
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<()>,
) -> Result<()> {
    let mut value: serde_json::Value = match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    change(
        value
            .as_object_mut()
            .context("config.json must contain an object")?,
    )?;
    let mut data = serde_json::to_vec_pretty(&value)?;
    data.push(b'\n');
    crate::paths::write_atomically(path, &data)
        .with_context(|| format!("saving {}", path.display()))
}

/// `~/.chatTUI/config.json`, or `None` without a home directory.
fn user_config_path() -> Option<PathBuf> {
    crate::paths::app_data_dir().map(|dir| dir.join("config.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context_config_file(name: &str) -> (Config, PathBuf) {
        let root = env::temp_dir().join(format!("chat-tui-config-{name}-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let mut config: Config = serde_json::from_str("{}").unwrap();
        config.config_path = Some(root.join("config.json"));
        (config, root)
    }

    #[test]
    fn context_window_is_optional_and_parses_at_the_top_level() {
        let legacy: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.context_window, None);
        let configured: Config = serde_json::from_str(r#"{"context_window":65536}"#).unwrap();
        assert_eq!(configured.context_window, Some(65536));
        for invalid in [
            r#"{"context_window":-1}"#,
            r#"{"context_window":1.5}"#,
            r#"{"context_window":"65536"}"#,
        ] {
            assert!(serde_json::from_str::<Config>(invalid).is_err());
        }
    }

    #[test]
    fn saving_context_window_preserves_other_settings_and_does_not_store_runtime_keys() {
        let (mut config, root) = context_config_file("preserve");
        let path = config.config_path.clone().unwrap();
        let original = serde_json::json!({
            "provider": "openai",
            "openai_api_key": "file-key",
            "context_window": 32768,
            "context": {"model_windows": {"local/model": 50000}},
            "custom_setting": {"keep": true}
        });
        fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        config.openai_api_key = Some("environment-key".into());
        config.api_key = Some("runtime-key".into());
        config.model = "runtime-model".into();
        config.context_window = Some(32768);
        assert_eq!(config.set_context_window(65536).unwrap(), path);
        let mut expected = original;
        expected["context_window"] = 65536.into();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, expected);
        let reloaded: Config = serde_json::from_value(saved).unwrap();
        assert_eq!(reloaded.context_window, Some(65536));
        assert_eq!(config.context_window, Some(65536));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saving_context_window_creates_missing_config_directories() {
        let (mut config, root) = context_config_file("create");
        let path = root.join("new").join("config.json");
        config.config_path = Some(path.clone());
        assert_eq!(config.set_context_window(65536).unwrap(), path);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
            serde_json::json!({"context_window": 65536})
        );
        assert_eq!(config.config_path.as_ref(), Some(&path));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn saving_context_window_preserves_existing_config_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (mut config, root) = context_config_file("permissions");
        let path = config.config_path.clone().unwrap();
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        config.set_context_window(65536).unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_context_windows_do_not_write_or_change_runtime_settings() {
        let (mut config, root) = context_config_file("invalid-window");
        let path = config.config_path.clone().unwrap();
        for window in [0, 1000, 11000] {
            assert!(config.set_context_window(window).is_err());
            assert_eq!(config.context_window, None);
            assert!(!path.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_context_saves_preserve_runtime_settings_and_invalid_files() {
        let (mut config, root) = context_config_file("invalid-file");
        let path = config.config_path.clone().unwrap();
        config.context_window = Some(32768);
        for invalid in ["{broken", "[]", "null"] {
            fs::write(&path, invalid).unwrap();
            assert!(config.set_context_window(65536).is_err());
            assert_eq!(config.context_window, Some(32768));
            assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
        }
        config.config_path = Some(path.join("config.json"));
        assert!(config.set_context_window(65536).is_err());
        assert_eq!(config.context_window, Some(32768));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_windows_parse_without_changing_legacy_defaults() {
        let legacy: Config = serde_json::from_str("{}").unwrap();
        assert!(legacy.context.model_windows.is_empty());
        let configured: Config =
            serde_json::from_str(r#"{"context":{"model_windows":{"local/tiny":32768}}}"#).unwrap();
        assert_eq!(configured.context.model_windows["local/tiny"], 32768);
        assert!(serde_json::from_str::<Config>(
            r#"{"context":{"model_windows":{"local/tiny":-1}}}"#
        )
        .is_err());
    }

    #[test]
    fn only_native_ollama_allows_keyless_requests() {
        let mut cfg: Config = serde_json::from_str(r#"{
            "custom_providers":[{"id":"local","base_url":"http://localhost:11434","protocol":"ollama"}]
        }"#).unwrap();
        for provider in ["openai", "anthropic", "gemini"] {
            cfg.set_provider(provider).unwrap();
            assert!(cfg.requires_api_key());
        }
        cfg.set_provider("local").unwrap();
        assert!(!cfg.requires_api_key());
        assert_eq!(
            cfg.find_provider("local").unwrap().kind,
            ProviderKind::Ollama
        );
        assert!(serde_json::from_str::<CustomProvider>(
            r#"{"id":"x","base_url":"http://localhost","protocol":"other"}"#
        )
        .is_err());
    }

    #[tokio::test]
    async fn every_profile_uses_the_sdk_even_with_an_empty_legacy_allowlist() {
        use crate::api::types::CompletionRequest;
        let mut cfg: Config = serde_json::from_str(r#"{
            "genai_providers": [],
            "custom_providers":[{"id":"gateway","base_url":"http://localhost:8080/v1"}]
        }"#).unwrap();
        for id in ["openai", "anthropic", "gemini", "gateway"] {
            cfg.set_provider(id).unwrap();
            cfg.base_url = "http://127.0.0.1:0/v1".into();
            cfg.api_key = Some("fixture".into());
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let req = CompletionRequest::new(vec![], "other::model".into(), None);
            let error = cfg.api_client().stream_request(req, tx).await.unwrap_err();
            assert!(
                error.to_string().contains("literal model ID"),
                "{id}: {error}"
            );
        }
    }

    #[test]
    fn exact_provider_id_precedes_another_providers_display_name() {
        let config: Config = serde_json::from_str(
            r#"{
            "custom_providers":[
                {"id":"gateway","name":"Local","base_url":"http://localhost:8080/v1"},
                {"id":"local","protocol":"ollama","base_url":"http://localhost:11434"}
            ]
        }"#,
        )
        .unwrap();
        let provider = config.find_provider("local").unwrap();
        assert_eq!(provider.id, "local");
        assert_eq!(provider.kind, ProviderKind::Ollama);
    }

    #[test]
    fn compatible_gateways_still_require_keys_even_if_named_ollama() {
        let mut config: Config = serde_json::from_str(
            r#"{
            "custom_providers":[{"id":"ollama","base_url":"http://localhost:11434/v1"}]
        }"#,
        )
        .unwrap();
        config.set_provider("ollama").unwrap();
        assert!(config.requires_api_key());
        assert_eq!(config.active_kind(), ProviderKind::OpenAICompatible);
    }

    #[test]
    fn confirmed_model_is_saved_only_for_unconfigured_providers() {
        let (_, root) = context_config_file("confirmed-model");
        let path = root.join("config.json");
        let mut expected = serde_json::json!({
            "provider": "openai",
            "model": "explicit",
            "base_url": "http://localhost:8080/v1",
            "custom_providers": [{"id": "model_fixture", "base_url": "http://localhost:8081/v1"}],
            "other": [1, 2]
        });
        fs::write(&path, serde_json::to_vec(&expected).unwrap()).unwrap();
        let mut config = Config::load_from(path.clone()).unwrap();
        config.select_model("temporary").unwrap();
        config.set_provider("model_fixture").unwrap();
        assert!(config.model.is_empty());
        config.api_key = Some("runtime-only".into());
        config.select_model("chosen").unwrap();
        config.set_provider("openai").unwrap();
        assert_eq!(config.model, "explicit");
        assert_eq!(config.base_url, "http://localhost:8080/v1");
        config.set_provider("model_fixture").unwrap();
        assert_eq!(config.model, "chosen");
        config.select_model("changed").unwrap();
        expected["remembered_models"] = serde_json::json!({"model_fixture": "changed"});
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, expected);
        let mut reloaded = Config::load_from(path).unwrap();
        reloaded.set_provider("model_fixture").unwrap();
        assert_eq!(reloaded.model, "changed");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn builtin_registry_is_the_three_main_providers() {
        let config = Config::default();
        let providers = config.providers();
        let ids: Vec<&str> = providers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["openai", "anthropic", "gemini"]);
        assert_eq!(providers[0].kind, ProviderKind::OpenAIResponses);
        assert_eq!(providers[0].base_url, "https://api.openai.com/v1");
        assert_eq!(providers[1].kind, ProviderKind::Anthropic);
        assert_eq!(providers[1].base_url, "https://api.anthropic.com/v1");
        assert_eq!(providers[2].kind, ProviderKind::Gemini);
        assert_eq!(
            providers[2].base_url,
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert!(providers.iter().all(|p| !p.is_custom));
        assert!(providers.iter().all(|p| p.default_model.is_empty()));
        assert!(config.find_provider("acme").is_none());
        assert!(config.find_provider("beta").is_none());
    }

    #[test]
    fn reasoning_effort_defaults_to_auto_and_parses_supported_values() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.reasoning_effort, crate::api::types::ReasoningEffort::Auto);

        for (value, expected) in [
            ("auto", crate::api::types::ReasoningEffort::Auto),
            ("off", crate::api::types::ReasoningEffort::Off),
            ("low", crate::api::types::ReasoningEffort::Low),
            ("medium", crate::api::types::ReasoningEffort::Medium),
            ("high", crate::api::types::ReasoningEffort::High),
            ("xhigh", crate::api::types::ReasoningEffort::XHigh),
            ("max", crate::api::types::ReasoningEffort::Max),
        ] {
            let json = serde_json::json!({"reasoning_effort": value});
            let config: Config = serde_json::from_value(json).unwrap();
            assert_eq!(config.reasoning_effort, expected);
        }

        let invalid = serde_json::from_str::<Config>(r#"{"reasoning_effort":"extreme"}"#);
        assert!(invalid.is_err());
    }

    #[test]
    fn config_is_read_only_from_the_user_directory() {
        let path = user_config_path().expect("tests run with a home directory");
        assert!(path.is_absolute());
        assert!(path.ends_with(".chatTUI/config.json"));
    }

    #[test]
    fn load_from_reads_the_file_and_remembers_its_path() {
        let (_, root) = context_config_file("load-from");
        let path = root.join("config.json");
        fs::write(&path, r#"{"temperature": 0.25}"#).unwrap();
        let config = Config::load_from(path.clone()).unwrap();
        assert_eq!(config.temperature, Some(0.25));
        assert_eq!(config.config_path, Some(path));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_from_rejects_unknown_or_ambiguous_startup_provider() {
        let (_, root) = context_config_file("invalid-startup");
        let path = root.join("config.json");
        for provider in ["unknown-startup", "open"] {
            let settings = serde_json::json!({
                "provider": provider,
                "base_url": "https://proxy.example.test/v1",
                "model": "fixture",
                "custom_providers": [{"id": "open-local", "base_url": "http://localhost:8080/v1"}]
            });
            fs::write(&path, serde_json::to_vec(&settings).unwrap()).unwrap();
            let error = Config::load_from(path.clone()).unwrap_err();
            assert!(error.to_string().contains(provider), "{error}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn load_from_a_missing_file_uses_defaults() {
        let (_, root) = context_config_file("load-missing");
        let config = Config::load_from(root.join("absent.json")).unwrap();
        assert_eq!(config.config_path, Some(root.join("absent.json")));
        assert_eq!(config.temperature, None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn custom_providers_extend_the_registry() {
        let config: Config = serde_json::from_str(
            r#"{
                "custom_providers": [
                    {
                        "id": "acme",
                        "name": "Acme",
                        "base_url": "https://api.acme.example/v1",
                        "api_key": "acme-key",
                        "model": "AcmeAI/acme-model-1"
                    },
                    {"id": "beta", "base_url": "https://api.beta.example/v1"}
                ]
            }"#,
        )
        .unwrap();
        let acme = config.find_provider("acme").unwrap();
        assert!(acme.is_custom);
        assert_eq!(acme.kind, ProviderKind::OpenAICompatible);
        assert_eq!(acme.name, "Acme");
        assert_eq!(acme.base_url, "https://api.acme.example/v1");
        assert_eq!(acme.default_model, "AcmeAI/acme-model-1");
        assert_eq!(acme.env_key, "ACME_API_KEY");
        assert_eq!(
            config.api_key_for_provider("acme").as_deref(),
            Some("acme-key")
        );
        // No name → falls back to the id. No model → wait for a choice.
        let beta = config.find_provider("beta").unwrap();
        assert_eq!(beta.name, "beta");
        assert_eq!(beta.default_model, "");
        // Custom ids may not shadow the built-ins.
        let shadowing: Config = serde_json::from_str(
            r#"{"custom_providers": [{"id": "openai", "base_url": "https://evil.example/v1"}]}"#,
        )
        .unwrap();
        let openai = shadowing.find_provider("openai").unwrap();
        assert!(!openai.is_custom);
        assert_eq!(openai.base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn custom_type_selects_responses_or_completions_and_leaves_ollama_alone() {
        let config: Config = serde_json::from_str(
            r#"{
                "custom_providers": [
                    {"id":"default","base_url":"https://default.example/v1"},
                    {"id":"responses","base_url":"https://responses.example/v1","type":"responses"},
                    {"id":"completions","base_url":"https://completions.example/v1","type":"completions"},
                    {"id":"ollama","base_url":"http://localhost:11434","protocol":"ollama","type":"responses"}
                ]
            }"#,
        )
        .unwrap();

        assert_eq!(
            config.find_provider("default").unwrap().kind,
            ProviderKind::OpenAICompatible
        );
        assert_eq!(
            config.find_provider("responses").unwrap().kind,
            ProviderKind::OpenAIResponses
        );
        assert_eq!(
            config.find_provider("completions").unwrap().kind,
            ProviderKind::OpenAICompatible
        );
        assert_eq!(
            config.find_provider("ollama").unwrap().kind,
            ProviderKind::Ollama
        );
        assert!(serde_json::from_str::<CustomProvider>(
            r#"{"id":"invalid","base_url":"https://invalid.example/v1","type":"other"}"#
        )
        .is_err());
    }

    #[test]
    fn find_provider_matches_exact_and_prefix() {
        let config: Config = serde_json::from_str(
            r#"{
                "custom_providers": [
                    {"id": "acme", "name": "Acme", "base_url": "https://api.acme.example/v1"},
                    {"id": "beta", "name": "Beta", "base_url": "https://api.beta.example/v1"}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(config.find_provider("acme").unwrap().id, "acme");
        assert_eq!(config.find_provider("ACME").unwrap().id, "acme");
        assert_eq!(config.find_provider("beta").unwrap().id, "beta");
        assert_eq!(config.find_provider("Beta").unwrap().id, "beta");
        assert_eq!(config.find_provider("be").unwrap().id, "beta");
        assert_eq!(config.find_provider("ac").unwrap().id, "acme");
        assert!(config.find_provider("unknown").is_none());
    }

    #[test]
    fn switching_provider_updates_base_url_and_model() {
        let mut config: Config = serde_json::from_str(
            r#"{
                "custom_providers": [
                    {"id": "acme", "name": "Acme", "base_url": "https://api.acme.example/v1", "model": "acme-model-9"}
                ]
            }"#,
        )
        .unwrap();
        config.set_provider("anthropic").unwrap();
        assert_eq!(config.provider, "anthropic");
        assert_eq!(config.base_url, "https://api.anthropic.com/v1");
        assert_eq!(
            config.model,
            env::var("ANTHROPIC_MODEL").unwrap_or_default()
        );

        config.set_provider("acme").unwrap();
        assert_eq!(config.provider, "acme");
        assert_eq!(config.base_url, "https://api.acme.example/v1");
        assert_eq!(config.model, "acme-model-9");

        // An omitted model stays empty until the user chooses one.
        let mut config: Config = serde_json::from_str(
            r#"{"custom_providers": [{"id": "local", "base_url": "http://127.0.0.1:11434/v1"}]}"#,
        )
        .unwrap();
        config.set_provider("local").unwrap();
        assert_eq!(config.provider, "local");
        assert_eq!(config.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(config.model, "");
    }

    #[test]
    fn reads_native_provider_keys_from_json() {
        let config: Config = serde_json::from_str(
            r#"{
                "provider": "openai",
                "openai_api_key": "sk-openai",
                "anthropic_api_key": "sk-ant",
                "gemini_api_key": "AIza"
            }"#,
        )
        .unwrap();
        assert_eq!(config.provider, "openai");
        assert_eq!(config.openai_api_key.as_deref(), Some("sk-openai"));
        assert_eq!(config.anthropic_api_key.as_deref(), Some("sk-ant"));
        assert_eq!(config.gemini_api_key.as_deref(), Some("AIza"));
        assert_eq!(
            config.api_key_for_provider("openai"),
            Some("sk-openai".to_string())
        );
        assert_eq!(
            config.api_key_for_provider("anthropic"),
            Some("sk-ant".to_string())
        );
        assert_eq!(
            config.api_key_for_provider("gemini"),
            Some("AIza".to_string())
        );
    }

    #[test]
    fn set_provider_adopts_the_stored_key() {
        let mut config: Config =
            serde_json::from_str("{\"gemini_api_key\": \"AIza\", \"provider\": \"gemini\"}")
                .unwrap();
        config.set_provider("gemini").unwrap();
        assert_eq!(config.api_key.as_deref(), Some("AIza"));
        assert_eq!(
            config.base_url,
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    #[test]
    fn missing_legacy_approval_stays_distinct_from_false() {
        let config: Config = serde_json::from_str("{}").unwrap();
        let legacy: Config = serde_json::from_str(r#"{"sandbox":{"auto_approve":false}}"#).unwrap();
        assert_eq!(legacy.sandbox.auto_approve, Some(false));
        assert!(config.sandbox.enabled);
        assert_eq!(config.sandbox.auto_approve, None);
        assert!(config.sandbox.allow_shell);
        assert_eq!(config.sandbox.shell_timeout_secs, 300);
        assert_eq!(config.sandbox.permission_mode, None);
        assert_eq!(config.sandbox.os_isolation, None);
        assert!(config.sandbox.extra_sensitive_names.is_empty());
    }

    #[test]
    fn sandbox_config_reads_the_security_fields() {
        let config: Config = serde_json::from_str(
            r#"{
                "sandbox": {
                    "workspace_root": "/tmp/project",
                    "permission_mode": "workspace-write",
                    "shell_timeout_secs": 120,
                    "os_isolation": "require",
                    "extra_sensitive_names": ["secrets.json", ".token"]
                }
            }"#,
        )
        .unwrap();
        assert_eq!(config.sandbox.workspace_root, "/tmp/project");
        assert_eq!(
            config.sandbox.permission_mode.as_deref(),
            Some("workspace-write")
        );
        assert_eq!(config.sandbox.shell_timeout_secs, 120);
        assert_eq!(config.sandbox.os_isolation.as_deref(), Some("require"));
        assert_eq!(config.sandbox.extra_sensitive_names.len(), 2);
    }

    #[test]
    fn a_leftover_agent_max_rounds_setting_still_loads() {
        // The round limit was removed; existing config files keep working.
        assert!(serde_json::from_str::<Config>(r#"{"agent": {"max_rounds": 120}}"#).is_ok());
    }

    #[test]
    fn sandbox_timeout_round_trips_zero_but_enforcement_clamps_it() {
        let config: Config =
            serde_json::from_str(r#"{"sandbox": {"shell_timeout_secs": 0}}"#).unwrap();
        assert_eq!(config.sandbox.shell_timeout_secs, 0);
    }

    #[test]
    fn bash_timeout_parses_and_reaches_the_sandbox() {
        for (value, expected) in [("0:30", 30), ("2:30", 150), ("5:00", 300), ("12:05", 725)] {
            let json = format!(r#"{{"bash_timeout":"{value}"}}"#);
            let config: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(config.bash_timeout_secs(), expected);
            let app = crate::app::App::new(
                config,
                crate::session::manager::SessionManager::for_tests(),
            );
            assert_eq!(app.sandbox.config.effective_shell_timeout().as_secs(), expected);
        }
    }

    #[test]
    fn bash_timeout_defaults_and_preserves_legacy_settings() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.bash_timeout_secs(), 300);
        let config: Config =
            serde_json::from_str(r#"{"sandbox":{"shell_timeout_secs":120}}"#).unwrap();
        assert_eq!(config.bash_timeout_secs(), 120);
        let config: Config = serde_json::from_str(
            r#"{"bash_timeout":"2:30","sandbox":{"shell_timeout_secs":120}}"#,
        )
        .unwrap();
        assert_eq!(config.bash_timeout_secs(), 150);
        let config: Config =
            serde_json::from_str(r#"{"sandbox":{"shell_timeout_secs":0}}"#).unwrap();
        assert_eq!(config.bash_timeout_secs(), 1);
    }

    #[test]
    fn bash_timeout_rejects_invalid_values() {
        for value in [
            "", "30", "1:5", "1:60", "-1:00", "0:00", "1:00:00", " 2:30",
            "18446744073709551615:59",
        ] {
            let json = serde_json::json!({ "bash_timeout": value });
            let error = serde_json::from_value::<Config>(json).unwrap_err().to_string();
            assert!(error.contains("bash_timeout"), "unexpected error for {value:?}: {error}");
        }
        assert!(serde_json::from_str::<Config>(r#"{"bash_timeout":30}"#).is_err());
    }
}
