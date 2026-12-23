//! Bubblewrap gets an allowlist of mounts, a seccomp program, and a separate
//! channel for its own launch status. No model text is parsed by the wrapper.
use super::{seccomp, Mounts};
use anyhow::{ensure, Context, Result};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::{fs::OpenOptionsExt, process::CommandExt};
use std::path::Path;
use std::process::Command;

/// A recursive workspace bind must not pull a host runtime, procfs or a
/// second writable tree into the command, even on the same filesystem.
pub(super) fn check_submounts(root: &Path) -> Result<()> {
    let mounts = std::fs::read("/proc/self/mountinfo").context("checking workspace mounts")?;
    ensure!(
        !has_submount(root, &mounts),
        "select a project without nested mounts"
    );
    Ok(())
}

fn has_submount(root: &Path, mounts: &[u8]) -> bool {
    use std::io::Write;
    let mut prefix = Vec::new();
    for &byte in root.as_os_str().as_encoded_bytes() {
        match byte {
            b' ' | b'\t' | b'\n' | b'\\' => write!(prefix, "\\{byte:03o}").unwrap(),
            _ => prefix.push(byte),
        }
    }
    prefix.push(b'/');
    mounts.split(|&b| b == b'\n').any(|line| {
        line.split(|&b| b == b' ')
            .nth(4)
            .is_some_and(|path| path.starts_with(&prefix))
    })
}

/// Pass a descriptor only across the wrapper's exec. Other concurrently
/// spawned processes still see CLOEXEC, and Bubblewrap closes it before sh.
fn pass(cmd: &mut Command, option: &str, fd: impl Into<OwnedFd>) {
    let fd = fd.into();
    cmd.arg(option).arg(fd.as_raw_fd().to_string());
    // SAFETY: the descriptor is owned by the closure. Only async-signal-safe
    // fcntl runs in the forked child, before exec, without allocation or locks.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn bind(cmd: &mut Command, path: &Path, writable: bool) -> Result<()> {
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    ensure!(
        !fd.metadata()?.is_symlink() && path.canonicalize()? == path,
        "mount path changed"
    );
    pass(
        cmd,
        if writable {
            "--bind-fd"
        } else {
            "--ro-bind-fd"
        },
        fd,
    );
    cmd.arg(path);
    Ok(())
}

pub(super) fn command(
    executable: &Path,
    workspace: &Path,
    mounts: &Mounts,
    network: bool,
    script: &str,
) -> Result<(Command, io::PipeReader)> {
    let mut cmd = Command::new(executable);
    cmd.args([
        "--die-with-parent",
        "--new-session",
        "--unshare-user",
        "--disable-userns",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--cap-drop",
        "ALL",
        "--proc",
        "/proc",
        "--remount-ro",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/run/chattui",
    ]);
    if !network {
        cmd.arg("--unshare-net");
    }
    for path in [
        "/bin",
        "/lib",
        "/lib64",
        "/usr/bin",
        "/usr/lib",
        "/usr/lib64",
        "/usr/libexec",
        "/usr/include",
        "/usr/share/locale",
        "/usr/share/zoneinfo",
        "/usr/share/git-core",
        "/etc/alternatives",
        "/etc/ld.so.cache",
        "/etc/localtime",
        "/etc/hosts",
    ] {
        cmd.args(["--ro-bind-try", path, path]);
    }
    if network {
        for path in [
            "/etc/resolv.conf",
            "/etc/nsswitch.conf",
            "/etc/ssl/certs",
            "/usr/share/ca-certificates",
        ] {
            cmd.args(["--ro-bind-try", path, path]);
        }
    }
    bind(&mut cmd, workspace, true)?;
    for path in &mounts.git {
        bind(&mut cmd, path, false)?;
    }
    for path in &mounts.private {
        if path.is_dir() {
            cmd.arg("--tmpfs").arg(path).arg("--remount-ro").arg(path);
        } else {
            cmd.args(["--ro-bind", "/dev/null"]).arg(path);
        }
    }
    pass(&mut cmd, "--seccomp", seccomp::filter(network)?);
    let (reader, writer) = io::pipe()?;
    pass(&mut cmd, "--json-status-fd", writer);
    cmd.args(["--remount-ro", "/", "--chdir"])
        .arg(workspace)
        .args(["--", "/bin/sh", "-c", script]);
    Ok((cmd, reader))
}

/// An exit record means the command actually ran, even for an exit status
/// of 1 or a diagnostic that sounds exactly like a wrapper error.
pub(super) fn check_launch(status: io::PipeReader, stderr: &[u8]) -> Result<()> {
    // The wrapper has exited. Never wait for an inherited writer to close.
    // SAFETY: status owns this private descriptor for the duration of fcntl.
    if unsafe { libc::fcntl(status.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    let mut records = Vec::new();
    if let Err(error) = status.take(4096).read_to_end(&mut records) {
        if error.kind() != io::ErrorKind::WouldBlock {
            return Err(error).context("reading Bubblewrap status");
        }
    }
    if records.split(|&b| b == b'\n').any(|line| {
        serde_json::from_slice::<serde_json::Value>(line).is_ok_and(|v| v["exit-code"].is_i64())
    }) {
        return Ok(());
    }
    let message = String::from_utf8_lossy(stderr);
    anyhow::bail!("Bubblewrap could not start the command. {}", message.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_mount_check_matches_whole_paths_and_mountinfo_escapes() {
        let mounts = b"21 0 1:1 / /work\\040dir rw - tmpfs tmpfs rw\n22 21 0:1 / /work\\040dir/one\\134two/proc rw - proc proc rw\n";
        assert!(has_submount(Path::new("/work dir"), mounts));
        assert!(has_submount(Path::new("/work dir/one\\two"), mounts));
        assert!(!has_submount(Path::new("/work"), mounts));
        assert!(!has_submount(Path::new("/work dir/one\\two/proc"), mounts));
    }

    #[test]
    fn launch_status_requires_an_exit_record_from_the_wrapper() {
        use std::io::Write;
        for (data, success) in [
            ("", false),
            ("{}", false),
            (r#"{"child-pid":4}"#, false),
            (r#"{"exit-code":7}"#, true),
        ] {
            let (reader, mut writer) = io::pipe().unwrap();
            writer.write_all(data.as_bytes()).unwrap();
            assert_eq!(check_launch(reader, b"bwrap: error").is_ok(), success);
            drop(writer);
        }
    }
}
