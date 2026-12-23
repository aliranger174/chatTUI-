//! Seatbelt profile used for both the bounded probe and each protected launch.

use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

const PROFILE: &str = r##"(version 1)
(deny default)
(allow process-fork)
(allow signal process-info* (target same-sandbox))
(allow sysctl-read (sysctl-name-prefix "hw.") (sysctl-name "kern.argmax")
    (sysctl-name "kern.osrelease") (sysctl-name "kern.ostype") (sysctl-name "kern.osversion"))
(allow file-read-metadata (path-ancestors (param "WORKSPACE")) (path-ancestors (param "SCRATCH"))
    (literal "/etc") (literal "/tmp") (literal "/var") (literal "/dev") (literal "/usr"))
(allow file-read* file-map-executable process-exec
    (subpath "/bin") (subpath "/sbin") (subpath "/usr/bin") (subpath "/usr/sbin")
    (subpath "/usr/lib") (subpath "/usr/libexec") (subpath "/System/Library")
    (subpath "/System/Cryptexes/OS") (subpath "/System/Volumes/Preboot/Cryptexes/OS")
    (subpath "/Library/Developer/CommandLineTools")
    (subpath "/Applications/Xcode.app/Contents/Developer")
    (subpath (param "WORKSPACE")) (subpath (param "SCRATCH")))
(allow file-read* (literal "/") (subpath "/usr/share") (literal "/private/etc/passwd")
    (literal "/dev/null") (literal "/dev/random") (literal "/dev/urandom"))
(allow file-write-data (literal "/dev/null"))
(allow file-write* (subpath (param "WORKSPACE")) (subpath (param "SCRATCH")))
(deny file-write-unlink (literal (param "WORKSPACE")) (literal (param "SCRATCH")))
(deny file-write* (regex #"/[.][gG][iI][tT](/|$)"))
"##;

const NETWORK: &str = r#"(allow network-outbound (remote ip "*:*") (literal "/private/var/run/mDNSResponder"))
(allow mach-lookup (global-name "com.apple.dnssd.service"))
(allow file-read* (literal "/private/etc/hosts") (literal "/private/etc/resolv.conf")
    (literal "/private/var/run/resolv.conf") (literal "/private/etc/ssl/cert.pem"))
"#;

pub(super) fn command(
    executable: &Path,
    workspace: &Path,
    scratch: &Path,
    git: &[PathBuf],
    protected: &[PathBuf],
    network: bool,
    script: &str,
) -> Result<Command> {
    let mut cmd = Command::new(executable);
    let mut profile = PROFILE.to_owned();
    // Keep paths out of the Scheme source, including quotes and backslashes.
    let mut parameter = |name: &str, path: &Path| -> Result<()> {
        ensure!(path.is_absolute(), "Seatbelt requires absolute paths");
        let value = path.to_str().context("Seatbelt requires UTF-8 paths")?;
        cmd.arg(format!("-D{name}={value}"));
        Ok(())
    };
    for (name, path) in [("WORKSPACE", workspace), ("SCRATCH", scratch)] {
        ensure!(
            path.canonicalize()? == path && path.is_dir(),
            "sandbox directory changed"
        );
        parameter(name, path)?;
    }
    if network {
        profile.push_str(NETWORK);
    }
    for (i, path) in git.iter().enumerate() {
        ensure!(path.canonicalize()? == *path, "Git metadata path changed");
        parameter(&format!("GIT{i}"), path)?;
        profile.push_str(&format!(
            "(allow file-read-metadata (path-ancestors (param \"GIT{i}\")))\n\
             (allow file-read* (subpath (param \"GIT{i}\")))\n\
             (deny file-write* (subpath (param \"GIT{i}\")))\n"
        ));
    }
    for (i, path) in protected.iter().enumerate() {
        // Missing credential files can still have symlinked parents.
        let mut existing = path.as_path();
        while !existing.try_exists()? {
            ensure!(!existing.is_symlink(), "private path changed");
            existing = existing.parent().context("invalid private path")?;
        }
        ensure!(existing.canonicalize()? == existing, "private path changed");
        parameter(&format!("PRIVATE{i}"), path)?;
        profile.push_str(&format!(
            "(deny file-read* file-write* file-map-executable process-exec (subpath (param \"PRIVATE{i}\")))\n"
        ));
    }
    // Signal from inside Seatbelt before the model's command can write
    // anything. exec preserves the supervisor's PID and the exact argv.
    cmd.args(["-p", &profile, "--", "/bin/sh", "-c"])
        .arg(r#"printf '\000' || exit 125; exec "$@""#)
        .args(["chat-tui", "/bin/sh", "-c", script]);
    Ok(cmd)
}

pub(super) fn check_launch(stdout: &mut Vec<u8>, stderr: &[u8]) -> Result<()> {
    ensure!(
        stdout.first() == Some(&0),
        "Seatbelt could not start the command. {}",
        String::from_utf8_lossy(stderr).trim()
    );
    stdout.remove(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    const SEATBELT: &str = "/usr/bin/sandbox-exec";

    #[test]
    fn launcher_signals_before_running_the_unchanged_script_once() {
        let workspace = std::env::temp_dir().join(format!("seatbelt-start-{}", std::process::id()));
        fs::create_dir(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let scratch = workspace.join("scratch");
        fs::create_dir(&scratch).unwrap();
        let script = r#"test "$0" = /bin/sh && test "$#" = 0 || exit 9
            printf x >> count
            printf '\000user data'
            printf 'sandbox-exec: profile failed' >&2
            exit 125"#;
        let cmd = command(
            Path::new(SEATBELT),
            &workspace,
            &scratch,
            &[],
            &[],
            false,
            script,
        )
        .unwrap();
        // Run just the post-wrapper arguments in a temporary directory. This
        // tests the launch protocol independently of Seatbelt's availability.
        let mut args = cmd.get_args().skip_while(|&arg| arg != "--").skip(1);
        let mut output = Command::new(args.next().unwrap())
            .args(args)
            .env_clear()
            .current_dir(&workspace)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(125));
        assert_eq!(output.stdout, b"\0\0user data");
        assert_eq!(output.stderr, b"sandbox-exec: profile failed");
        check_launch(&mut output.stdout, &output.stderr).unwrap();
        assert_eq!(output.stdout, b"\0user data");
        let error = check_launch(&mut Vec::new(), &output.stderr).unwrap_err();
        assert!(error.to_string().contains("profile failed"));
        assert!(check_launch(&mut b"unmarked".to_vec(), &[]).is_err());
        assert_eq!(fs::read(workspace.join("count")).unwrap(), b"x");
        fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn paths_are_literal_parameters_and_shell_arguments_stay_separate() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let workspace = root.join(format!("chat tui \"\\ = {}", std::process::id()));
        let alias = workspace.with_extension("link");
        fs::create_dir(&workspace).unwrap();
        symlink(&workspace, &alias).unwrap();
        let scratch = workspace.join("scratch");
        fs::create_dir(&scratch).unwrap();
        let git = [
            workspace.join(".git"),
            workspace.join("linked worktree/.git"),
        ];
        for path in &git {
            fs::create_dir_all(path).unwrap();
        }
        let protected = [workspace.join(".cargo/credentials.toml")];
        let script = "printf '%s' 'single argument'\n";
        let build = |dir: &Path, network| {
            command(
                Path::new(SEATBELT),
                dir,
                &scratch,
                &git,
                &protected,
                network,
                script,
            )
        };
        // The caller resolves the user-selected path. A symlink at launch
        // must not silently change the directory approved for writing.
        assert!(build(&alias, false).is_err());
        let resolved = alias.canonicalize().unwrap();
        let changed_git = [alias.join(".git")];
        let changed_private = [alias.join(".cargo/credentials.toml")];
        for (git, private) in [(&changed_git[..], &[][..]), (&[][..], &changed_private[..])] {
            assert!(command(
                Path::new(SEATBELT),
                &resolved,
                &scratch,
                git,
                private,
                false,
                script
            )
            .is_err());
        }
        for network in [false, true] {
            let cmd = build(&resolved, network).unwrap();
            assert_eq!(cmd.get_program(), SEATBELT);
            let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
            let (prefix, shell) = args.split_at(args.iter().position(|&arg| arg == "--").unwrap());
            assert!(shell.starts_with(&["--", "/bin/sh", "-c"]));
            assert!(shell.ends_with(&["/bin/sh", "-c", script]));
            let profile = prefix[prefix.iter().position(|&s| s == "-p").unwrap() + 1];
            assert!(!profile.contains(workspace.to_str().unwrap()));
            for path in [&workspace, &scratch, &git[0], &git[1], &protected[0]] {
                assert!(prefix.iter().any(|arg| arg.split_once('=').is_some_and(
                    |(key, value)| key.starts_with("-D") && value == path.to_str().unwrap()
                )));
            }
            assert!(profile.contains("(deny default)"));
            assert_eq!(profile.contains("(allow network-outbound"), network);
            assert!(
                !profile.contains("(allow network*") && !profile.contains("(allow network-inbound")
            );
        }
        fs::remove_file(alias).unwrap();
        fs::remove_dir_all(workspace).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_protects_files_and_only_the_network_profile_reaches_loopback() {
        use std::net::TcpListener;
        use std::os::unix::net::UnixListener;

        let base = Path::new("/private/tmp").join(format!("tui-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        let workspace = base.join("a b\"\\");
        let scratch = base.join("scratch");
        let git = [workspace.join(".git"), base.join("common.git")];
        let protected = [workspace.join(".ssh")];
        for dir in [&workspace, &scratch, &git[0], &git[1], &protected[0]] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(protected[0].join("key"), "synthetic").unwrap();
        symlink(&protected[0], workspace.join("alias")).unwrap();
        fs::write(git[1].join("HEAD"), "synthetic").unwrap();
        let run = |network, script: &str| {
            let mut output = command(
                Path::new(SEATBELT),
                &workspace,
                &scratch,
                &git,
                &protected,
                network,
                script,
            )
            .unwrap()
            .current_dir(&workspace)
            .env_clear()
            .env("TMPDIR", &scratch)
            .output()
            .unwrap();
            check_launch(&mut output.stdout, &output.stderr).unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let files = r#"set -e
            echo ok > project
            echo ok > "$TMPDIR/test"
            /bin/cat ../common.git/HEAD
            if /bin/cat .ssh/key; then exit 1; fi
            if /bin/cat alias/key; then exit 1; fi
            if (echo test > .ssh/key); then exit 1; fi
            if (echo test > .git/HEAD); then exit 1; fi
            if (echo test > ../common.git/HEAD); then exit 1; fi
            if (echo test > ../outside); then exit 1; fi"#;
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let unix = UnixListener::bind(workspace.join("local.sock")).unwrap();
        unix.set_nonblocking(true).unwrap();
        tcp.set_nonblocking(true).unwrap();
        // Darwin nc can return failure for -zU even on a successful connect.
        // Observe the actual listener instead of inferring access from exit codes.
        Command::new("/usr/bin/nc")
            .args(["-zU", "local.sock"])
            .current_dir(&workspace)
            .env_clear()
            .status()
            .unwrap();
        unix.accept().expect("Unix socket positive control");
        let connect =
            format!("/usr/bin/nc -nz -G 1 127.0.0.1 {port}; /usr/bin/nc -zU local.sock; echo done");
        for network in [false, true, false] {
            assert_eq!(run(network, files), "synthetic");
            assert!(run(network, &connect).ends_with("done\n"));
            assert_eq!(tcp.accept().is_ok(), network);
            assert_eq!(
                unix.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
        assert!(!base.join("outside").exists());
        fs::remove_dir_all(base).unwrap();
    }
}
