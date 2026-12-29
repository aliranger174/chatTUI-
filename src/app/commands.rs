//! Slash commands: the command list, the popup shown while a `/` prefix is
//! being typed, and `Enter` dispatch (command vs. chat message).

use crate::api::providers::{validate_effort, validate_model_id};
use crate::api::types::ReasoningEffort;
use crate::app::{App, Cell, Overlay, ShellProbe};
use crate::sandbox::os_isolation::{self, ShellStatus};
use crate::sandbox::permissions::{Decision, PermissionMode, ToolKind};

pub struct SlashCmd {
    pub name: &'static str,
    pub desc: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCmd] = &[
    SlashCmd {
        name: "/help",
        desc: "Show keyboard shortcuts",
    },
    SlashCmd {
        name: "/context",
        desc: "Show context usage or set and save its window",
    },
    SlashCmd {
        name: "/compact",
        desc: "Compact older context; optional focus",
    },
    SlashCmd {
        name: "/new",
        desc: "Start a new conversation",
    },
    SlashCmd {
        name: "/history",
        desc: "Browse saved conversations",
    },
    SlashCmd {
        name: "/code",
        desc: "Browse & copy code blocks",
    },
    SlashCmd {
        name: "/model",
        desc: "Pick a model from the API's list",
    },
    SlashCmd {
        name: "/effort",
        desc: "Set effort (auto/off/low/medium/high/xhigh/max)",
    },
    SlashCmd {
        name: "/provider",
        desc: "Select API provider",
    },
    SlashCmd {
        name: "/agent",
        desc: "Toggle agent mode (sandbox tools)",
    },
    SlashCmd {
        name: "/network",
        desc: "Shell network requests [ask | off]",
    },
    SlashCmd {
        name: "/web",
        desc: "Toggle web tools (approval per request)",
    },
    SlashCmd {
        name: "/permissions",
        desc: "Choose a mode [read-only | ask | auto]",
    },
    SlashCmd {
        name: "/sandbox",
        desc: "Show protection or set workspace [path]",
    },
    SlashCmd {
        name: "/quit",
        desc: "Exit chatTUI",
    },
];

impl App {
    /// Tab: complete the highlighted slash command into the composer.
    pub fn accept_slash(&mut self) {
        let Some(name) = self
            .slash_filtered()
            .get(self.slash_selected)
            .map(|command| command.name)
        else {
            return;
        };
        self.set_composer_text(format!("{} ", name));
        self.on_composer_changed();
    }

    pub fn slash_up(&mut self) {
        let len = self.slash_filtered().len();
        if len > 0 {
            self.slash_selected = (self.slash_selected + len - 1) % len;
        }
    }

    pub fn slash_down(&mut self) {
        let len = self.slash_filtered().len();
        if len > 0 {
            self.slash_selected = (self.slash_selected + 1) % len;
        }
    }

    /// The slash popup is open while the composer starts with `/` and an
    /// unambiguous command prefix is being typed.
    pub fn slash_filtered(&self) -> Vec<&'static SlashCmd> {
        if self.overlay.is_some() {
            return Vec::new();
        }
        let text = self.composer.trim_start();
        if !text.starts_with('/') {
            return Vec::new();
        }
        let rest = &text[1..];
        if rest.contains(char::is_whitespace) {
            return Vec::new();
        }
        SLASH_COMMANDS
            .iter()
            .filter(|command| command.name[1..].starts_with(rest))
            .collect()
    }

    pub fn slash_open(&self) -> bool {
        !self.slash_filtered().is_empty()
    }

    /// `Enter`: dispatch the highlighted slash command, run a typed command,
    /// or send the message to the model.
    ///
    /// Only a known command name runs. Text starting with a path such as
    /// `/usr/bin/foo` is an ordinary message. A mistyped command is reported
    /// and left in the composer, never cleared. While a response streams,
    /// only `/quit`, `/help` and a bare `/context` run.
    pub fn submit(&mut self) {
        if self.overlay.is_some() {
            return;
        }
        let text = if self.slash_open() {
            match self.slash_filtered().get(self.slash_selected) {
                Some(command) => command.name.to_string(),
                None => return,
            }
        } else {
            self.composer.trim().to_string()
        };
        if self.streaming && !matches!(text.as_str(), "/quit" | "/help" | "/context") {
            return;
        }
        if text.is_empty() {
            return;
        }
        if text.len() > crate::app::MAX_COMPOSER_BYTES {
            self.push_error("message exceeds the 1 MiB composer limit".into());
            return;
        }
        if text.starts_with('/') {
            let word = text
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches(':')
                .to_ascii_lowercase();
            if SLASH_COMMANDS.iter().any(|command| command.name == word) {
                self.composer.clear();
                self.cursor = 0;
                self.history_nav = None;
                self.run_command(&text);
                return;
            }
            if !word[1..].contains('/') {
                self.push_error(format!(
                    "unknown command: {word} — try /help (your text is still in the composer)"
                ));
                return;
            }
        }
        if self.config.model.trim().is_empty() {
            self.open_models();
            return;
        }
        let model_check = self
            .config
            .find_provider(&self.config.provider)
            .ok_or_else(|| "the selected provider is unavailable".to_string())
            .and_then(|provider| {
                let model = &self.config.model;
                let effort = self.config.reasoning_effort;
                validate_model_id(provider.kind, model, effort)
                    .and_then(|()| validate_effort(provider.kind, model, effort))
                    .map_err(|failure| match failure {
                        crate::api::types::Failure::Fatal(message) => message,
                        other => format!("model is unavailable: {other:?}"),
                    })
            });
        if let Err(error) = model_check {
            self.push_error(error);
            return;
        }
        if let Err(error) = self.check_api_key() {
            self.push_error(error.to_string());
            return;
        }
        self.composer.clear();
        self.cursor = 0;
        self.history_nav = None;
        self.prompt_history.push(text.clone());
        self.cells.push(Cell::User(text.clone()));
        let saved = self.sessions.add_message("user", text);
        self.report_save(saved);
        self.begin_work();
        if let Err(error) = self.start_stream() {
            self.work_run = None;
            self.push_error(error.to_string());
        }
    }

    fn run_command(&mut self, text: &str) {
        let mut parts = text.splitn(2, char::is_whitespace);
        let command = parts
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(':')
            .to_ascii_lowercase();
        let argument = parts.next().unwrap_or("").trim().to_string();
        match command.as_str() {
            "/help" => self.overlay = Some(Overlay::Shortcuts),
            "/new" => self.new_chat(),
            "/context" => self.configure_context(&argument),
            "/compact" => {
                if let Err(error) = self.start_context_stream(Some(argument)) {
                    self.push_error(error.to_string());
                }
            }
            "/history" => self.open_history(),
            "/code" => self.open_code(),
            "/agent" => {
                self.sandbox.toggle_agent();
                self.push_notice(if !self.sandbox.agent_enabled {
                    "Agent off · all tools disabled".into()
                } else if !self.sandbox.config.enabled {
                    "Agent on · sandbox disabled by configuration · all tools off".into()
                } else if !self.sandbox.has_target() {
                    "Agent on · select a workspace with /sandbox <path> to enable tools".into()
                } else {
                    "Agent on".into()
                });
            }
            "/network" => {
                match argument.to_ascii_lowercase().as_str() {
                    "" => {}
                    "ask" => self.sandbox.network_requests = true,
                    "off" => self.sandbox.network_requests = false,
                    _ => {
                        self.push_error("Use /network ask or /network off".into());
                        return;
                    }
                }
                self.push_network_status();
            }
            "/web" => {
                if !argument.is_empty() {
                    self.push_error("use /web without arguments to toggle web tools".into());
                    return;
                }
                self.sandbox.web_enabled = !self.sandbox.web_enabled;
                self.push_web_status();
            }
            "/permissions" => {
                if argument.is_empty() {
                    self.open_permissions();
                } else if let Some(mode) = PermissionMode::parse(&argument) {
                    self.set_permission_mode(mode);
                } else {
                    self.push_error(
                        "Use /permissions to choose a mode, or specify read-only, ask or auto"
                            .into(),
                    );
                }
            }
            "/sandbox" => {
                if !argument.is_empty() {
                    if let Err(error) = self.set_sandbox_target(&argument) {
                        self.push_error(error);
                        return;
                    }
                }
                self.push_sandbox_status();
            }
            "/model" => {
                if argument.is_empty() {
                    self.open_models();
                } else {
                    // Resolve against the cached model list when one is
                    // available (exact, unique prefix or unique suffix);
                    // anything else is set exactly as typed.
                    let model = self.lookup_model(&argument);
                    self.choose_model(&model);
                }
            }
            "/effort" => {
                if argument.is_empty() {
                    self.open_effort();
                    return;
                }
                let effort = match argument.to_ascii_lowercase().as_str() {
                    "auto" => ReasoningEffort::Auto,
                    "off" => ReasoningEffort::Off,
                    "low" => ReasoningEffort::Low,
                    "medium" => ReasoningEffort::Medium,
                    "high" => ReasoningEffort::High,
                    "xhigh" => ReasoningEffort::XHigh,
                    "max" => ReasoningEffort::Max,
                    other => {
                        self.push_error(format!(
                            "unknown reasoning effort: '{other}' — use /effort auto, off, low, medium, high, xhigh or max"
                        ));
                        return;
                    }
                };
                self.config.reasoning_effort = effort;
                self.push_notice(format!(
                    "reasoning effort set to {}",
                    self.config.reasoning_effort.as_str()
                ));
            }
            "/provider" => {
                if argument.is_empty() {
                    self.open_providers();
                } else {
                    if let Some(p) = self.config.find_provider(&argument) {
                        self.set_active_provider(&p.id);
                    } else {
                        let available = self
                            .config
                            .providers()
                            .iter()
                            .map(|p| p.id.clone())
                            .collect::<Vec<_>>()
                            .join(", ");
                        self.push_error(format!(
                            "unknown provider: '{argument}' — available: {available}"
                        ));
                    }
                }
            }
            "/quit" => {
                if self.streaming && !self.is_stopping_tool() {
                    self.interrupt();
                }
                self.should_quit = true;
            }
            // `submit` only dispatches names from `SLASH_COMMANDS`.
            _ => {}
        }
    }

    pub(super) fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.sandbox.set_mode(mode);
        self.push_notice(format!(
            "{} · {} {}",
            mode.label(),
            mode.description(),
            self.sandbox.shell_label()
        ));
    }

    pub fn set_sandbox_target(&mut self, raw: &str) -> Result<(), String> {
        let previous = self.sandbox.config.workspace_root.clone();
        let path = self
            .sandbox
            .set_target(raw)
            .map_err(|error| error.to_string())?;
        if path != previous {
            self.shell_probe = None;
        }
        self.config.sandbox.workspace_root = path.display().to_string();
        Ok(())
    }

    /// Start or collect the bounded capability check without waiting on the UI thread.
    pub async fn poll_shell(&mut self) -> bool {
        if !self.sandbox.tools_enabled()
            || !self.sandbox.config.allow_shell
            || self.sandbox.config.permission_mode == PermissionMode::ReadOnly
        {
            self.shell_probe = None;
            return false;
        }
        if let Some(probe) = &mut self.shell_probe {
            if !probe.task.is_finished() {
                return false;
            }
            self.sandbox.shell = (&mut probe.task)
                .await
                .unwrap_or_else(|_| ShellStatus::Blocked("Protection check failed".into()));
            self.shell_probe = None;
            self.report_shell_failure();
            return true;
        }
        if self.sandbox.shell == ShellStatus::Unchecked {
            let workspace = self.sandbox.config.workspace_root.clone();
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = cancel.clone();
            let task = tokio::task::spawn_blocking(move || os_isolation::probe(&workspace, &flag));
            self.shell_probe = Some(ShellProbe { task, cancel });
        }
        false
    }

    pub(super) fn report_shell_failure(&mut self) {
        match &self.sandbox.shell {
            ShellStatus::Blocked(reason) => {
                let problem = if reason.starts_with("Network isolation failed") {
                    "Network isolation failed"
                } else {
                    "Protection failed"
                };
                self.push_error(format!(
                    "Shell blocked. {problem}. Permitted file tools still work. See /sandbox."
                ));
            }
            ShellStatus::Available {
                network_error: Some(_),
            } => self.push_error(
                "Shell network requests blocked. Offline commands still work. See /sandbox.".into(),
            ),
            _ => {}
        }
    }

    fn push_sandbox_status(&mut self) {
        let sandbox = &self.sandbox;
        let workspace = if sandbox.has_target() {
            sandbox.config.workspace_root.display().to_string()
        } else {
            "No workspace · /sandbox <path>".into()
        };
        let backend = sandbox.config.os_isolation.backend();
        let mode = sandbox.config.permission_mode.label();
        let shell = sandbox.shell_label();
        let network = if sandbox.network_requests {
            "ask"
        } else {
            "off"
        };
        let web = if sandbox.offers(ToolKind::Web) {
            "ask"
        } else {
            "off"
        };
        let timeout = sandbox.config.effective_shell_timeout().as_secs();
        let detail = match &sandbox.shell {
            ShellStatus::Blocked(reason) |
            ShellStatus::Available { network_error: Some(reason) } => format!(" · {reason}. Reselect the workspace to check again."),
            ShellStatus::FullAccess => " · Each command needs an explicit network request and approval. It can access all your files and the network.".into(),
            _ => String::new(),
        };
        self.push_notice(format!("{workspace} · {mode} · {shell} · {backend} · {timeout}s · network {network} · web {web}{detail}"));
    }

    fn push_network_status(&mut self) {
        let state = if self.sandbox.network_requests {
            "ask · approval per command"
        } else {
            "off · requests forbidden"
        };
        self.push_notice(format!(
            "Shell network {state}. {}. Web tools and model connections are separate.",
            self.sandbox.shell_label()
        ));
    }

    fn push_web_status(&mut self) {
        let message = if !self.sandbox.web_enabled {
            "Web off · /web to enable".into()
        } else if let Decision::Deny(reason) = self.sandbox.decision(ToolKind::Web, false) {
            format!("Web on, but {reason}")
        } else {
            "Web on · Approve each Bing search or public HTTPS fetch. Queries, URLs and results are saved in this chat.".into()
        };
        self.push_notice(message);
    }

    pub fn new_chat(&mut self) {
        if self.streaming {
            self.push_error("interrupt the current run before starting a new conversation".into());
            return;
        }
        if self.sessions.current().messages.is_empty() {
            self.push_notice("already in a new conversation".into());
            return;
        }
        let saved = self.sessions.new_session();
        self.sandbox.reset_chat();
        self.rebuild_cells();
        self.report_save(saved);
        self.scroll_from_bottom = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::config::Config;
    use crate::session::manager::SessionManager;

    fn test_app() -> App {
        App::new(Config::default(), SessionManager::for_tests())
    }

    #[test]
    fn context_command_shows_status_locally_without_writing_config() {
        let mut app = test_app();
        app.config.api_key = None;
        app.config.context_window = Some(65536);
        app.config.config_path = Some(std::env::temp_dir().join(format!(
            "chat-tui-context-status-{}.json",
            std::process::id()
        )));
        app.composer = "/context".into();
        app.submit();
        assert!(
            matches!(app.cells.last(), Some(Cell::Notice(text)) if text.contains("/65536") && text.contains("/context <tokens>"))
        );
        assert!(!app.config.config_path.as_ref().unwrap().exists());
        assert!(!app.streaming);
        assert!(app.sessions.current().messages.is_empty());
        app.composer = "/conte".into();
        assert_eq!(
            app.slash_filtered()
                .iter()
                .map(|command| command.name)
                .collect::<Vec<_>>(),
            vec!["/context"]
        );
    }

    #[test]
    fn missing_api_key_preserves_unsent_draft() {
        for key in [None, Some("  ".into())] {
            let mut app = test_app();
            app.config.set_provider("openai").unwrap();
            app.config.model = "fixture".into();
            app.config.api_key = key;
            app.set_composer_text("keep this draft".into());

            app.submit();

            assert_eq!(app.composer, "keep this draft");
            assert_eq!(app.cursor, app.composer.len());
            assert!(app.prompt_history.is_empty());
            assert!(app.sessions.current().messages.is_empty());
            assert!(!app.streaming);
            assert!(
                matches!(app.cells.last(), Some(Cell::Error(error)) if error.contains("OPENAI_API_KEY is not configured"))
            );
        }
    }

    #[test]
    fn rewritten_model_id_preserves_unsent_draft() {
        let mut app = test_app();
        app.config.set_provider("openai").unwrap();
        app.config.model = "custom-high".into();
        app.config.api_key = Some("fake".into());
        app.config.reasoning_effort = ReasoningEffort::Auto;
        app.set_composer_text("keep this draft".into());

        app.submit();

        assert_eq!(app.composer, "keep this draft");
        assert!(app.sessions.current().messages.is_empty());
        assert!(matches!(app.cells.last(), Some(Cell::Error(error)) if error.contains("model ID")));
    }

    #[test]
    fn unsupported_effort_after_provider_switch_preserves_unsent_draft() {
        let config = Config {
            provider: "gemini".into(),
            model: "gemini-2.5-pro".into(),
            reasoning_effort: ReasoningEffort::Off,
            ..Config::default()
        };
        let mut app = App::new(config, SessionManager::for_tests());
        app.composer = "continue this task".into();

        app.submit();

        assert_eq!(app.composer, "continue this task");
        assert!(app.sessions.current().messages.is_empty());
        assert!(!app.streaming);
        assert!(
            matches!(app.cells.last(), Some(Cell::Error(error)) if error.contains("unsupported"))
        );
    }

    #[test]
    fn context_command_saves_the_window_and_updates_the_footer() {
        let mut app = test_app();
        let root =
            std::env::temp_dir().join(format!("chat-tui-context-command-{}", std::process::id()));
        let path = root.join("config.json");
        app.config.config_path = Some(path.clone());
        app.config.context.model_windows.insert(
            format!("{}/{}", app.config.provider, app.config.model),
            32768,
        );
        app.composer = "/context 65536".into();
        app.submit();
        assert_eq!(app.config.context_window, Some(65536));
        assert!(app.context_summary().contains("/65536"));
        assert!(!app.context_summary().contains("assumed"));
        assert!(
            matches!(app.cells.last(), Some(Cell::Notice(text)) if text.contains("65536") && text.contains("saved"))
        );
        let reloaded: Config = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(reloaded.context_window, Some(65536));
        assert!(!app.streaming);
        assert!(app.sessions.current().messages.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_command_rejects_invalid_values_without_changing_the_window() {
        let mut app = test_app();
        app.config.context_window = Some(32768);
        for value in [
            "0",
            "-1",
            "1000",
            "11000",
            "1.5",
            "abc",
            "65536 extra",
            "9999999999999999999999999999999999",
        ] {
            app.composer = format!("/context {value}");
            app.submit();
            assert_eq!(app.config.context_window, Some(32768));
            assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
            assert!(app.sessions.current().messages.is_empty());
        }
    }

    #[test]
    fn context_command_reports_save_failure_without_updating_the_footer() {
        let mut app = test_app();
        app.config.context_window = Some(32768);
        let path =
            std::env::temp_dir().join(format!("chat-tui-context-fail-{}", std::process::id()));
        std::fs::write(&path, "not a directory").unwrap();
        app.config.config_path = Some(path.join("config.json"));
        app.composer = "/context 65536".into();
        app.submit();
        assert_eq!(app.config.context_window, Some(32768));
        assert!(app.context_summary().contains("/32768"));
        assert!(
            matches!(app.cells.last(), Some(Cell::Error(text)) if text.contains("saving context window"))
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn compact_command_is_local_and_does_not_append_a_user_message() {
        let mut app = test_app();
        app.config.api_key = None;
        app.set_composer_text("/compact preserve test failures".into());
        app.submit();
        assert!(app.sessions.current().messages.is_empty());
        assert!(app
            .cells
            .iter()
            .any(|cell| matches!(cell,Cell::Error(text) if text.contains("not configured"))));
        assert!(SLASH_COMMANDS
            .iter()
            .any(|command| command.name == "/compact"));
    }

    #[test]
    fn submit_routes_slash_commands() {
        let mut app = test_app();
        app.composer = "/model test-model".into();
        app.submit();
        assert_eq!(app.config.model, "test-model");
        assert!(matches!(app.cells.last(), Some(Cell::Notice(_))));
        assert!(app.composer.is_empty());
    }

    #[test]
    fn redesign_loads_modes_without_widening_legacy_restrictions() {
        for (settings, mode, shell) in [
            (r#"{}"#, "ask", true),
            (r#"{"auto_approve":false}"#, "ask", false),
            (r#"{"auto_approve":true}"#, "auto", true),
            (
                r#"{"auto_approve":true,"allow_shell":false}"#,
                "auto",
                false,
            ),
            (r#"{"permission_mode":"read-only"}"#, "read-only", true),
            (r#"{"permission_mode":"readonly"}"#, "read-only", true),
            (
                r#"{"permission_mode":"ask","auto_approve":false}"#,
                "ask",
                true,
            ),
            (
                r#"{"permission_mode":"auto","allow_shell":false}"#,
                "auto",
                false,
            ),
            (r#"{"permission_mode":"workspace-write"}"#, "auto", false),
            (r#"{"permission_mode":"ask-before-write"}"#, "ask", false),
            (r#"{"permission_mode":"ask-before-shell"}"#, "ask", true),
            (r#"{"permission_mode":"FULL-AUTO"}"#, "auto", true),
            (r#"{"permission_mode":"fullauto"}"#, "auto", true),
            (r#"{"permission_mode":"unknown"}"#, "read-only", true),
        ] {
            let config = serde_json::from_str(&format!(r#"{{"sandbox":{settings}}}"#)).unwrap();
            let mut app = App::new(config, SessionManager::for_tests());
            assert_eq!(
                app.sandbox.config.permission_mode.as_str(),
                mode,
                "{settings}"
            );
            assert_eq!(app.sandbox.config.allow_shell, shell, "{settings}");
            if settings.contains("unknown") {
                assert!(app
                    .cells
                    .iter()
                    .any(|cell| matches!(cell, Cell::Error(text) if text.contains("Read Only"))));
            }
            if settings.contains("ask-before-shell") {
                assert!(app
                    .cells
                    .iter()
                    .any(|cell| matches!(cell, Cell::Notice(text) if text.contains("edit"))));
            }
            app.run_command("/permissions auto");
            assert_eq!(app.sandbox.config.allow_shell, shell, "{settings}");
        }
    }

    #[test]
    fn permissions_command_completes_and_opens_without_changing_the_mode() {
        let mut app = test_app();
        app.sandbox.set_mode(PermissionMode::Auto);
        app.composer = "/perm".into();
        app.accept_slash();
        assert_eq!(app.composer, "/permissions ");
        app.submit();
        assert_eq!(app.overlay, Some(Overlay::Permissions { selected: 2 }));
        assert!(app.composer.is_empty());
        assert!(app.cells.is_empty());
        assert_eq!(app.sandbox.config.permission_mode, PermissionMode::Auto);
        assert!(app.sessions.current().messages.is_empty());
        assert!(!SLASH_COMMANDS.iter().any(|cmd| cmd.name == "/approve"));
    }

    #[test]
    fn permissions_command_accepts_direct_modes_and_resets_on_chat_or_workspace_change() {
        let mut app = test_app();
        for (argument, mode) in [
            ("auto", "auto"),
            ("read-only", "read-only"),
            ("manual", "ask"),
            ("readonly", "read-only"),
            ("ask", "ask"),
            ("AUTO", "auto"),
        ] {
            app.composer = format!("/permissions {argument}");
            app.submit();
            assert_eq!(app.sandbox.config.permission_mode.as_str(), mode);
            assert!(app.overlay.is_none());
        }
        app.sessions.add_message("user", "hello").unwrap();
        app.new_chat();
        assert_eq!(app.sandbox.config.permission_mode.as_str(), "ask");
        app.run_command("/permissions read-only");
        app.set_sandbox_target(std::env::temp_dir().to_str().unwrap())
            .unwrap();
        assert_eq!(app.sandbox.config.permission_mode.as_str(), "ask");
    }

    #[test]
    fn network_command_reports_and_sets_request_policy() {
        let mut app = test_app();
        for (command, requests) in [
            ("/network", true),
            ("/network off", false),
            ("/network", false),
            ("/network ask", true),
            ("/network on", true),
        ] {
            app.run_command(command);
            assert_eq!(app.sandbox.network_requests, requests);
            assert!(!app.sandbox.web_enabled);
        }
        assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
    }

    #[test]
    fn slash_popup_filters_by_prefix() {
        let mut app = test_app();
        app.composer = "/m".into();
        let names: Vec<&str> = app.slash_filtered().iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["/model"]);
        app.composer = "/model something".into();
        assert!(!app.slash_open());
    }

    #[test]
    fn effort_command_shows_and_sets_supported_values() {
        let mut app = test_app();
        app.composer = "/effort".into();
        app.submit();
        assert!(matches!(app.overlay, Some(Overlay::Effort { selected: 0 })));
        app.apply_selected_effort();
        assert!(app.overlay.is_none());

        for (argument, effort) in [
            ("AUTO", ReasoningEffort::Auto),
            ("off", ReasoningEffort::Off),
            ("low", ReasoningEffort::Low),
            ("medium", ReasoningEffort::Medium),
            ("xhigh", ReasoningEffort::XHigh),
            ("max", ReasoningEffort::Max),
            ("high", ReasoningEffort::High),
        ] {
            app.composer = format!("/effort {argument}");
            app.submit();
            assert_eq!(app.config.reasoning_effort, effort);
            assert!(matches!(
                app.cells.last(),
                Some(Cell::Notice(text)) if text.contains(effort.as_str())
            ));
        }

        app.composer = "/effort extreme".into();
        app.submit();
        assert_eq!(app.config.reasoning_effort, ReasoningEffort::High);
        assert!(
            matches!(app.cells.last(), Some(Cell::Error(text)) if text.contains("unknown reasoning effort"))
        );
    }

    #[test]
    fn slash_popup_suggests_effort_command() {
        let mut app = test_app();
        app.composer = "/eff".into();
        let names: Vec<&str> = app
            .slash_filtered()
            .iter()
            .map(|command| command.name)
            .collect();
        assert_eq!(names, vec!["/effort"]);
    }

    #[test]
    fn unknown_command_is_reported_not_sent() {
        let mut app = test_app();
        app.composer = "/nope".into();
        app.submit();
        assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
        assert!(app.sessions.current().messages.is_empty());
        // The mistyped text is kept so it can be fixed, not retyped.
        assert_eq!(app.composer, "/nope");
    }

    #[tokio::test]
    async fn a_message_starting_with_a_path_is_sent_not_treated_as_a_command() {
        let mut app = test_app();
        app.config.model = "test".into();
        app.config.api_key = Some("fixture".into());
        app.config.base_url = "http://127.0.0.1:9/v1".into();
        app.composer = "/usr/bin/foo is broken".into();
        app.submit();
        let messages = &app.sessions.current().messages;
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "/usr/bin/foo is broken");
        assert!(app.composer.is_empty());
        app.interrupt();
    }

    #[test]
    fn quit_help_and_context_work_while_a_response_streams() {
        let mut app = test_app();
        app.streaming = true;
        app.composer = "/help".into();
        app.submit();
        assert_eq!(app.overlay, Some(Overlay::Shortcuts));
        app.overlay = None;

        // Other commands and messages wait for the stream, text kept.
        app.composer = "/new".into();
        app.submit();
        assert_eq!(app.composer, "/new");
        app.composer = "next question".into();
        app.submit();
        assert_eq!(app.composer, "next question");
        assert!(app.sessions.current().messages.is_empty());

        app.composer = "/quit".into();
        app.submit();
        assert!(app.should_quit);
    }

    #[test]
    fn slash_model_argument_sets_directly_and_resolves() {
        let mut app = test_app();
        app.models.ids = vec!["AcmeAI/acme-model-1".into(), "OtherOrg/other-model".into()];
        // Exact match, case-insensitive.
        app.composer = "/model acmeai/acme-model-1".into();
        app.submit();
        assert_eq!(app.config.model, "AcmeAI/acme-model-1");
        // Unique suffix shorthand.
        app.composer = "/model acme-model-1".into();
        app.submit();
        assert_eq!(app.config.model, "AcmeAI/acme-model-1");
        // Unknown → set exactly as typed.
        app.composer = "/model totally/unknown".into();
        app.submit();
        assert_eq!(app.config.model, "totally/unknown");
        assert!(matches!(app.cells.last(), Some(Cell::Notice(_))));
    }

    #[test]
    fn submit_routes_provider_slash_command() {
        let mut app = test_app();
        // Gateways are declared as custom providers.
        app.config
            .custom_providers
            .push(crate::config::CustomProvider {
                protocol: Default::default(),
                api_type: Default::default(),
                id: "acme".into(),
                name: Some("Acme".into()),
                base_url: "https://api.acme.example/v1".into(),
                api_key: None,
                model: Some("acme-model-9".into()),
            });
        app.composer = "/provider acme".into();
        app.submit();
        assert_eq!(app.config.provider, "acme");
        assert_eq!(app.config.base_url, "https://api.acme.example/v1");
        assert_eq!(app.config.model, "acme-model-9");
        assert!(matches!(app.cells.last(), Some(Cell::Notice(_))));
        assert!(app.composer.is_empty());
    }

    #[test]
    fn unknown_provider_reports_error() {
        let mut app = test_app();
        app.composer = "/provider unknown_prov".into();
        app.submit();
        assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
    }

    #[test]
    fn agent_toggle_works() {
        let mut app = test_app();
        let initial = app.sandbox.agent_enabled;
        app.composer = "/agent".into();
        app.submit();
        assert_ne!(app.sandbox.agent_enabled, initial);
        assert!(matches!(app.cells.last(), Some(Cell::Notice(_))));
    }

    #[test]
    fn agent_without_a_workspace_shows_next_step_without_backend_details() {
        let mut app = test_app();
        app.sandbox.agent_enabled = false;
        app.run_command("/agent");
        let backend = app.sandbox.config.os_isolation.backend();
        assert!(matches!(app.cells.last(), Some(Cell::Notice(text))
            if text.contains("/sandbox <path>") && !text.contains(backend)));
    }

    #[test]
    fn invalid_approval_and_isolation_fail_closed() {
        let config = serde_json::from_str(r#"{"sandbox":{"os_isolation":"unknown"}}"#).unwrap();
        let mut app = App::new(config, SessionManager::for_tests());
        assert!(matches!(app.sandbox.shell, ShellStatus::Blocked(_)));
        assert!(
            matches!(app.cells.last(), Some(Cell::Error(text)) if text.contains("os_isolation"))
        );
        app.run_command("/permissions sometimes");
        assert_eq!(app.sandbox.config.permission_mode, PermissionMode::Ask);
        assert!(app.overlay.is_none());
        assert!(
            matches!(app.cells.last(), Some(Cell::Error(text)) if text.contains("/permissions"))
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn blocked_shell_keeps_files_available_and_can_be_rechecked() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        let root = std::env::temp_dir().join(format!("chatTUI-probe-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        app.set_sandbox_target(root.to_str().unwrap()).unwrap();
        app.sandbox.shell =
            ShellStatus::Blocked("Network isolation failed. backend diagnostic".into());
        app.report_shell_failure();
        assert!(
            matches!(app.cells.last(), Some(crate::app::Cell::Error(text)) if text.contains("Network isolation failed") && !text.contains("backend diagnostic"))
        );
        assert!(app.sandbox.offers(ToolKind::Write));
        assert!(!app.sandbox.offers(ToolKind::Shell));
        app.run_command("/sandbox");
        assert!(
            matches!(app.cells.last(), Some(crate::app::Cell::Notice(text)) if text.contains("backend diagnostic") && text.contains("Ask First"))
        );
        app.set_sandbox_target(root.to_str().unwrap()).unwrap();
        assert_eq!(app.sandbox.shell, ShellStatus::Unchecked);
        assert!(!app.poll_shell().await);
        assert!(app.shell_probe.is_some());
        let sub = root.join("changed");
        std::fs::create_dir(&sub).unwrap();
        app.set_sandbox_target(sub.to_str().unwrap()).unwrap();
        assert!(app.shell_probe.is_none());
        assert_eq!(app.sandbox.shell, ShellStatus::Unchecked);
        app.sandbox.toggle_agent();
        assert!(!app.poll_shell().await);
        assert!(app.shell_probe.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sandbox_status_does_not_default_to_crate_root() {
        let app = test_app();
        assert!(!app.sandbox.has_target());
        let crate_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert_ne!(app.sandbox.config.workspace_root, crate_root);
    }

    #[test]
    fn sandbox_command_sets_explicit_target() {
        let mut app = test_app();
        let dir = std::env::temp_dir().join(format!("chatTUI_cmd_dst_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        app.composer = format!("/sandbox {}", dir.display());
        app.submit();
        assert!(app.sandbox.has_target());
        let root = app.sandbox.config.workspace_root.canonicalize().unwrap();
        let expected = dir.canonicalize().unwrap();
        assert_eq!(root, expected);
        let crate_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .canonicalize()
            .unwrap();
        assert_ne!(root, crate_root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sandbox_colon_syntax_sets_target() {
        let mut app = test_app();
        let dir = std::env::temp_dir().join(format!("chatTUI_cmd_colon_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        app.composer = format!("/sandbox: {}", dir.display());
        app.submit();
        assert!(app.sandbox.has_target());
        assert_eq!(
            app.sandbox.config.workspace_root.canonicalize().unwrap(),
            dir.canonicalize().unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
