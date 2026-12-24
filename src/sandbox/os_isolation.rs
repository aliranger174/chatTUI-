//! The protected backend is required. Probe and execution use identical
//! wrappers, mounts, environment filtering, timeouts and process ownership.

use super::Sandbox;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use anyhow::Context;
#[cfg(unix)]
use anyhow::{ensure, Result};
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::{process::Command, time::Duration};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
mod macos;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")
))]
mod seccomp;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))
))]
mod seccomp {
    pub(super) fn filter(_: bool) -> std::io::Result<std::io::PipeReader> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported Linux seccomp ABI",
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OsIsolation {
    #[default]
    Auto,
    Off,
    Invalid,
}

impl OsIsolation {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "require" => Some(Self::Auto),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn backend(self) -> &'static str {
        match self {
            Self::Invalid => "invalid sandbox.os_isolation",
            _ if !cfg!(any(target_os = "linux", target_os = "macos")) => "unsupported platform",
            Self::Off => "isolation off",
            Self::Auto if cfg!(target_os = "linux") => "Bubblewrap + seccomp",
            Self::Auto => "sandbox-exec (Seatbelt)",
        }
    }

    pub fn initial_status(self) -> ShellStatus {
        match self {
            Self::Invalid => ShellStatus::Blocked(
                "Invalid sandbox.os_isolation. Choose auto, require or off".into(),
            ),
            _ if !cfg!(any(target_os = "linux", target_os = "macos")) => {
                ShellStatus::Blocked("Shell supervision unavailable on this platform".into())
            }
            Self::Off => ShellStatus::FullAccess,
            Self::Auto => ShellStatus::Unchecked,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellStatus {
    Unchecked,
    Available { network_error: Option<String> },
    Blocked(String),
    FullAccess,
}

#[derive(Debug)]
pub struct SetupError {
    network: bool,
    message: String,
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "shell setup failed: {}", self.message)
    }
}
impl std::error::Error for SetupError {}

impl Sandbox {
    pub fn block_shell(&mut self, failure: &SetupError) {
        if let ShellStatus::Available { network_error } = &mut self.shell {
            if failure.network {
                *network_error = Some(failure.message.clone());
            } else {
                self.shell = ShellStatus::Blocked(failure.message.clone());
            }
        }
    }
}

#[cfg(target_os = "linux")]
const EXECUTABLE: &str = "/usr/bin/bwrap";
#[cfg(target_os = "macos")]
const EXECUTABLE: &str = "/usr/bin/sandbox-exec";

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn probe(workspace: &Path, cancel: &AtomicBool) -> ShellStatus {
    probe_at(Path::new(EXECUTABLE), workspace, cancel)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn probe(_: &Path, _: &AtomicBool) -> ShellStatus {
    OsIsolation::Auto.initial_status()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn probe_at(executable: &Path, workspace: &Path, cancel: &AtomicBool) -> ShellStatus {
    let limit = Duration::from_secs(3);
    let mounts = match Mounts::inspect(workspace, cancel, limit) {
        Ok(mounts) => mounts,
        Err(error) => {
            return ShellStatus::Blocked(format!("Check the selected workspace. {error:#}"))
        }
    };
    let check = |network| -> Result<()> {
        let outcome = protected(
            executable,
            "printf ready",
            workspace,
            network,
            cancel,
            limit,
            &mounts,
        )?;
        ensure!(
            outcome.status.success() && outcome.stdout == b"ready",
            "{} probe failed. {}",
            executable.display(),
            String::from_utf8_lossy(&outcome.stderr).trim()
        );
        Ok(())
    };
    // Network-enabled is the base wrapper. A failure here must not take a
    // working offline sandbox away, and it can never replace a failed offline check.
    let network_error = check(true).err().map(|error| format!("{error:#}"));
    if let Err(error) = check(false) {
        let problem = if network_error.is_none() {
            "Network isolation failed"
        } else {
            "Protection failed"
        };
        let fix = if cfg!(target_os = "linux") {
            "Check /usr/bin/bwrap, required options and user namespaces"
        } else {
            "Check /usr/bin/sandbox-exec and the Seatbelt profile"
        };
        return ShellStatus::Blocked(format!("{problem}. {fix}. {error:#}"));
    }
    ShellStatus::Available { network_error }
}

#[cfg(unix)]
pub(super) fn run(
    script: &str,
    workspace: &Path,
    isolation: OsIsolation,
    network: bool,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<super::ShellOutcome> {
    ensure!(
        cfg!(any(target_os = "linux", target_os = "macos")),
        "unsupported shell platform"
    );
    if isolation == OsIsolation::Off {
        ensure!(network, "Full Access cannot enforce offline execution");
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        environment(&mut cmd, workspace);
        for key in ["HOME", "PATH", "USER", "LOGNAME"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        return super::run_shell_process(cmd, cancel, timeout);
    }
    ensure!(
        isolation == OsIsolation::Auto,
        "invalid sandbox.os_isolation"
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let started = std::time::Instant::now();
        let inspected = Mounts::inspect(workspace, cancel, timeout);
        ensure!(
            !cancel.load(std::sync::atomic::Ordering::SeqCst),
            "command interrupted before launch"
        );
        let remaining = timeout.saturating_sub(started.elapsed());
        ensure!(
            !remaining.is_zero(),
            "command timed out while checking the workspace"
        );
        let mounts = inspected.map_err(|error| SetupError {
            network: false,
            message: format!("Check the selected workspace. {error:#}"),
        })?;
        protected(
            Path::new(EXECUTABLE),
            script,
            workspace,
            network,
            cancel,
            remaining,
            &mounts,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    anyhow::bail!("unsupported shell platform")
}

#[cfg(unix)]
fn environment(cmd: &mut Command, workspace: &Path) {
    cmd.current_dir(workspace)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("LANG", "C.UTF-8")
        .env("GIT_OPTIONAL_LOCKS", "0");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn protected(
    executable: &Path,
    script: &str,
    workspace: &Path,
    network: bool,
    cancel: &AtomicBool,
    timeout: Duration,
    mounts: &Mounts,
) -> Result<super::ShellOutcome> {
    let setup = |error: anyhow::Error| SetupError {
        network,
        message: format!("{error:#}"),
    };
    #[cfg(target_os = "linux")]
    let (mut cmd, status) =
        linux::command(executable, workspace, mounts, network, script).map_err(setup)?;
    #[cfg(target_os = "linux")]
    let (home, tmp) = (Path::new("/run/chattui"), Path::new("/tmp"));
    #[cfg(target_os = "macos")]
    let scratch = Scratch::new().map_err(setup)?;
    #[cfg(target_os = "macos")]
    let (home, tmp) = (scratch.0.as_path(), scratch.0.as_path());
    #[cfg(target_os = "macos")]
    let mut cmd = macos::command(
        executable,
        workspace,
        tmp,
        &mounts.git,
        &mounts.private,
        network,
        script,
    )
    .map_err(setup)?;
    environment(&mut cmd, workspace);
    cmd.env("HOME", home)
        .env("TMPDIR", tmp)
        .env("TMP", tmp)
        .env("TEMP", tmp);
    let outcome = super::run_shell_process(cmd, cancel, timeout).map_err(|error| {
        if error.is::<std::io::Error>() {
            anyhow::Error::new(setup(error))
        } else {
            error
        }
    })?;
    #[cfg(target_os = "linux")]
    linux::check_launch(status, &outcome.stderr).map_err(setup)?;
    #[cfg(target_os = "macos")]
    let mut outcome = outcome;
    #[cfg(target_os = "macos")]
    macos::check_launch(&mut outcome.stdout, &outcome.stderr).map_err(setup)?;
    Ok(outcome)
}

#[cfg(target_os = "macos")]
struct Scratch(PathBuf);

#[cfg(target_os = "macos")]
impl Scratch {
    fn new() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = Path::new("/private/tmp").canonicalize()?;
        let path = dir.join(format!(
            "chat-tui-{}-{}",
            std::process::id(),
            super::FILE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

#[cfg(target_os = "macos")]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Paths exposed by the selected directory are rechecked for each launch.
/// Do not follow arbitrary project symlinks or trust a gitfile as authority to
/// mount an unrelated host directory.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct Mounts {
    git: Vec<PathBuf>,
    private: Vec<PathBuf>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Mounts {
    fn inspect(root: &Path, cancel: &AtomicBool, timeout: Duration) -> Result<Self> {
        let started = std::time::Instant::now();
        let check = || -> Result<()> {
            ensure!(
                !cancel.load(std::sync::atomic::Ordering::SeqCst),
                "workspace check interrupted"
            );
            ensure!(started.elapsed() < timeout, "workspace check timed out");
            Ok(())
        };
        check()?;
        use std::os::unix::fs::MetadataExt;
        ensure!(
            root.is_absolute() && root.is_dir() && root.canonicalize()? == root,
            "workspace changed — select it again"
        );
        let home = directories::BaseDirs::new().context("cannot locate home directory")?;
        let home = home.home_dir().canonicalize()?;
        ensure!(
            !home.starts_with(root)
                && super::canonicalize_deepest(&std::env::temp_dir()) != root
                && ![
                    "/tmp",
                    "/var/tmp",
                    "/private/tmp",
                    "/private/var/tmp",
                    "/home",
                    "/Users",
                    "/var",
                    "/private"
                ]
                .iter()
                .any(|p| root == Path::new(p))
                && ![
                    "/dev",
                    "/proc",
                    "/run",
                    "/sys",
                    "/etc",
                    "/usr",
                    "/bin",
                    "/lib",
                    "/lib64",
                    "/System",
                    "/private/etc",
                    "/private/var/run"
                ]
                .iter()
                .any(|p| root.starts_with(p))
                && !root
                    .ancestors()
                    .any(|p| super::private_path(p) || p.ends_with(".git")),
            "select a project directory outside protected or shared system paths"
        );
        #[cfg(target_os = "linux")]
        linux::check_submounts(root)?;
        let mut mounts = Self::default();
        let secrets = super::private_roots();
        ensure!(
            !secrets.iter().any(|path| root.starts_with(path)),
            "workspace is inside a private directory"
        );
        let mut links = std::collections::HashMap::new();
        let mut dirs = vec![(root.to_owned(), false)];
        while let Some((dir, in_git)) = dirs.pop() {
            check()?;
            for (index, entry) in std::fs::read_dir(&dir)?.enumerate() {
                if index % 128 == 0 {
                    check()?;
                }
                let entry = entry?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if super::private_path(&path) || secrets.contains(&path) {
                    ensure!(!kind.is_symlink(), "private path is a symlink");
                    mounts.private.push(path);
                } else if !in_git && path.ends_with(".git") {
                    ensure!(kind.is_file() || kind.is_dir(), "invalid Git metadata path");
                    if kind.is_file() {
                        let common = linked_git_dir(&path)?;
                        ensure!(
                            !root.starts_with(&common),
                            "workspace overlaps Git metadata"
                        );
                        if !common.starts_with(root) && !mounts.git.contains(&common) {
                            ensure!(
                                !secrets.iter().any(|path| common.starts_with(path)),
                                "Git metadata is inside a private directory"
                            );
                            #[cfg(target_os = "linux")]
                            linux::check_submounts(&common)?;
                            dirs.push((common.clone(), true));
                            mounts.git.push(common);
                        }
                    } else {
                        // Read-only Git mounts still need credential masks.
                        dirs.push((path.clone(), true));
                    }
                    mounts.git.push(path);
                } else if kind.is_dir() {
                    dirs.push((path, in_git));
                } else if kind.is_file() {
                    let meta = entry.metadata()?;
                    if meta.nlink() > 1 {
                        if in_git {
                            mounts.private.push(path);
                            continue;
                        }
                        let (_, paths) = links
                            .entry((meta.dev(), meta.ino()))
                            .or_insert_with(|| (meta.nlink(), Vec::new()));
                        paths.push(path);
                    }
                }
            }
        }
        // Build systems often link two outputs in the same project. Mask
        // every alias if even one name is outside the writable tree.
        for (count, paths) in links.into_values() {
            if paths.len() as u64 != count {
                mounts.private.extend(paths);
            }
        }
        mounts.private.sort_unstable();
        mounts.private.dedup();
        mounts.git.sort_unstable();
        mounts.git.dedup();
        Ok(mounts)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn linked_git_dir(gitfile: &Path) -> Result<PathBuf> {
    fn read_pointer(path: &Path) -> Result<String> {
        use std::io::Read;
        let meta = std::fs::symlink_metadata(path)?;
        ensure!(meta.is_file() && meta.len() <= 8192, "invalid Git pointer");
        let mut value = String::new();
        std::fs::File::open(path)?
            .take(8193)
            .read_to_string(&mut value)?;
        ensure!(
            value.len() <= 8192 && value.lines().count() == 1,
            "invalid Git pointer"
        );
        Ok(value.trim_end().to_owned())
    }
    let pointer = read_pointer(gitfile)?;
    let target = pointer
        .strip_prefix("gitdir: ")
        .context("invalid Git metadata pointer")?;
    let gitdir = gitfile
        .parent()
        .context("missing Git parent")?
        .join(target)
        .canonicalize()?;
    let worktrees = gitdir.parent().context("missing worktrees directory")?;
    let common = worktrees.parent().context("missing shared Git directory")?;
    ensure!(
        worktrees.ends_with("worktrees")
            && common.ends_with(".git")
            && !common.ancestors().any(super::private_path)
            && gitdir
                .join(read_pointer(&gitdir.join("commondir"))?)
                .canonicalize()?
                == common
            && gitdir
                .join(read_pointer(&gitdir.join("gitdir"))?)
                .canonicalize()?
                == gitfile,
        "unverified linked Git worktree"
    );
    Ok(common.to_owned())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::sandbox::{unique_root, Sandbox};

    #[test]
    fn isolation_config_parses_all_modes() {
        assert_eq!(OsIsolation::parse("auto"), Some(OsIsolation::Auto));
        assert_eq!(OsIsolation::parse("require"), Some(OsIsolation::Auto));
        assert_eq!(OsIsolation::parse("off"), Some(OsIsolation::Off));
        assert_eq!(OsIsolation::parse("REQUIRE"), Some(OsIsolation::Auto));
        assert_eq!(OsIsolation::parse("yolo"), None);
        assert_eq!(OsIsolation::parse(""), None);
        assert_eq!(OsIsolation::default(), OsIsolation::Auto);
    }

    /// C probe making the raw syscalls under test. Namespace flags are
    /// stable UAPI bits (linux/sched.h); signal 0 is a permission probe
    /// that kills nothing even if it were allowed.
    const PROBE_SOURCE: &str = r#"#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* Stable namespace-creation bits from linux/sched.h. */
#define CLONE_NEWNS   0x00020000UL
#define CLONE_NEWNET  0x40000000UL
#define CLONE_NEWUSER 0x10000000UL

static void report(const char *stage, long rc) {
    printf("%s rc=%ld errno=%d\n", stage, rc, rc == -1 ? errno : 0);
    fflush(stdout);
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    if (!strcmp(argv[1], "unshare_newuser")) {
        report("unshare_newuser", syscall(SYS_unshare, CLONE_NEWUSER));
    } else if (!strcmp(argv[1], "unshare_newnet")) {
        report("unshare_newnet", syscall(SYS_unshare, CLONE_NEWNET));
    } else if (!strcmp(argv[1], "unshare_newns")) {
        report("unshare_newns", syscall(SYS_unshare, CLONE_NEWNS));
    } else if (!strcmp(argv[1], "clone_newuser")) {
        long pid = syscall(SYS_clone, CLONE_NEWUSER | (unsigned long)SIGCHLD,
                           0, 0, 0, 0);
        if (pid == 0) _exit(0); /* only reachable if the clone succeeded */
        if (pid > 0) { waitpid((pid_t)pid, 0, 0); report("clone_newuser", 0); }
        else report("clone_newuser", -1);
    } else if (!strcmp(argv[1], "mount")) {
        mkdir("mnt", 0755);
        /* Plain mount: unprivileged it is EPERM anyway; the interesting
           assertion is that it stays EPERM under the filter too. */
        report("mount_direct", mount("tmpfs", "mnt", "tmpfs", 0, 0));
        /* The real-world chain: a user namespace grants CAP_SYS_ADMIN over
           a mount namespace, which is how an unprivileged `mount` can
           succeed at all. Denying the unshare must close it. */
        long rc = syscall(SYS_unshare, CLONE_NEWUSER | CLONE_NEWNS);
        report("unshare_user_mount_ns", rc);
        if (rc == 0) report("mount_in_ns", mount("tmpfs", "mnt", "tmpfs", 0, 0));
    } else if (!strcmp(argv[1], "kill_all")) {
        /* kill(-1, 0): probes permission for "every process we may signal"
           (the session-ending footgun) without delivering anything. */
        report("kill_minus1", kill(-1, 0));
    } else if (!strcmp(argv[1], "restricted")) {
        /* Invalid operations have no side effects even without a filter. */
        report("keyctl", syscall(SYS_keyctl, -1, 0, 0, 0, 0));
        report("bpf", syscall(SYS_bpf, -1, 0, 0));
        report("io_uring", syscall(SYS_io_uring_setup, 0, 0));
        report("setns", syscall(SYS_setns, -1, 0));
    } else {
        return 2;
    }
    return 0;
}
"#;

    #[tokio::test]
    async fn bash_preserves_namespace_mount_signal_and_privilege_denials() {
        let ws = unique_root("security");
        std::fs::write(ws.join("probe.c"), PROBE_SOURCE).unwrap();
        let sandbox = Sandbox::with_root(ws.clone());
        let out = sandbox.bash("set -e; cc -O1 -o probe probe.c; for op in unshare_newuser unshare_newnet unshare_newns clone_newuser mount kill_all restricted; do ./probe $op; done").await.unwrap();
        for label in [
            "unshare_newuser",
            "unshare_newnet",
            "unshare_newns",
            "clone_newuser",
            "mount_direct",
            "unshare_user_mount_ns",
            "kill_minus1",
            "keyctl",
            "bpf",
            "io_uring",
            "setns",
        ] {
            assert!(
                out.lines()
                    .any(|line| line == format!("{label} rc=-1 errno=1")),
                "{label} must fail with EPERM: {out}"
            );
        }
        assert!(!out.contains("mount_in_ns"));
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn missing_or_failing_wrappers_never_run_the_payload() {
        use std::os::unix::fs::PermissionsExt;
        let ws = unique_root("wrapper");
        let wrapper = ws.join("wrapper");
        let marker = ws.join("ran");
        assert!(matches!(
            probe_at(&wrapper, &ws, &AtomicBool::new(false)),
            ShellStatus::Blocked(_)
        ));
        let run = || {
            protected(
                &wrapper,
                "echo bad >> ran",
                &ws,
                false,
                &AtomicBool::new(false),
                Duration::from_secs(2),
                &Mounts::default(),
            )
        };
        assert!(run().err().unwrap().is::<SetupError>());
        std::fs::write(
            &wrapper,
            "#!/bin/sh\necho called >> launches\necho startup-failed >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = run().err().unwrap();
        assert!(error.is::<SetupError>() && error.to_string().contains("startup-failed"));
        assert_eq!(
            std::fs::read_to_string(ws.join("launches")).unwrap(),
            "called\n"
        );
        assert!(!marker.exists());
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn base_and_offline_probes_fail_independently() {
        use std::os::unix::fs::PermissionsExt;
        let ws = unique_root("variants");
        let wrapper = ws.join("wrapper");
        // Simulate an option mismatch in just one variant. The other
        // invocation must still start and run the actual protected probe.
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
test "$PATH" = /usr/bin:/bin:/usr/sbin:/sbin && test "$HOME" = /run/chattui || exit 2
test "$TMPDIR" = /tmp && test -z "$CARGO_HOME$CARGO_TARGET_DIR" || exit 3
case " $* " in
  *" --unshare-net "*) variant=offline;;
  *) variant=online;;
esac
if test -e "$variant-hang"; then exec /bin/sleep 30; fi
if test -e "$variant"; then echo "no $variant" >&2; exit 1; fi
exec /usr/bin/bwrap "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            probe(&ws, &AtomicBool::new(false)),
            ShellStatus::Available {
                network_error: None
            }
        );
        std::fs::write(ws.join("offline"), "").unwrap();
        assert!(
            matches!(probe_at(&wrapper, &ws, &AtomicBool::new(false)), ShellStatus::Blocked(message) if message.contains("Network isolation failed"))
        );
        std::fs::rename(ws.join("offline"), ws.join("online")).unwrap();
        assert!(
            matches!(probe_at(&wrapper, &ws, &AtomicBool::new(false)), ShellStatus::Available { network_error: Some(message) } if message.contains("no online"))
        );
        std::fs::rename(ws.join("online"), ws.join("online-hang")).unwrap();
        let start = std::time::Instant::now();
        assert!(
            matches!(probe_at(&wrapper, &ws, &AtomicBool::new(false)), ShellStatus::Available { network_error: Some(message) } if message.contains("timed out"))
        );
        assert!(start.elapsed() < Duration::from_secs(10));
        std::fs::remove_dir_all(ws).unwrap();
    }
}
