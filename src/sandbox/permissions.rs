//! The same capability decision gates advertisement, review and execution.

use super::{
    os_isolation::{OsIsolation, ShellStatus},
    Sandbox,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Write,
    Edit,
    Shell,
    Web,
}

impl ToolKind {
    pub fn from_tool_name(name: &str) -> Option<Self> {
        match name {
            "read_file" | "list_files" => Some(Self::Read),
            "write_file" => Some(Self::Write),
            "edit_file" => Some(Self::Edit),
            "bash" => Some(Self::Shell),
            "web_search" | "fetch_url" => Some(Self::Web),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionMode {
    ReadOnly,
    #[default]
    Ask,
    Auto,
}

impl PermissionMode {
    pub const ALL: [Self; 3] = [Self::ReadOnly, Self::Ask, Self::Auto];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" => Some(Self::ReadOnly),
            "ask" | "manual" => Some(Self::Ask),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Ask => "ask",
            Self::Auto => "auto",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read Only",
            Self::Ask => "Ask First",
            Self::Auto => "Auto",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read and list permitted project files only.",
            Self::Ask => {
                "Review writes, edits and commands. Shell commands can change workspace files."
            }
            Self::Auto => {
                "Run protected offline commands and change files automatically. Network, web and Full Access always ask."
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask,
    Deny(&'static str),
}

impl Sandbox {
    pub fn tools_enabled(&self) -> bool {
        self.agent_enabled && self.config.enabled && self.has_target()
    }

    /// A network request is a different capability from an offline command.
    /// Paths and chat grants are checked only after resolving the actual file.
    pub fn decision(&self, kind: ToolKind, network: bool) -> Decision {
        use Decision::*;
        if !self.tools_enabled() {
            return Deny("agent tools are disabled or no workspace is selected");
        }
        if kind == ToolKind::Read {
            return Allow;
        }
        if self.config.permission_mode == PermissionMode::ReadOnly {
            return Deny("read-only mode only permits reading project files");
        }
        if kind == ToolKind::Web {
            return if self.web_enabled {
                Ask
            } else {
                Deny("web tools are disabled — use /web")
            };
        }
        if kind == ToolKind::Shell {
            if !self.config.allow_shell {
                return Deny("shell disabled by configuration (allow_shell or legacy mode)");
            }
            if network && !self.network_requests {
                return Deny("shell network is off — /network off forbids requests");
            }
            match &self.shell {
                ShellStatus::Unchecked => return Deny("shell protection has not been checked"),
                ShellStatus::Blocked(_) => return Deny("shell blocked — see /sandbox"),
                ShellStatus::FullAccess if self.config.os_isolation != OsIsolation::Off => {
                    return Deny("Full Access requires explicit isolation off");
                }
                ShellStatus::Available { .. } if self.config.os_isolation != OsIsolation::Auto => {
                    return Deny("shell isolation setting changed — check protection again");
                }
                ShellStatus::FullAccess if !network => {
                    return Deny("Full Access requires an explicit network request and reason");
                }
                ShellStatus::Available {
                    network_error: Some(_),
                } if network => {
                    return Deny("shell network requests blocked — see /sandbox");
                }
                _ => {}
            }
            if network {
                return Ask;
            }
        }
        match self.config.permission_mode {
            PermissionMode::Auto => Allow,
            _ => Ask,
        }
    }

    pub fn offers(&self, kind: ToolKind) -> bool {
        let network = kind == ToolKind::Shell && self.shell == ShellStatus::FullAccess;
        !matches!(self.decision(kind, network), Decision::Deny(_))
    }
}

#[cfg(test)]
mod tests {
    use super::Decision::*;
    use super::ToolKind::*;
    use super::*;

    #[test]
    fn all_permission_rows_and_disabled_states() {
        let mut sandbox = Sandbox::with_root(std::env::temp_dir());
        sandbox.web_enabled = true;
        sandbox.shell = ShellStatus::Available {
            network_error: None,
        };
        let actions = [
            (Read, false),
            (Write, false),
            (Edit, false),
            (Shell, false),
            (Shell, true),
            (Web, false),
        ];
        for (mode, expected) in [
            (
                PermissionMode::ReadOnly,
                ["allow", "deny", "deny", "deny", "deny", "deny"],
            ),
            (
                PermissionMode::Ask,
                ["allow", "ask", "ask", "ask", "ask", "ask"],
            ),
            (
                PermissionMode::Auto,
                ["allow", "allow", "allow", "allow", "ask", "ask"],
            ),
        ] {
            sandbox.config.permission_mode = mode;
            for ((kind, network), expected) in actions.into_iter().zip(expected) {
                let result = match sandbox.decision(kind, network) {
                    Allow => "allow",
                    Ask => "ask",
                    Deny(_) => "deny",
                };
                assert_eq!(result, expected, "{mode:?} {kind:?} {network}");
                assert_eq!(sandbox.offers(kind), result != "deny");
            }
        }
        sandbox.config.allow_shell = false;
        for (kind, network) in actions {
            assert_eq!(
                matches!(sandbox.decision(kind, network), Deny(_)),
                kind == Shell
            );
        }
        sandbox.config.allow_shell = true;
        for gate in 0..3 {
            let mut disabled = sandbox.clone();
            match gate {
                0 => disabled.agent_enabled = false,
                1 => disabled.config.enabled = false,
                _ => disabled.config.workspace_root.clear(),
            }
            for (kind, network) in actions {
                assert!(matches!(disabled.decision(kind, network), Deny(_)));
                assert!(!disabled.offers(kind));
            }
        }
    }

    #[test]
    fn shell_status_never_grants_permission() {
        let mut sandbox = Sandbox::with_root(std::env::temp_dir());
        sandbox.config.permission_mode = PermissionMode::Auto;
        for state in [
            ShellStatus::Unchecked,
            ShellStatus::Blocked("missing".into()),
        ] {
            sandbox.shell = state;
            assert!(!sandbox.offers(Shell));
            assert_eq!(sandbox.decision(Write, false), Allow);
        }
        sandbox.shell = ShellStatus::Available {
            network_error: Some("network blocked".into()),
        };
        assert_eq!(sandbox.decision(Shell, false), Allow);
        assert!(matches!(sandbox.decision(Shell, true), Deny(_)));
        sandbox.config.os_isolation = OsIsolation::Off;
        assert!(matches!(sandbox.decision(Shell, false), Deny(_)));
        sandbox.shell = ShellStatus::FullAccess;
        assert!(matches!(sandbox.decision(Shell, false), Deny(_)));
        assert_eq!(sandbox.decision(Shell, true), Ask);
        sandbox.network_requests = false;
        assert!(!sandbox.offers(Shell));
        assert!(matches!(sandbox.decision(Shell, true), Deny(_)));
    }
}
