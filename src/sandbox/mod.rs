//! Workspace file tools, scoped approvals and supervised shell execution.
//! Protected commands require the OS wrapper. Only an explicit Full Access
//! request can use the unwrapped shell, and only after one-command approval.

pub mod os_isolation;
pub mod permissions;
mod review;

pub use review::{Approval, Review, ToolOutcome};

#[cfg(test)]
use crate::api::types::ToolCall;
use crate::sandbox::os_isolation::{OsIsolation, ShellStatus};
use crate::sandbox::permissions::PermissionMode;
use anyhow::{anyhow, ensure, Context, Result};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Arc};
use std::time::Duration;
use tokio::fs;
use tokio::io::AsyncReadExt;

pub const DEFAULT_SHELL_TIMEOUT_SECS: u64 = 300;
/// Lower bound for the enforced shell timeout so a tool call can never be
/// configured (or tricked) into blocking forever.
pub const MIN_SHELL_TIMEOUT_SECS: u64 = 1;
/// Tool output larger than this is truncated before it reaches the model.
const MAX_TOOL_OUTPUT_BYTES: usize = 20_000;
const MAX_DIRECTORY_ENTRIES: usize = 1_000;
static FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Default line window for ranged reads. Reading files window by window
/// keeps a 10,000-line file from flooding the conversation context — the
/// model pages through it instead of swallowing it whole.
pub const DEFAULT_READ_LIMIT: usize = 250;
/// Hard cap on a single read window.
pub const MAX_READ_LIMIT: usize = 1_000;
/// Display cap for one source line; minified files must not blow the
/// output budget on a single line.
const MAX_LINE_DISPLAY_CHARS: usize = 1_000;

#[derive(Debug, Clone)]
pub struct SandboxConfig {
    pub enabled: bool,
    pub workspace_root: PathBuf,
    pub allow_shell: bool,
    pub max_file_size: usize, // bytes for read_file and edit_file
    /// Hard timeout for the `bash` tool; enforced by killing the command's
    /// process group. Clamped to at least [`MIN_SHELL_TIMEOUT_SECS`].
    pub shell_timeout: Duration,
    /// Application-level permission mode (see [`permissions`]).
    pub permission_mode: PermissionMode,
    pub os_isolation: OsIsolation,
    /// Extra sensitive file names/suffixes (from config.json) appended to
    /// the built-in sensitive-file policy. An entry starting with `.` is a
    /// suffix match, anything else an exact (case-insensitive) name match.
    pub extra_sensitive_names: Vec<String>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            // Empty means unset: never fall back to process cwd / this crate.
            workspace_root: PathBuf::new(),
            allow_shell: true,
            max_file_size: 1024 * 1024, // 1MB
            shell_timeout: Duration::from_secs(DEFAULT_SHELL_TIMEOUT_SECS),
            permission_mode: PermissionMode::Ask,
            os_isolation: OsIsolation::Auto,
            extra_sensitive_names: Vec::new(),
        }
    }
}

impl SandboxConfig {
    /// The timeout actually enforced by the `bash` tool — never zero.
    pub fn effective_shell_timeout(&self) -> Duration {
        if self.shell_timeout.is_zero() {
            Duration::from_secs(MIN_SHELL_TIMEOUT_SECS)
        } else {
            self.shell_timeout
        }
    }
}

#[derive(Debug, Clone)]
pub struct Sandbox {
    pub config: SandboxConfig,
    pub agent_enabled: bool,
    pub web_enabled: bool,
    /// Whether a model may ask for network access. No command inherits it.
    pub network_requests: bool,
    pub shell: ShellStatus,
    configured_mode: PermissionMode,
    edit_grants: HashSet<PathBuf>,
}

impl Sandbox {
    pub fn new(config: SandboxConfig) -> Self {
        Self {
            shell: config.os_isolation.initial_status(),
            configured_mode: config.permission_mode,
            config,
            agent_enabled: true,
            web_enabled: false,
            network_requests: true,
            edit_grants: HashSet::new(),
        }
    }

    pub fn reset_chat(&mut self) {
        self.config.permission_mode = self.configured_mode;
        self.edit_grants.clear();
    }

    pub fn set_mode(&mut self, mode: PermissionMode) {
        if self.config.permission_mode != mode {
            self.edit_grants.clear();
            self.config.permission_mode = mode;
        }
    }

    pub fn toggle_agent(&mut self) {
        self.agent_enabled = !self.agent_enabled;
        self.edit_grants.clear();
    }

    pub fn grant_edits(&mut self, path: PathBuf) {
        self.edit_grants.insert(path);
    }

    pub fn network_available(&self) -> bool {
        !matches!(
            self.decision(permissions::ToolKind::Shell, true),
            permissions::Decision::Deny(_)
        )
    }

    pub fn shell_label(&self) -> &'static str {
        if !self.config.enabled {
            return "Sandbox disabled · all tools off";
        }
        if !self.agent_enabled {
            return "Agent off · all tools off";
        }
        if !self.has_target() {
            return "All tools off";
        }
        if !self.config.allow_shell {
            return "Shell disabled by config";
        }
        if self.config.permission_mode == PermissionMode::ReadOnly {
            return "Shell disabled";
        }
        match &self.shell {
            ShellStatus::Unchecked => "Shell unchecked",
            ShellStatus::Blocked(_) => "Shell blocked",
            ShellStatus::FullAccess if !self.network_requests => "Shell blocked by /network off",
            ShellStatus::FullAccess => "Full Access · ask every time",
            ShellStatus::Available { .. } if self.network_available() => "Shell offline by default",
            ShellStatus::Available { .. } => "Shell offline only",
        }
    }

    pub fn has_target(&self) -> bool {
        !self.config.workspace_root.as_os_str().is_empty()
    }

    /// Set the agent target directory. Relative paths are resolved from cwd
    /// only for this explicit user choice — never used as an implicit default.
    pub fn set_target(&mut self, raw: &str) -> Result<PathBuf> {
        let path = expand_user_path(raw)?;
        if !path.exists() {
            return Err(anyhow!(
                "target directory does not exist: {}",
                path.display()
            ));
        }
        if !path.is_dir() {
            return Err(anyhow!("target is not a directory: {}", path.display()));
        }
        let canonical = path
            .canonicalize()
            .with_context(|| format!("resolving target {}", path.display()))?;
        if self.config.workspace_root != canonical {
            self.reset_chat();
            self.shell = self.config.os_isolation.initial_status();
            self.config.workspace_root = canonical.clone();
        } else if matches!(
            self.shell,
            ShellStatus::Blocked(_)
                | ShellStatus::Available {
                    network_error: Some(_)
                }
        ) {
            // An explicit reselection can retry setup, never a command.
            self.shell = self.config.os_isolation.initial_status();
        }
        Ok(canonical)
    }

    /// Resolve a user-supplied path to an absolute path inside workspace_root.
    ///
    /// Guarantees about the returned path:
    /// - it is lexically normalized (no surviving `.` / `..` components), so
    ///   the kernel cannot later resolve a leftover `..` outside the root;
    /// - its deepest existing ancestor is symlink-resolved and still inside
    ///   the workspace, so a symlink cannot redirect I/O out of the root;
    /// - components that do not exist yet cannot be symlinks, so appending
    ///   them to the canonical ancestor is safe at resolution time.
    ///
    /// Remaining gap (documented, not solvable portably here): a symlink can
    /// appear *between* this check and the actual I/O (TOCTOU).
    fn resolve_path(&self, user_path: &str, access: Access) -> Result<PathBuf> {
        if !self.has_target() {
            return Err(anyhow!(
                "no target directory set — use /sandbox <path> or --sandbox <path>"
            ));
        }
        if user_path.trim().is_empty() {
            return Err(anyhow!("empty path"));
        }
        if user_path.contains('\0') {
            return Err(anyhow!("path contains NUL byte"));
        }

        // `set_target` (and the test-only `with_root`) store an
        // already-canonical root, so this is the true workspace prefix,
        // not a stale look-alike.
        let root = self.config.workspace_root.clone();
        let requested = Path::new(user_path);
        let joined = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            root.join(requested)
        };

        // Normalize `..` and `.` lexically FIRST. Checking the raw path and
        // canonicalizing only when it exists is not enough: an absolute path
        // with `..` through a not-yet-existing directory would otherwise be
        // accepted unresolved and escape once the kernel resolves it.
        let normalized = normalize_lexical(&joined);
        if !normalized.starts_with(&root) {
            return Err(anyhow!("path escapes workspace: {}", user_path));
        }

        // Resolve symlinks through the deepest existing ancestor; a link
        // pointing outside the workspace is caught here.
        let resolved = canonicalize_deepest(&normalized);
        if !resolved.starts_with(&root) {
            return Err(anyhow!("path escapes workspace via symlink: {}", user_path));
        }
        // Check both the name the model supplied and the link target. A
        // sensitive name must not become available by resolving a symlink.
        self.check_access(&normalized, access)?;
        if normalized != resolved {
            self.check_access(&resolved, access)?;
        }
        ensure!(
            !private_roots()
                .iter()
                .any(|path| resolved.starts_with(path)),
            "access to private files denied"
        );
        Ok(resolved)
    }

    /// Enforce the sensitive-file policy for `path` (which must already be
    /// workspace-resolved). Every workspace-relative component is checked,
    /// so `secrets/.env` and `backup/.git/hooks/x` are caught, not just the
    /// final file name.
    fn check_access(&self, path: &Path, access: Access) -> Result<()> {
        let relative = path
            .strip_prefix(&self.config.workspace_root)
            .unwrap_or(path);
        ensure!(
            !path.ancestors().any(private_path),
            "access to private files denied"
        );
        let mut inside_git = self
            .config
            .workspace_root
            .ancestors()
            .any(|p| p.ends_with(".git"));
        if inside_git && access == Access::Write {
            return Err(anyhow!("writes inside .git/ are denied"));
        }
        for component in relative.components() {
            let name = component.as_os_str().to_string_lossy();
            if name == ".git" {
                inside_git = true;
            }
            if is_sensitive_name(&name, &self.config.extra_sensitive_names) {
                return Err(anyhow!("access to sensitive file denied: {}", name));
            }
            if inside_git {
                match access {
                    Access::Write => {
                        return Err(anyhow!(
                            "writes inside .git/ are denied: {}",
                            path.display()
                        ));
                    }
                    Access::Read if name == "config" || name == "credentials" => {
                        return Err(anyhow!(
                            "access to sensitive file denied: {name} (inside .git)"
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Read a window of a file: up to `limit` lines starting at the
    /// 1-based `offset`. The output is numbered lines with a header that
    /// says which range of the file was served, so large files are read in
    /// chunks instead of flooding the conversation context.
    async fn read_file(&self, path: &str, offset: usize, limit: usize) -> Result<String> {
        let full = self.resolve_path(path, Access::Read)?;
        let metadata = fs::metadata(&full).await.context("file not found")?;
        if !metadata.is_file() {
            return Err(anyhow!("not a file: {}", path));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                metadata.nlink() == 1,
                "refusing to read a multiply linked file"
            );
        }
        if metadata.len() > self.config.max_file_size as u64 {
            return Err(anyhow!(
                "file too large ({} bytes > {} limit)",
                metadata.len(),
                self.config.max_file_size
            ));
        }
        let content = read_limited_file(&full, self.config.max_file_size)
            .await.context("reading file")?;
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();

        if total == 0 {
            return Ok(format!("{path}: empty file"));
        }
        let offset = offset.max(1);
        if offset > total {
            return Ok(format!(
                "{path}: the file has {total} line(s); offset {offset} is past the end"
            ));
        }
        let limit = limit.clamp(1, MAX_READ_LIMIT);
        let start = offset - 1;
        let end = (start + limit).min(total);

        let mut out = format!("{path}: lines {}-{} of {total}\n", offset, end);
        for (index, line) in lines[start..end].iter().enumerate() {
            let display: String = if line.chars().count() > MAX_LINE_DISPLAY_CHARS {
                line.chars()
                    .take(MAX_LINE_DISPLAY_CHARS)
                    .collect::<String>()
                    + " …"
            } else {
                (*line).to_string()
            };
            let row = format!("{:>6}│{}\n", start + index + 1, display);
            if out.len().saturating_add(row.len()) > MAX_TOOL_OUTPUT_BYTES {
                out.push_str("… output limit reached — read a smaller line window\n");
                break;
            }
            out.push_str(&row);
        }
        if end < total {
            out.push_str(&format!(
                "… {} more line(s) — call read_file again with offset {}\n",
                total - end,
                end + 1
            ));
        }
        Ok(out)
    }

    fn ensure_content_size(&self, content: &str) -> Result<()> {
        if content.len() > self.config.max_file_size {
            return Err(anyhow!("file content too large ({} bytes > {} limit)",
                content.len(), self.config.max_file_size));
        }
        Ok(())
    }

    fn check_parent(&self, parent: &Path) -> Result<()> {
        let canonical = parent.canonicalize().context("resolving parent directory")?;
        if !canonical.starts_with(&self.config.workspace_root) {
            return Err(anyhow!("path escapes workspace: {}", parent.display()));
        }
        Ok(())
    }

    async fn atomic_write_file(
        &self,
        path: PathBuf,
        content: String,
        expected: Option<Option<String>>,
    ) -> Result<()> {
        let workspace = self.config.workspace_root.clone();
        // A complete write/flush/rename operation on one worker cannot be
        // cancelled halfway through by dropping a Tokio filesystem future.
        // The UI waits for its result on interruption before changing chats.
        tokio::task::spawn_blocking(move || {
            atomic_write_file(&path, content.as_bytes(), &workspace, expected)
        })
        .await
        .context("file writer failed")?
    }

    async fn list_files(&self, path: &str) -> Result<String> {
        let dir_path = if path.trim().is_empty() { "." } else { path };
        let full = self.resolve_path(dir_path, Access::Read)?;
        let private = private_roots();
        let metadata = fs::metadata(&full).await.context("path not found")?;
        if !metadata.is_dir() {
            return Err(anyhow!("not a directory: {}", dir_path));
        }
        let mut entries = fs::read_dir(&full).await.context("reading dir")?;
        let mut lines = Vec::new();
        let mut limited = false;
        while let Some(entry) = entries.next_entry().await? {
            if lines.len() >= MAX_DIRECTORY_ENTRIES {
                limited = true;
                break;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            // Keep the sensitive-file inventory out of directory listings.
            if self.check_access(&entry.path(), Access::Read).is_err()
                || private.contains(&entry.path())
            {
                continue;
            }
            let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
            let prefix = if is_dir { "dir " } else { "file" };
            if lines.iter().map(String::len).sum::<usize>() + name.len() + 16 > MAX_TOOL_OUTPUT_BYTES {
                limited = true;
                break;
            }
            lines.push(format!("{} {}", prefix, name));
        }
        lines.sort();
        if limited {
            lines.push("… directory listing limited; specify a narrower path".into());
        }
        if lines.is_empty() {
            Ok("(empty directory)".to_string())
        } else {
            Ok(lines.join("\n"))
        }
    }

    async fn bash_cancellable(
        &self,
        cmd: String,
        network: bool,
        cancel: Arc<AtomicBool>,
    ) -> Result<String> {
        if cancel.load(Ordering::SeqCst) {
            return Err(anyhow!("command interrupted before it started"));
        }
        #[cfg(unix)]
        {
            let workspace = self.config.workspace_root.clone();
            let isolation = self.config.os_isolation;
            let timeout = self.config.effective_shell_timeout();
            // The worker alone owns spawn, process-group signals and wait.
            // Dropping this future sets the flag even when the Tokio task is
            // aborted; it cannot miss a PID publication between threads.
            let mut cancel_on_drop = CancelOnDrop(Some(cancel.clone()));
            let joined = tokio::task::spawn_blocking(move || {
                os_isolation::run(&cmd, &workspace, isolation, network, &cancel, timeout)
            })
            .await;
            // The worker is done: the flag is shared by the whole tool
            // round, so a normal finish must not cancel the calls after it.
            cancel_on_drop.0 = None;
            let outcome = joined.context("shell worker failed")??;
            let text = format_shell_parts(
                &outcome.stdout,
                &outcome.stderr,
                &outcome.status.to_string(),
                !outcome.status.success(),
            );
            if !outcome.status.success() {
                return Err(anyhow!("command failed ({}):\n{text}", outcome.status));
            }
            Ok(text)
        }
        #[cfg(not(unix))]
        {
            let _ = (cmd, network);
            // Windows has no process-group supervision or kernel isolation
            // in this backend. Never run a model-generated shell command
            // with inherited credentials and an unenforced `require` flag.
            Err(anyhow!(
                "shell execution is unavailable on this platform until bounded, isolated process-tree supervision is implemented"
            ))
        }
    }

    fn prepare_shell(&self, cmd: &str) -> Result<()> {
        // Advisory only — a foot-gun guard, NOT a security boundary.
        let lower = cmd.to_ascii_lowercase();
        for blocked in ADVISORY_BLOCKED {
            if lower.contains(blocked) {
                return Err(anyhow!("blocked dangerous command: {}", blocked));
            }
        }
        // Defense in depth only — see `first_sensitive_reference`.
        if let Some(reference) = self.first_sensitive_reference(cmd) {
            return Err(anyhow!(
                "command references sensitive file '{}' — denied by the sensitive-file policy (best-effort scan)",
                reference
            ));
        }
        Ok(())
    }

    /// Best-effort scan: refuse commands that *name* a sensitive file.
    /// Quoting (`cat .e''nv`), command substitution and many other shell
    /// features defeat this trivially — it exists only so the common
    /// `cat .env` cannot quietly succeed where `read_file(".env")` fails.
    fn first_sensitive_reference(&self, command: &str) -> Option<String> {
        const DELIMITERS: &[char] = &[
            ' ', '\t', '\n', '\r', ';', '|', '&', '(', ')', '<', '>', '"', '\'', '`',
        ];
        for token in command.split(|c| DELIMITERS.contains(&c)) {
            if token.is_empty() {
                continue;
            }
            let lower = token.to_ascii_lowercase();
            if lower.contains(".git/config") || lower.contains(".git/credentials") {
                return Some(token.to_string());
            }
            for segment in token.split('/') {
                if is_sensitive_name(segment, &self.config.extra_sensitive_names) {
                    return Some(segment.to_string());
                }
            }
        }
        None
    }

}

#[cfg(test)]
impl Sandbox {
    fn with_root(root: PathBuf) -> Self {
        let mut sandbox = Self::new(SandboxConfig {
            workspace_root: root.canonicalize().unwrap_or(root),
            permission_mode: PermissionMode::Auto,
            ..SandboxConfig::default()
        });
        // Real commands still have to start the protected wrapper.
        sandbox.shell = ShellStatus::Available {
            network_error: None,
        };
        sandbox
    }

    pub async fn execute_tool(&self, call: &ToolCall) -> Result<String> {
        match self
            .execute_tool_cancellable(call, None, false, Arc::new(AtomicBool::new(false)))
            .await?
        {
            ToolOutcome::Pending(_) => Err(anyhow!("permission denied: requires user approval")),
            ToolOutcome::Complete { output, .. } => Ok(output),
        }
    }

    async fn bash(&self, command: &str) -> Result<String> {
        let args = serde_json::json!({"command": command});
        self.execute_tool(&ToolCall::new("id", "bash", args.to_string()))
            .await
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<String> {
        let args = serde_json::json!({"path": path, "content": content});
        self.execute_tool(&ToolCall::new("id", "write_file", args.to_string()))
            .await
    }

    async fn edit_file(&self, path: &str, old: &str, new: &str) -> Result<String> {
        let args = serde_json::json!({"path": path, "old_string": old, "new_string": new});
        self.execute_tool(&ToolCall::new("id", "edit_file", args.to_string()))
            .await
    }
}

/// Which direction an access check is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// Commands that are refused outright. **Advisory only** — trivial to
/// bypass and explicitly not a security control; kept as a foot-gun guard
/// against typo'd destructive commands (see module docs).
const ADVISORY_BLOCKED: &[&str] = &["rm -rf /", "mkfs", ":(){:|:&};:", "dd if="];

/// Include the targets of home-directory aliases and a custom Cargo home.
/// Recompute for each operation so external symlink changes are observed.
fn private_roots() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(base) = directories::BaseDirs::new() {
        paths.extend(
            [
                ".chatTUI",
                ".ssh",
                ".aws",
                ".gnupg",
                ".cargo/credentials",
                ".cargo/credentials.toml",
            ]
            .map(|name| canonicalize_deepest(&base.home_dir().join(name))),
        );
    }
    if let Some(cargo) = std::env::var_os("CARGO_HOME").filter(|value| !value.is_empty()) {
        let cargo = PathBuf::from(cargo);
        paths.extend(
            ["credentials", "credentials.toml"].map(|name| canonicalize_deepest(&cargo.join(name))),
        );
    }
    paths
}

fn private_path(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default();
    [".chatTUI", ".ssh", ".aws", ".gnupg"]
        .iter()
        .any(|dir| name.eq_ignore_ascii_case(dir))
        || ((name.eq_ignore_ascii_case("credentials")
            || name.eq_ignore_ascii_case("credentials.toml"))
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|p| p.eq_ignore_ascii_case(".cargo")))
}

/// Built-in sensitive-file policy. Deliberately small and principled —
/// extend it through `SandboxConfig::extra_sensitive_names` instead of
/// growing this list ad hoc:
/// - dotenv-style files: `.env`, `.env.*` and `*.env`
/// - key material: `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.jks` and the
///   common SSH private-key names (`id_rsa`, `id_ed25519`, …)
/// - git internals: handled in [`Sandbox::check_access`] (all writes under
///   `.git/` are denied — hooks are code execution — plus reads of
///   `.git/config` / `.git/credentials`)
///
/// Accepted trade-off: `.env.example` is caught by the `.env.*` rule and
/// denied too, rather than maintaining an exception list in this phase.
fn is_sensitive_name(name: &str, extra: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == ".env" || lower.starts_with(".env.") || lower.ends_with(".env") {
        return true;
    }
    const KEY_SUFFIXES: &[&str] = &[".pem", ".key", ".p12", ".pfx", ".jks"];
    if KEY_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix)) {
        return true;
    }
    const KEY_NAMES: &[&str] = &["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"];
    if KEY_NAMES.contains(&lower.as_str()) {
        return true;
    }
    for entry in extra {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry.starts_with('.') {
            if lower.ends_with(&entry) {
                return true;
            }
        } else if lower == entry {
            return true;
        }
    }
    false
}

/// Lexically resolve `.` and `..` without touching the filesystem. The walk
/// never escapes the root component: `..` at the root is a no-op.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut result: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match result.last() {
                Some(Component::RootDir) | None => {}
                _ => {
                    result.pop();
                }
            },
            other => result.push(other),
        }
    }
    result.into_iter().collect()
}

/// Best-effort canonicalization that also works when the tail of `path`
/// does not exist yet: canonicalize the deepest existing ancestor, then
/// append the remaining components (which, not existing, cannot be
/// symlinks — at resolution time).
fn canonicalize_deepest(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current: &Path = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canonical) = parent.canonicalize() {
            let mut resolved = canonical;
            for part in suffix.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        current = parent;
    }
    path.to_path_buf()
}

/// Cancelling an async task must also stop its non-abortable shell worker.
#[cfg(unix)]
struct CancelOnDrop(Option<Arc<AtomicBool>>);

#[cfg(unix)]
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = &self.0 {
            cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// Raw result of one shell run, before rendering.
#[cfg(unix)]
struct ShellOutcome {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    status: std::process::ExitStatus,
}

/// Probes and actual commands use the same bounded supervisor. Launch a
/// prepared command exactly once. Only its owning worker signals and reaps it.
#[cfg(unix)]
fn run_shell_process(
    mut builder: std::process::Command,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<ShellOutcome> {
    use std::sync::mpsc::{self, TryRecvError};
    use std::time::Instant;
    use std::os::unix::process::CommandExt;

    let started = Instant::now();
    ensure!(
        !cancel.load(Ordering::SeqCst),
        "command interrupted before it started"
    );
    let mut child = builder
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("starting shell process")?;
    // Release the parent's copies of any wrapper-only descriptors.
    drop(builder);
    // The child remains owned (and unreaped) until the worker knows both its
    // status and the fate of its pipes. Its PID cannot be recycled during a
    // timeout/cancellation signal. Background children that keep a pipe open
    // are subject to the same deadline as the group leader.
    let pid = child.id();
    let stdout_pipe = match child.stdout.take() {
        Some(pipe) => pipe,
        None => {
            kill_and_reap(&mut child, pid);
            anyhow::bail!("stdout unavailable");
        }
    };
    let stderr_pipe = match child.stderr.take() {
        Some(pipe) => pipe,
        None => {
            kill_and_reap(&mut child, pid);
            anyhow::bail!("stderr unavailable");
        }
    };
    let (stdout_tx, stdout_rx) = mpsc::sync_channel(1);
    let (stderr_tx, stderr_rx) = mpsc::sync_channel(1);
    if let Err(error) = std::thread::Builder::new()
        .spawn(move || { let _ = stdout_tx.send(read_capped(stdout_pipe)); })
    {
        kill_and_reap(&mut child, pid);
        anyhow::bail!("starting stdout reader: {error}");
    }
    if let Err(error) = std::thread::Builder::new()
        .spawn(move || { let _ = stderr_tx.send(read_capped(stderr_pipe)); })
    {
        kill_and_reap(&mut child, pid);
        anyhow::bail!("starting stderr reader: {error}");
    }
    let mut stdout = None;
    let mut stderr = None;
    loop {
        if cancel.load(Ordering::SeqCst) || started.elapsed() >= timeout {
            // libc is used from the owning worker: there is no separate PID
            // publication or unbounded `sh -c kill ...` helper to race with.
            kill_and_reap(&mut child, pid);
            if cancel.load(Ordering::SeqCst) {
                anyhow::bail!("command interrupted; process group was killed");
            }
            anyhow::bail!(
                "command timed out after {}s; process group was killed",
                timeout.as_secs()
            );
        }
        if stdout.is_none() {
            match stdout_rx.try_recv() {
                Ok(data) => stdout = Some(data),
                Err(TryRecvError::Disconnected) => {
                    kill_and_reap(&mut child, pid);
                    anyhow::bail!("stdout reader stopped");
                },
                Err(TryRecvError::Empty) => {}
            }
        }
        if stderr.is_none() {
            match stderr_rx.try_recv() {
                Ok(data) => stderr = Some(data),
                Err(TryRecvError::Disconnected) => {
                    kill_and_reap(&mut child, pid);
                    anyhow::bail!("stderr reader stopped");
                },
                Err(TryRecvError::Empty) => {}
            }
        }
        if stdout.is_some() && stderr.is_some() {
            // Poll/reap only after the pipes close, keeping the original
            // child PID reserved until any background descendants finish or
            // are killed on timeout. Never signal a recycled process group.
            let status = match child.try_wait() {
                Ok(status) => status,
                Err(error) => {
                    kill_and_reap(&mut child, pid);
                    anyhow::bail!("waiting on sh: {error}");
                }
            };
            if let Some(status) = status {
                let (stdout, stdout_cut) = stdout.take().expect("checked above");
                let (stderr, stderr_cut) = stderr.take().expect("checked above");
                let mut result = ShellOutcome { stdout, stderr, status };
                if stdout_cut || stderr_cut {
                    result.stderr.extend_from_slice(b"\n(output truncated while reading)\n");
                }
                return Ok(result);
            }
        }
        // If one pipe is ready first, keep its bounded buffer until both
        // finish; never wait on an exited shell while descendants hold it.
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn read_capped(mut pipe: impl std::io::Read) -> (Vec<u8>, bool) {
    let mut captured = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let keep = n.min(MAX_TOOL_OUTPUT_BYTES.saturating_sub(captured.len()));
                captured.extend_from_slice(&buf[..keep]);
                truncated |= keep < n;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (captured, truncated)
}

#[cfg(unix)]
fn kill_and_reap(child: &mut std::process::Child, pid: u32) {
    kill_process_group(pid);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    if pid != 0 && pid <= i32::MAX as u32 {
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
    }
}

fn format_shell_parts(stdout: &[u8], stderr: &[u8], status_text: &str, failure: bool) -> String {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    let mut result = String::new();
    // On failure stderr is the diagnostic: do not truncate it away behind
    // thousands of bytes of noisy stdout.
    let parts = if failure {
        [(&*stderr, "stderr"), (&*stdout, "stdout")]
    } else {
        [(&*stdout, "stdout"), (&*stderr, "stderr")]
    };
    for (part, label) in parts {
        if !part.is_empty() {
            if !result.is_empty() {
                result.push_str(&format!("\n--- {label} ---\n"));
            }
            result.push_str(part);
        }
    }
    if result.is_empty() {
        result = format!("(command exited with status {status_text})");
    }
    if result.len() > MAX_TOOL_OUTPUT_BYTES {
        // Byte-truncating a String can split a multi-byte character and
        // panic; back off to the nearest char boundary.
        let mut cut = MAX_TOOL_OUTPUT_BYTES;
        while !result.is_char_boundary(cut) {
            cut -= 1;
        }
        result.truncate(cut);
        result.push_str("\n... truncated");
    }
    result
}

/// Count replaced lines without loading the old file (or a single long line)
/// into memory. Keep refusing non-UTF-8 targets, even across buffer boundaries.
async fn count_file_lines(path: &Path) -> Result<u64> {
    let mut file = fs::File::open(path).await?;
    let mut buf = vec![0; 64 * 1024];
    let mut pending = 0;
    let mut lines = 0;
    let mut last = b'\n';
    loop {
        let n = file.read(&mut buf[pending..]).await?;
        if n == 0 {
            ensure!(pending == 0, "file is not UTF-8");
            return Ok(lines + u64::from(last != b'\n'));
        }
        let end = pending + n;
        last = buf[end - 1];
        lines += buf[pending..end].iter().filter(|&&b| b == b'\n').count() as u64;
        pending = match std::str::from_utf8(&buf[..end]) {
            Ok(_) => 0,
            Err(err) if err.error_len().is_none() => {
                buf.copy_within(err.valid_up_to()..end, 0);
                end - err.valid_up_to()
            }
            Err(_) => return Err(anyhow!("file is not UTF-8")),
        };
    }
}

/// The metadata check is only a fast rejection: enforce the limit again as
/// bytes are read so a concurrently growing file cannot exhaust memory.
async fn read_limited_file(path: &Path, max: usize) -> Result<String> {
    let file = fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes).await?;
    if bytes.len() > max {
        return Err(anyhow!("file exceeds the {max}-byte limit"));
    }
    String::from_utf8(bytes).context("file is not UTF-8")
}

struct FileTemp(PathBuf);
impl Drop for FileTemp {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Atomic replacement within the validated parent. Cross-process symlink
/// swaps remain a TOCTOU risk on platforms without handle-relative openat2;
/// this is an integrity improvement, not an OS sandbox. Reject hard links
/// instead of silently changing their semantics with a rename.
fn atomic_write_file(
    path: &Path,
    bytes: &[u8],
    workspace: &Path,
    expected: Option<Option<String>>,
) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("missing parent directory")?;
    if !parent.canonicalize()?.starts_with(workspace) {
        return Err(anyhow!("parent moved outside workspace"));
    }
    let original = match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(anyhow!("refusing to replace a link or non-file"));
            }
            #[cfg(unix)] {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() > 1 {
                    return Err(anyhow!("refusing to replace a multiply linked file"));
                }
            }
            Some(meta)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("checking target file"),
    };
    let mut tmp = None;
    for _ in 0..16 {
        let candidate = parent.join(format!(".chat-tui-{}-{}.tmp", std::process::id(),
            FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed)));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)] {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => { tmp = Some((candidate, file)); break; }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("creating replacement file"),
        }
    }
    let (temp_path, mut file) = tmp.context("could not create unique replacement file")?;
    let mut guard = FileTemp(temp_path.clone());
    if let Some(meta) = &original {
        file.set_permissions(meta.permissions())?;
    }
    file.write_all(bytes).context("writing replacement file")?;
    file.sync_all().context("syncing replacement file")?;
    drop(file);
    if !parent.canonicalize()?.starts_with(workspace) {
        return Err(anyhow!("parent moved outside workspace before rename"));
    }
    // Recheck the reviewed bytes after the potentially slow write and sync.
    // Like the path checks above, this is not a cross-process compare-and-swap.
    let current = std::fs::symlink_metadata(path);
    ensure!(
        !current.as_ref().is_ok_and(|meta| !meta.is_file()),
        "target became a link or non-file"
    );
    if let Some(expected) = expected {
        use std::io::Read;
        let unchanged = match expected {
            None => current.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            Some(before) => {
                let mut bytes = Vec::new();
                std::fs::File::open(path)?
                    .take(before.len() as u64 + 1)
                    .read_to_end(&mut bytes)?;
                bytes == before.as_bytes()
            }
        };
        ensure!(
            unchanged,
            "file changed before applying the edit — fresh review required"
        );
    }
    std::fs::rename(&temp_path, path).context("renaming replacement file")?;
    guard.0.clear();
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all().context("syncing parent directory")?;
    Ok(())
}

fn expand_user_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty target path"));
    }
    if trimmed == "~" {
        let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
        return Ok(PathBuf::from(home));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
        return Ok(PathBuf::from(home).join(rest));
    }
    Ok(PathBuf::from(trimmed))
}

/// Never delete or reuse a pre-existing directory for an agent test.
#[cfg(test)]
pub(crate) fn unique_root(name: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("chatTUI_sec_{name}_{}_{stamp}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).unwrap();
    dir.canonicalize().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    use std::time::Instant;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn sandbox_with_timeout(root: PathBuf, secs: u64) -> Sandbox {
        let mut sandbox = Sandbox::with_root(root);
        sandbox.config.shell_timeout = Duration::from_secs(secs);
        sandbox
    }

    #[test]
    fn default_permissions_require_approval() {
        let config = SandboxConfig::default();
        assert!(config.allow_shell);
        assert_eq!(config.permission_mode, PermissionMode::Ask);
    }

    #[test]
    fn sandbox_resolves_inside_root() {
        let dir = unique_root("resolve");
        let sandbox = Sandbox::with_root(dir.clone());
        let p = sandbox.resolve_path("src/main.rs", Access::Read).unwrap();
        assert!(p.starts_with(&dir));
    }

    #[test]
    fn sandbox_blocks_traversal() {
        let dir = unique_root("traversal");
        let sandbox = Sandbox::with_root(dir);
        assert!(sandbox
            .resolve_path("../../etc/passwd", Access::Read)
            .is_err());
        assert!(sandbox.resolve_path("..", Access::Read).is_err());
        assert!(sandbox.resolve_path("a/../../..", Access::Read).is_err());
        assert!(sandbox
            .resolve_path("./sub/../../../x", Access::Read)
            .is_err());
    }

    #[test]
    fn absolute_paths_outside_workspace_are_denied() {
        let dir = unique_root("abs-deny");
        let sandbox = Sandbox::with_root(dir);
        assert!(sandbox.resolve_path("/etc/passwd", Access::Read).is_err());
        assert!(sandbox.resolve_path("/usr/bin/env", Access::Read).is_err());
    }

    #[test]
    fn absolute_path_with_dotdot_through_missing_dir_cannot_escape() {
        // Regression: canonicalize() fails for the missing directory, and the
        // old fallback accepted the raw unresolved path — the kernel would
        // then resolve the `..` outside the workspace.
        let dir = unique_root("abs-dotdot");
        let sandbox = Sandbox::with_root(dir.clone());
        let outside = dir.join("missing-dir").join("..").join("..").join("etc");
        let escape = outside.join("passwd");
        assert!(escape.is_absolute());
        assert!(sandbox
            .resolve_path(&escape.to_string_lossy(), Access::Read)
            .is_err());
    }

    #[test]
    fn absolute_path_inside_workspace_is_allowed_even_if_missing() {
        let dir = unique_root("abs-allow");
        let sandbox = Sandbox::with_root(dir.clone());
        let root = dir.canonicalize().unwrap();
        let target = root.join("sub").join("new-file.txt");
        let resolved = sandbox
            .resolve_path(&target.to_string_lossy(), Access::Read)
            .unwrap();
        assert!(resolved.starts_with(&root));
        assert_eq!(resolved, target);
    }

    #[test]
    fn dotdot_that_stays_inside_the_workspace_is_allowed() {
        let dir = unique_root("dotdot-inside");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let sandbox = Sandbox::with_root(dir.clone());
        let root = dir.canonicalize().unwrap();
        let resolved = sandbox
            .resolve_path("sub/../keep.txt", Access::Read)
            .unwrap();
        assert_eq!(resolved, root.join("keep.txt"));
    }

    #[test]
    fn nul_bytes_and_empty_paths_are_rejected() {
        let dir = unique_root("nul");
        let sandbox = Sandbox::with_root(dir);
        assert!(sandbox.resolve_path("", Access::Read).is_err());
        assert!(sandbox.resolve_path("   ", Access::Read).is_err());
        assert!(sandbox.resolve_path("a\0b", Access::Read).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_escape_is_denied() {
        let dir = unique_root("symlink");
        let sandbox = Sandbox::with_root(dir.clone());
        std::os::unix::fs::symlink("/etc/hosts", dir.join("escape.txt")).unwrap();
        std::os::unix::fs::symlink("/", dir.join("out")).unwrap();
        // Symlinked file pointing outside.
        assert!(sandbox.read_file("escape.txt", 1, DEFAULT_READ_LIMIT).await.is_err());
        // Directory symlink: read through it.
        assert!(sandbox.read_file("out/etc/hosts", 1, DEFAULT_READ_LIMIT).await.is_err());
        // Directory symlink: write through it.
        assert!(sandbox
            .write_file("out/escape-write.txt", "x")
            .await
            .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nested_symlink_escape_is_denied() {
        let dir = unique_root("nested-symlink");
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::os::unix::fs::symlink("/etc", dir.join("a").join("b")).unwrap();
        let sandbox = Sandbox::with_root(dir);
        assert!(sandbox.read_file("a/b/passwd", 1, DEFAULT_READ_LIMIT).await.is_err());
    }

    #[tokio::test]
    async fn reading_nonexistent_paths_fails_cleanly() {
        let dir = unique_root("missing");
        let sandbox = Sandbox::with_root(dir);
        let err = sandbox.read_file("does/not/exist.txt", 1, DEFAULT_READ_LIMIT).await.unwrap_err();
        assert!(!err.to_string().contains("panic"));
        // And writing into a non-existent nested directory still works.
        sandbox
            .write_file("does/new/file.txt", "created")
            .await
            .unwrap();
        assert!(sandbox
            .read_file("does/new/file.txt", 1, DEFAULT_READ_LIMIT)
            .await
            .unwrap()
            .contains("created"));
    }

    #[tokio::test]
    async fn sensitive_files_are_denied_for_every_file_tool() {
        let dir = unique_root("sensitive");
        let sandbox = Sandbox::with_root(dir.clone());
        // dotenv-style names
        assert!(sandbox.read_file(".env", 1, DEFAULT_READ_LIMIT).await.is_err());
        assert!(sandbox.write_file(".env", "X=1").await.is_err());
        assert!(sandbox.edit_file(".env", "A", "B").await.is_err());
        assert!(sandbox.read_file("config/.env.local", 1, DEFAULT_READ_LIMIT).await.is_err());
        assert!(sandbox.read_file("production.env", 1, DEFAULT_READ_LIMIT).await.is_err());
        // key material
        assert!(sandbox.read_file("server.pem", 1, DEFAULT_READ_LIMIT).await.is_err());
        assert!(sandbox.write_file("tls/host.key", "x").await.is_err());
        assert!(sandbox.read_file("id_ed25519", 1, DEFAULT_READ_LIMIT).await.is_err());
        // git internals: reads of config/credentials, all writes
        assert!(sandbox.read_file(".git/config", 1, DEFAULT_READ_LIMIT).await.is_err());
        assert!(sandbox
            .write_file(".git/hooks/pre-commit", "#!/bin/sh")
            .await
            .is_err());
        // non-sensitive git internals stay readable
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/main").unwrap();
        assert!(sandbox.read_file(".git/HEAD", 1, DEFAULT_READ_LIMIT).await.is_ok());
        // normal files keep working
        sandbox.write_file("normal.txt", "fine").await.unwrap();
        assert!(sandbox.read_file("normal.txt", 1, DEFAULT_READ_LIMIT).await.unwrap().contains("fine"));
    }

    #[tokio::test]
    async fn list_files_hides_sensitive_entries() {
        let dir = unique_root("list");
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        std::fs::write(dir.join("id_rsa"), "key").unwrap();
        std::fs::write(dir.join("readme.md"), "hi").unwrap();
        let sandbox = Sandbox::with_root(dir);
        let listing = sandbox.list_files(".").await.unwrap();
        assert!(listing.contains("readme.md"));
        assert!(!listing.contains(".env"));
        assert!(!listing.contains("id_rsa"));
    }

    #[tokio::test]
    async fn extra_sensitive_names_from_config_are_enforced() {
        let dir = unique_root("extra");
        std::fs::write(dir.join("secrets.json"), "{}").unwrap();
        std::fs::write(dir.join("service.token"), "t").unwrap();
        std::fs::write(dir.join("anything-else.txt"), "ok").unwrap();
        let mut sandbox = Sandbox::with_root(dir);
        sandbox.config.extra_sensitive_names = vec!["secrets.json".into(), ".token".into()];
        assert!(sandbox
            .read_file("secrets.json", 1, DEFAULT_READ_LIMIT)
            .await
            .is_err());
        assert!(sandbox
            .read_file("service.token", 1, DEFAULT_READ_LIMIT)
            .await
            .is_err()); // suffix match
        assert!(sandbox
            .read_file("anything-else.txt", 1, DEFAULT_READ_LIMIT)
            .await
            .is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_through_parent_symlink_outside_workspace_is_denied() {
        let dir = unique_root("parent-symlink");
        let outside = unique_root("parent-symlink-outside");
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        let sandbox = Sandbox::with_root(dir);
        assert!(sandbox.write_file("link/child.txt", "x").await.is_err());
        assert!(!outside.join("child.txt").exists());
    }

    #[tokio::test]
    async fn sandbox_read_write() {
        let dir = unique_root("rw");
        let sandbox = Sandbox::with_root(dir.clone());
        sandbox.write_file("test.txt", "hello").await.unwrap();
        let content = sandbox.read_file("test.txt", 1, DEFAULT_READ_LIMIT).await.unwrap();
        assert!(content.contains("hello"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_sandbox_has_no_implicit_cwd_target() {
        let sandbox = Sandbox::new(SandboxConfig::default());
        assert!(!sandbox.has_target());
        assert!(sandbox.resolve_path("src/main.rs", Access::Read).is_err());
        // No target also means no shell, regardless of mode.
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(sandbox.bash("echo hi")).is_err());
    }

    #[tokio::test]
    async fn writes_stay_under_configured_target_not_crate_root() {
        let target = unique_root("dst");
        let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let sandbox = Sandbox::with_root(target.clone());
        sandbox.write_file("hello_agent.txt", "hi").await.unwrap();
        let written = target.join("hello_agent.txt");
        assert!(written.exists());
        assert!(written.starts_with(&target));
        assert!(!crate_root.join("hello_agent.txt").exists());
        let _ = std::fs::remove_dir_all(&target);
    }

    #[test]
    fn shell_failure_keeps_stderr_even_if_stdout_floods() {
        let formatted = format_shell_parts(&vec![b'x'; 25_000], b"important failure", "7", true);
        assert!(formatted.contains("important failure"));
        assert!(formatted.contains("truncated"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn nonzero_shell_exit_is_an_error_even_with_output() {
        let root = unique_root("nonzero-shell");
        let sandbox = Sandbox::with_root(root.clone());
        let err = sandbox
            .bash("echo x >> ran; echo 'bwrap: broken' >&2; exit 7")
            .await
            .unwrap_err();
        assert!(!err.is::<os_isolation::SetupError>());
        assert_eq!(std::fs::read(root.join("ran")).unwrap(), b"x\n");
        assert!(err.to_string().contains("exit status: 7"));
        assert!(err.to_string().contains("broken"));
    }

    #[tokio::test]
    async fn write_replaces_large_files_while_reads_and_edits_stay_bounded() {
        let root = unique_root("write-limit");
        let mut sandbox = Sandbox::with_root(root.clone());
        sandbox.config.max_file_size = 8;
        let text = format!("{}界\r\nlast", "x".repeat(1024 * 1024 - 1));
        let result = sandbox.write_file("a.txt", &text).await.unwrap();
        assert_eq!(result, "wrote a.txt (+2)");
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), text);
        assert!(sandbox.read_file("a.txt", 1, 1).await.is_err());
        assert!(sandbox.edit_file("a.txt", "last", "end").await.is_err());
        let result = sandbox.write_file("a.txt", "ok").await.unwrap();
        assert_eq!(result, "wrote a.txt (+1 -2)");
        assert!(sandbox.edit_file("a.txt", "ok", "123456789").await.is_err());
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "ok");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn large_non_utf8_files_are_left_untouched() {
        let root = unique_root("write-binary");
        let sandbox = Sandbox::with_root(root.clone());
        let mut bytes = vec![b'x'; 1024 * 1024];
        for tail in [0xff, 0xe2] {
            bytes.push(tail);
            std::fs::write(root.join("binary"), &bytes).unwrap();
            assert!(sandbox.write_file("binary", "text").await.is_err());
            assert_eq!(std::fs::read(root.join("binary")).unwrap(), bytes);
            bytes.pop();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn bash_completes_within_timeout() {
        let dir = unique_root("bash-ok");
        let sandbox = sandbox_with_timeout(dir, 10);
        let out = sandbox.bash("echo ok").await.unwrap();
        assert!(out.contains("ok"));
    }

    #[test]
    fn shell_timeout_is_clamped_away_from_zero() {
        let mut cfg = SandboxConfig {
            shell_timeout: Duration::ZERO,
            ..SandboxConfig::default()
        };
        assert_eq!(
            cfg.effective_shell_timeout(),
            Duration::from_secs(MIN_SHELL_TIMEOUT_SECS)
        );
        cfg.shell_timeout = Duration::from_secs(45);
        assert_eq!(cfg.effective_shell_timeout(), Duration::from_secs(45));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn bash_timeout_is_enforced() {
        let dir = unique_root("timeout");
        let sandbox = sandbox_with_timeout(dir, 1);
        let started = Instant::now();
        let err = sandbox.bash("sleep 5").await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
        assert!(elapsed.as_secs() < 4, "timeout took too long: {elapsed:?}");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn timeout_and_interrupt_stop_started_descendants() {
        // The child signals readiness by opening a pipe to the test. EOF
        // proves the writer actually exited, even if the shell was reaped.
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;
        for interrupt in [false, true] {
            let dir = unique_root(if interrupt {
                "interrupt-group"
            } else {
                "timeout-group"
            });
            let sandbox = sandbox_with_timeout(dir.clone(), if interrupt { 10 } else { 1 });
            let pipe = dir.join("child");
            let path = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: path points to a valid, NUL-terminated pathname.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            let mut reader = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(pipe)
                .unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let task = tokio::spawn(async move {
                let call = ToolCall::new(
                    "kill",
                    "bash",
                    r#"{"command":"(printf x; exec sleep 30) > child & wait"}"#,
                );
                sandbox
                    .execute_tool_cancellable(&call, None, false, flag)
                    .await
            });
            let mut buf = [0];
            tokio::time::timeout(Duration::from_secs(3), async {
                while !matches!(reader.read(&mut buf), Ok(1)) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("descendant did not start");
            assert_eq!(buf, [b'x']);
            assert_eq!(
                reader.read(&mut buf).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            cancel.store(interrupt, Ordering::SeqCst);
            let error = tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert!(
                error.to_string().contains(if interrupt {
                    "interrupted"
                } else {
                    "timed out"
                }),
                "{error}"
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                while !matches!(reader.read(&mut buf), Ok(0)) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("a descendant kept the pipe open");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn bash_denies_commands_naming_sensitive_files() {
        let dir = unique_root("shell-sensitive");
        let sandbox = Sandbox::with_root(dir);
        let err = sandbox.bash("cat .env").await.unwrap_err();
        assert!(err.to_string().contains("sensitive"), "{err}");
        assert!(sandbox.bash("cat config/id_rsa").await.is_err());
        assert!(sandbox.bash("less .git/config").await.is_err());
        // Documented trade-off: even harmless uses of a sensitive name are
        // refused (the scan is textual by design).
        assert!(sandbox.bash("echo .env").await.is_err());
        assert!(sandbox.bash("echo hello world").await.is_ok());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn project_only_hardlinks_work_but_links_to_git_or_private_data_are_masked() {
        let root = unique_root("links");
        std::fs::write(root.join("project"), "project").unwrap();
        std::fs::hard_link(root.join("project"), root.join("build-artifact")).unwrap();
        for name in [".git", ".ssh"] {
            std::fs::create_dir(root.join(name)).unwrap();
            let source = root.join(name).join("secret");
            std::fs::write(&source, "synthetic").unwrap();
            std::fs::hard_link(source, root.join(format!("alias{name}"))).unwrap();
        }
        let sandbox = Sandbox::with_root(root.clone());
        let out = sandbox
            .bash(
                r#"set -e
            test "$(cat build-artifact)" = project
            echo changed > build-artifact
            test "$(cat project)" = changed
            for path in alias.git alias.ssh; do
                test -z "$(cat "$path" 2>/dev/null || true)"
                if (echo x > "$path") 2>/dev/null; then exit 1; fi
            done
            printf safe
        "#,
            )
            .await
            .unwrap();
        assert_eq!(out, "safe");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn protected_shell_hides_synthetic_credentials_and_shared_inodes() {
        use std::os::unix::fs::symlink;
        // Run the fixture in a separate process so HOME/CARGO_HOME and the
        // synthetic secret cannot change the environment of parallel tests.
        let root = if std::env::var_os("CHATTUI_FIXTURE_ROOT").as_deref()
            == Some(std::ffi::OsStr::new("1"))
        {
            // Only the fixture process may write here. Never use an inherited
            // marker as permission to write in the caller's working directory.
            let home = std::env::current_dir().unwrap();
            assert_eq!(std::env::var_os("HOME").unwrap(), home);
            assert!(home
                .file_name()
                .unwrap()
                .as_encoded_bytes()
                .starts_with(b"chatTUI_sec_credentials_"));
            let project = home.join("project");
            std::fs::create_dir(&project).unwrap();
            project
        } else {
            let base = unique_root("credentials");
            let project = base.join("project");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sandbox::tests::protected_shell_hides_synthetic_credentials_and_shared_inodes",
                    "--nocapture",
                ])
                .current_dir(&base)
                .env_clear()
                .env("HOME", &base)
                .env("CHATTUI_FIXTURE_ROOT", "1")
                .env("CARGO_HOME", project.join(".git/custom-cargo"))
                .env("FAKE_API_KEY", "synthetic")
                .env("CARGO_TARGET_DIR", &base)
                .env("TMPDIR", base.join("host-tmp"))
                .output()
                .unwrap();
            std::fs::remove_dir_all(&base).unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        };
        let sandbox = Sandbox::with_root(root.clone());
        let paths = [
            ".chatTUI/config.json",
            ".ssh/token",
            ".aws/config",
            ".gnupg/secret",
            ".cargo/credentials",
            ".cargo/credentials.toml",
            ".git/custom-cargo/credentials",
            ".git/custom-cargo/credentials.toml",
            "home-alias/config",
        ];
        for name in paths {
            let file = root.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "synthetic").unwrap();
        }
        symlink(".ssh", root.join("alias")).unwrap();
        let home = root.parent().unwrap();
        symlink(root.join("home-alias"), home.join(".aws")).unwrap();
        std::fs::create_dir(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/token"), "synthetic").unwrap();
        let outside = home.join("outside");
        std::fs::write(&outside, "outside").unwrap();
        std::fs::hard_link(&outside, root.join("linked")).unwrap();
        std::fs::write(
            root.join("check.sh"),
            format!(
                r#"set -e
            test -z "$FAKE_API_KEY$CARGO_HOME$CARGO_TARGET_DIR$CHATTUI_FIXTURE_ROOT"
            test ! -e ../.ssh/token
            test "$PATH" = /usr/bin:/bin:/usr/sbin:/sbin
            test "$HOME" = /run/chattui
            test "$TMPDIR" = /tmp
            for path in {} alias/token linked; do
                test "$(cat "$path" 2>/dev/null || true)" = ""
                if (echo modified > "$path") 2>/dev/null; then exit 1; fi
            done
            printf ok
        "#,
                paths.join(" ")
            ),
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert_eq!(sandbox.bash("sh check.sh").await.unwrap(), "ok");
            for name in paths.into_iter().chain(["alias/token", "linked"]) {
                assert!(sandbox.read_file(name, 1, 1).await.is_err(), "read {name}");
                assert!(
                    sandbox.write_file(name, "bad").await.is_err(),
                    "write {name}"
                );
            }
            let inside = Sandbox::with_root(root.join(".ssh"));
            assert!(inside.read_file("token", 1, 1).await.is_err());
            assert!(inside.bash("echo bad > token").await.is_err());
            let home = Sandbox::with_root(root.parent().unwrap().to_owned());
            assert!(home.bash("echo bad > outside").await.is_err());
        });
        assert_eq!(std::fs::read(outside).unwrap(), b"outside");
        for name in paths {
            assert_eq!(std::fs::read(root.join(name)).unwrap(), b"synthetic");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ordinary_and_linked_git_metadata_are_read_only_but_inspectable() {
        let base = unique_root("git-metadata");
        let main = base.join("main project");
        let linked = base.join("linked project");
        let git = main.join(".git");
        let worktree = git.join("worktrees/linked");
        for dir in [
            &linked,
            &worktree,
            &git.join("objects"),
            &git.join("refs/heads"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // Ordinary and linked empty repositories with a shared metadata tree.
        for dir in [&git, &worktree] {
            std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        }
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", worktree.display()),
        )
        .unwrap();
        std::fs::write(worktree.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            worktree.join("gitdir"),
            format!("{}/.git\n", linked.display()),
        )
        .unwrap();
        std::fs::create_dir(git.join(".ssh")).unwrap();
        std::fs::write(git.join(".ssh/token"), "synthetic").unwrap();
        std::fs::hard_link(git.join(".ssh/token"), git.join("linked-token")).unwrap();
        for root in [main, linked.clone()] {
            let sandbox = Sandbox::with_root(root.clone());
            std::fs::write(root.join("a"), "untracked").unwrap();
            let out = sandbox
                .bash(
                    r#"set -e
                git status --porcelain
                git rev-parse --is-inside-work-tree
                for file in .ssh/token linked-token; do
                    test -z "$(cat "$(git rev-parse --git-common-dir)/$file" 2>/dev/null || true)"
                done
                if (echo bad > "$(git rev-parse --git-dir)/HEAD"); then exit 1; fi
                if (echo bad > "$(git rev-parse --git-common-dir)/HEAD"); then exit 1; fi
                if rm -f .git; then exit 1; fi
                echo ok > a
            "#,
                )
                .await
                .unwrap();
            assert!(out.contains("?? a") && out.contains("true"), "{out}");
            assert_eq!(std::fs::read(root.join("a")).unwrap(), b"ok\n");
        }
        std::fs::write(linked.join(".git"), format!("gitdir: {}\n", base.display())).unwrap();
        let sandbox = Sandbox::with_root(linked);
        assert!(sandbox.bash("echo bad > a").await.is_err());
        assert_eq!(
            std::fs::read(sandbox.config.workspace_root.join("a")).unwrap(),
            b"ok\n"
        );
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn only_the_approved_call_and_its_children_reach_local_sockets() {
        use std::net::{TcpListener, TcpStream};
        use std::os::unix::net::{UnixListener, UnixStream};

        let root = unique_root("one-network-call");
        let sandbox = Sandbox::with_root(root.clone());
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = tcp.local_addr().unwrap();
        let socket = root.join("test.sock");
        let unix = UnixListener::bind(&socket).unwrap();
        tcp.set_nonblocking(true).unwrap();
        unix.set_nonblocking(true).unwrap();
        // Positive controls for both listeners before testing the offline tool.
        drop(TcpStream::connect(address).unwrap());
        drop(UnixStream::connect(socket).unwrap());
        tcp.accept().unwrap();
        unix.accept().unwrap();
        let program = format!(
            r#"import socket
for family, dest in [(socket.AF_INET, ('127.0.0.1', {})), (socket.AF_UNIX, 'test.sock')]:
    try:
        with socket.socket(family, socket.SOCK_STREAM) as sock:
            sock.settimeout(1)
            sock.connect(dest)
        print('connected')
    except PermissionError:
        print('blocked')
    try:
        with socket.socket(family, socket.SOCK_STREAM) as sock:
            sock.bind(('127.0.0.1', 0) if family == socket.AF_INET else 'server.sock')
            sock.listen()
        print('listening')
    except PermissionError:
        print('listener blocked')
"#,
            address.port()
        );
        std::fs::write(root.join("local.py"), program).unwrap();
        let command = "python3 local.py && echo done";
        let args =
            serde_json::json!({"command":command,"network":true,"reason":"Check local listeners"});
        let call = ToolCall::new("net", "bash", args.to_string());
        let cancel = Arc::new(AtomicBool::new(false));
        for network in [false, true, false] {
            let out = if network {
                let ToolOutcome::Pending(approval) = sandbox
                    .execute_tool_cancellable(&call, None, false, cancel.clone())
                    .await
                    .unwrap()
                else {
                    panic!("network requires approval")
                };
                assert!(
                    matches!(&approval.review, Review::Shell { reason: Some(reason), full_access: false, .. } if reason == "Check local listeners")
                );
                assert!(tcp.accept().is_err() && unix.accept().is_err());
                let result = sandbox
                    .execute_tool_cancellable(&call, Some(approval), false, cancel.clone())
                    .await
                    .unwrap();
                let ToolOutcome::Complete { output, .. } = result else {
                    panic!("approval did not run")
                };
                output
            } else {
                sandbox.bash(command).await.unwrap()
            };
            let expected = if network { "connected" } else { "blocked" };
            assert_eq!(
                out,
                format!("{expected}\nlistener blocked\n{expected}\nlistener blocked\ndone\n")
            );
            assert_eq!(tcp.accept().is_ok(), network);
            assert_eq!(unix.accept().is_ok(), network);
        }
        assert!(matches!(
            sandbox
                .execute_tool_cancellable(&call, None, false, cancel)
                .await
                .unwrap(),
            ToolOutcome::Pending(_)
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn full_access_is_explicit_and_never_inherited_or_replayed() {
        let root = unique_root("full-access");
        let mut sandbox = Sandbox::new(SandboxConfig {
            workspace_root: root.canonicalize().unwrap(),
            permission_mode: PermissionMode::Auto,
            os_isolation: OsIsolation::Off,
            ..SandboxConfig::default()
        });
        let marker = root.join("ran");
        let command = "echo ran >> ran; exit 7";
        let args =
            serde_json::json!({"command":command,"network":true,"reason":"Test the exit status"});
        let call = ToolCall::new("full", "bash", args.to_string());
        let cancel = Arc::new(AtomicBool::new(false));
        assert!(sandbox.bash(command).await.is_err());
        let ToolOutcome::Pending(approval) = sandbox
            .execute_tool_cancellable(&call, None, false, cancel.clone())
            .await
            .unwrap()
        else {
            panic!("Auto may not grant Full Access")
        };
        assert!(matches!(
            &approval.review,
            Review::Shell {
                full_access: true,
                reason: Some(_),
                ..
            }
        ));
        assert!(!marker.exists());
        let error = sandbox
            .execute_tool_cancellable(&call, Some(approval), false, cancel.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exit status: 7"));
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran\n");
        let ToolOutcome::Pending(approval) = sandbox
            .execute_tool_cancellable(&call, None, false, cancel.clone())
            .await
            .unwrap()
        else {
            panic!("approval carried forward")
        };
        sandbox.network_requests = false;
        assert!(sandbox
            .execute_tool_cancellable(&call, Some(approval), false, cancel.clone())
            .await
            .is_err());
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "ran\n");
        assert!(sandbox.write_file(".env", "x").await.is_err());
        assert!(!sandbox.offers(permissions::ToolKind::Shell));
        sandbox.network_requests = true;
        sandbox.config.allow_shell = false;
        assert!(sandbox
            .execute_tool_cancellable(&call, None, false, cancel.clone())
            .await
            .is_err());
        sandbox.config.allow_shell = true;
        sandbox.set_mode(PermissionMode::ReadOnly);
        assert!(sandbox
            .execute_tool_cancellable(&call, None, false, cancel)
            .await
            .is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bash_separates_host_processes_and_persistent_storage() {
        let base = unique_root("host");
        let dir = base.join("workspace");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(base.join("host"), "original").unwrap();
        let sandbox = Sandbox::with_root(dir.clone());
        let pid = std::process::id();
        let result = sandbox
            .bash(&format!(
                r#"set -e
            test ! -e /proc/{pid}
            if kill -0 {pid}; then exit 1; fi
            grep -E '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
            grep -E '^CapEff:[[:space:]]+0+$' /proc/self/status
            test -c /dev/null && test ! -e /dev/tty0 && test ! -t 0
            if read line; then exit 1; fi
            test -r /etc/hosts
            test ! -e ../host
            echo scratch > ../host
            if (echo bad > /outside); then exit 1; fi
            echo hello > a; mv a b; echo ok > b; cat b; rm b
        "#
            ))
            .await
            .unwrap();
        assert!(result.contains("ok"));
        assert_eq!(std::fs::read(base.join("host")).unwrap(), b"original");
        assert!(!dir.join("b").exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn advisory_denylist_still_blocks_obvious_footguns() {
        let dir = unique_root("advisory");
        let sandbox = Sandbox::with_root(dir);
        let err = sandbox.bash("rm -rf /").await.unwrap_err();
        assert!(err.to_string().contains("blocked dangerous command"));
    }

    #[tokio::test]
    async fn permission_modes_gate_tools() {
        let mut sandbox = Sandbox::with_root(unique_root("perm"));
        sandbox.set_mode(PermissionMode::ReadOnly);
        let err = sandbox.read_file("missing.txt", 1, DEFAULT_READ_LIMIT).await.unwrap_err();
        assert!(err.to_string().contains("file not found"));
        assert!(sandbox.write_file("x.txt", "y").await.is_err());
        assert!(sandbox.edit_file("x.txt", "a", "b").await.is_err());
        assert!(sandbox.bash("echo hi").await.is_err());
        sandbox.set_mode(PermissionMode::Ask);
        assert!(sandbox
            .write_file("x.txt", "y")
            .await
            .unwrap_err()
            .to_string()
            .contains("approval"));
        sandbox.config.allow_shell = false;
        sandbox.set_mode(PermissionMode::Auto);
        sandbox.write_file("x.txt", "y").await.unwrap();
        assert!(sandbox
            .bash("echo hi")
            .await
            .unwrap_err()
            .to_string()
            .contains("allow_shell"));
    }

    #[tokio::test]
    async fn redesign_executor_rejects_bad_arguments_before_side_effects() {
        let sandbox = Sandbox::with_root(unique_root("bad-args"));
        for (name, args) in [
            ("list_files", "[]"),
            ("list_files", r#"{"path":0}"#),
            (
                "write_file",
                r#"{"path":"made","content":"x","extra":true}"#,
            ),
            ("write_file", r#"{"path":"a","path":"made","content":"x"}"#),
            ("bash", r#"{"command":"true","network":"yes"}"#),
            ("bash", r#"{"command":"true","network":true}"#),
            ("bash", r#"{"command":"true","network":true,"reason":"  "}"#),
        ] {
            let call = ToolCall::new("1", name, args);
            assert!(sandbox.execute_tool(&call).await.is_err(), "{args}");
        }
        assert!(!sandbox.config.workspace_root.join("made").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn redesign_shell_protects_git_and_uses_private_tmp() {
        let root = unique_root("private-tmp");
        std::fs::create_dir(root.join(".git")).unwrap();
        let sandbox = Sandbox::with_root(root.clone());
        sandbox.bash("printf ok > inside").await.unwrap();
        assert_eq!(std::fs::read(root.join("inside")).unwrap(), b"ok");
        assert!(sandbox.bash("printf bad > .git/HEAD").await.is_err());
        let scratch = format!("/tmp/chat-tui-scratch-{}", std::process::id());
        sandbox
            .bash(&format!("printf temp > {scratch}"))
            .await
            .unwrap();
        assert!(!Path::new(&scratch).exists());
        sandbox.bash(&format!("test ! -e {scratch}")).await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn execute_tool_refuses_unknown_tools_and_denied_kinds() {
        let dir = unique_root("dispatch");
        let mut sandbox = Sandbox::with_root(dir);
        sandbox.set_mode(PermissionMode::ReadOnly);

        let unknown = ToolCall::new("1", "rm_file", "{}");
        let err = sandbox.execute_tool(&unknown).await.unwrap_err();
        assert!(err.to_string().contains("unknown tool"));

        let bash = ToolCall::new("2", "bash", r#"{"command":"echo hi"}"#);
        let err = sandbox.execute_tool(&bash).await.unwrap_err();
        assert!(err.to_string().contains("permission denied"));
    }

    #[tokio::test]
    async fn execute_tool_runs_allowed_kinds_end_to_end() {
        let dir = unique_root("dispatch-ok");
        let sandbox = Sandbox::with_root(dir);
        let write = ToolCall::new("1", "write_file", r#"{"path":"a.txt","content":"hello"}"#);
        sandbox.execute_tool(&write).await.unwrap();
        let read = ToolCall::new("2", "read_file", r#"{"path":"a.txt"}"#);
        assert!(sandbox.execute_tool(&read).await.unwrap().contains("hello"));
        let list = ToolCall::new("3", "list_files", "{}");
        assert!(sandbox.execute_tool(&list).await.unwrap().contains("a.txt"));
    }

    #[tokio::test]
    async fn execute_tool_reports_truncated_arguments_explicitly() {
        let dir = unique_root("trunc-args");
        let sandbox = Sandbox::with_root(dir);
        // Unterminated JSON — what a stream cut mid-arguments leaves behind.
        let call = ToolCall::new("1", "read_file", r#"{"path": "#);
        let err = sandbox.execute_tool(&call).await.unwrap_err();
        assert!(err.to_string().contains("truncated"), "unexpected: {err}");
        assert!(!err.to_string().contains("smaller edits"));
    }

    #[tokio::test]
    async fn read_file_serves_numbered_windows() {
        let dir = unique_root("read-window");
        let body: String = (1..=600).map(|i| format!("line {i}\n")).collect();
        fs::write(dir.join("big.txt"), body).await.unwrap();
        let sandbox = Sandbox::with_root(dir);

        // First window: 250 numbered lines plus a pointer onward.
        let out = sandbox.read_file("big.txt", 1, 250).await.unwrap();
        assert!(out.contains("lines 1-250 of 600"), "header: {out}");
        assert!(out.contains("1│line 1"));
        assert!(out.contains("250│line 250"));
        assert!(!out.contains("line 251"));
        assert!(
            out.contains("offset 251"),
            "footer must point onward: {out}"
        );

        // A later window; the tail carries no onward pointer.
        let out = sandbox.read_file("big.txt", 551, 250).await.unwrap();
        assert!(out.contains("lines 551-600 of 600"), "header: {out}");
        assert!(!out.contains("more line"));

        // Past the end: informative, not a crash.
        let out = sandbox.read_file("big.txt", 700, 250).await.unwrap();
        assert!(out.contains("past the end"), "{out}");

        // Empty file: plain and simple.
        let out = sandbox.read_file("empty-missing", 1, 250).await;
        assert!(out.is_err(), "a missing file is still an error");
    }

    #[tokio::test]
    async fn write_and_edit_report_line_stats() {
        let dir = unique_root("stats");
        let sandbox = Sandbox::with_root(dir);

        // New file: additions only.
        let out = sandbox.write_file("a.txt", "one\ntwo\n").await.unwrap();
        assert_eq!(out, "wrote a.txt (+2)");

        // Overwrite: additions and removals.
        let out = sandbox
            .write_file("a.txt", "one\ntwo\nthree\nfour\nfive\n")
            .await
            .unwrap();
        assert_eq!(out, "wrote a.txt (+5 -2)");

        // Edit: one line replaced by two.
        let out = sandbox
            .edit_file("a.txt", "three", "three-a\nthree-b")
            .await
            .unwrap();
        assert_eq!(out, "edited a.txt (+2 -1)");
    }

    #[test]
    fn output_truncation_never_panics_on_multibyte_boundaries() {
        let mut stdout = Vec::new();
        // Multi-byte characters straddling the truncation point.
        while stdout.len() < MAX_TOOL_OUTPUT_BYTES + 16 {
            stdout.extend_from_slice("é".as_bytes());
        }
        let truncated = format_shell_parts(&stdout, &[], "0", false);
        assert!(truncated.len() <= MAX_TOOL_OUTPUT_BYTES + "\n... truncated".len());
        assert!(truncated.ends_with("... truncated"));
    }
}
