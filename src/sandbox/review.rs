//! A review lives only in its pending tool round. A positive answer consumes it.

use super::os_isolation::ShellStatus;
use super::permissions::{Decision, PermissionMode, ToolKind};
use super::{count_file_lines, read_limited_file, Access, Sandbox};
use crate::api::types::{ToolCall, MAX_REQUEST_BYTES};
use crate::tools::Arguments;
use anyhow::{bail, ensure, Context, Result};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::fs;

#[derive(Debug, PartialEq, Eq)]
pub enum Review {
    File {
        path: String,
        before: Option<String>,
        after: String,
        edit: bool,
    },
    Shell {
        command: String,
        cwd: String,
        reason: Option<String>,
        full_access: bool,
    },
    Web {
        recipient: String,
        argument: String,
        search: bool,
    },
}

#[derive(Debug)]
pub struct Approval {
    call: ToolCall,
    workspace: PathBuf,
    mode: PermissionMode,
    pub review: Review,
}

impl Approval {
    pub fn call(&self) -> &ToolCall {
        &self.call
    }

    pub fn can_grant_edits(&self) -> bool {
        matches!(self.review, Review::File { edit: true, .. }) && self.mode == PermissionMode::Ask
    }
}

#[derive(Debug)]
pub enum ToolOutcome {
    Pending(Box<Approval>),
    Complete {
        output: String,
        grant: Option<PathBuf>,
    },
}

impl Sandbox {
    pub async fn execute_tool_cancellable(
        &self,
        call: &ToolCall,
        approved: Option<Box<Approval>>,
        grant_file: bool,
        cancel: Arc<AtomicBool>,
    ) -> Result<ToolOutcome> {
        ensure!(
            !cancel.load(Ordering::SeqCst),
            "tool interrupted before it started"
        );
        ensure!(
            !call.id.trim().is_empty() && call.id.len() <= 256,
            "invalid tool call ID"
        );
        let kind = ToolKind::from_tool_name(&call.name).context("unknown tool")?;
        let args = Arguments::parse(call)?;
        let network = matches!(&args, Arguments::Bash(bash) if bash.network);
        let ask = match self.decision(kind, network) {
            Decision::Deny(reason) => bail!("permission denied: {reason}"),
            Decision::Ask => true,
            Decision::Allow => false,
        };
        let root = &self.config.workspace_root;
        ensure!(
            root.canonicalize()? == *root && root.is_dir(),
            "workspace changed — select it again"
        );
        if let Some(previous) = &approved {
            ensure!(
                previous.call() == call
                    && previous.workspace == *root
                    && previous.mode == self.config.permission_mode,
                "request, workspace or permission mode changed — approval expired"
            );
        }
        ensure!(
            !grant_file || approved.as_deref().is_some_and(Approval::can_grant_edits),
            "only a reviewed edit can grant edits to a file"
        );
        let reviewed = approved.as_ref().map(|approval| &approval.review);
        let pending = |review| {
            ToolOutcome::Pending(Box::new(Approval {
                call: call.clone(),
                workspace: root.clone(),
                mode: self.config.permission_mode,
                review,
            }))
        };
        let mut grant = None;
        let output = match args {
            Arguments::Read(args) => self.read_file(&args.path, args.offset, args.limit).await?,
            Arguments::List(path) => self.list_files(&path).await?,
            Arguments::Change { path, old, new } => {
                let full = self.resolve_path(&path, Access::Write)?;
                let edit = old.is_some();
                // A changed symlink can point at a previously granted file.
                // Always recheck the target and snapshot of a pending review.
                let review =
                    reviewed.is_some() || (ask && !(edit && self.edit_grants.contains(&full)));
                let mut before = None;
                let old_lines = match fs::symlink_metadata(&full).await {
                    Ok(meta) => {
                        ensure!(meta.is_file(), "not a regular file: {path}");
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            ensure!(
                                meta.nlink() == 1,
                                "refusing to replace a multiply linked file"
                            );
                        }
                        if edit || review {
                            let limit = if edit {
                                self.config.max_file_size
                            } else {
                                MAX_REQUEST_BYTES
                            };
                            let content = read_limited_file(&full, limit)
                                .await
                                .context("could not read the existing file for review")?;
                            let lines = content.lines().count() as u64;
                            before = Some(content);
                            lines
                        } else {
                            count_file_lines(&full).await.context("reading old file")?
                        }
                    }
                    Err(err) if !edit && err.kind() == std::io::ErrorKind::NotFound => 0,
                    Err(err) => return Err(err).context("checking target file"),
                };
                let (after, summary) = if let Some(old) = old {
                    let current = before.as_deref().context("missing edit target")?;
                    ensure!(
                        !old.is_empty() && current.contains(&old),
                        "old_string not found in file"
                    );
                    let count = current.matches(&old).count();
                    ensure!(
                        count == 1,
                        "old_string appears {count} times, must be unique for safe edit"
                    );
                    let content = current.replacen(&old, &new, 1);
                    self.ensure_content_size(&content)?;
                    (
                        content,
                        format!(
                            "edited {path} (+{} -{})",
                            new.lines().count(),
                            old.lines().count()
                        ),
                    )
                } else {
                    let removed = if old_lines > 0 {
                        format!(" -{old_lines}")
                    } else {
                        String::new()
                    };
                    let summary = format!("wrote {path} (+{}{removed})", new.lines().count());
                    (new, summary)
                };
                let relative = full
                    .strip_prefix(root)?
                    .to_str()
                    .context("file path is not UTF-8")?;
                let unchanged = matches!(reviewed,
                    Some(Review::File { path, before: snapshot, .. }) if path == relative && snapshot == &before);
                if review && !unchanged {
                    return Ok(pending(Review::File {
                        path: relative.to_owned(),
                        before,
                        after,
                        edit,
                    }));
                }
                if grant_file {
                    grant = Some(full.clone());
                }
                let parent = full.parent().context("missing parent directory")?;
                if !edit {
                    fs::create_dir_all(parent)
                        .await
                        .context("creating parent dirs")?;
                }
                self.check_parent(parent)?;
                ensure!(
                    self.resolve_path(&path, Access::Write)? == full,
                    "file path changed — review again"
                );
                self.atomic_write_file(full, after, (review || edit).then_some(before))
                    .await?;
                summary
            }
            Arguments::Bash(args) => {
                self.prepare_shell(&args.command)?;
                let full_access = self.shell == ShellStatus::FullAccess;
                let same_access = matches!(reviewed,
                    Some(Review::Shell { full_access: previous, .. }) if *previous == full_access);
                if ask && !same_access {
                    return Ok(pending(Review::Shell {
                        command: args.command,
                        cwd: root
                            .to_str()
                            .context("workspace path is not UTF-8")?
                            .to_owned(),
                        reason: network.then_some(args.reason),
                        full_access,
                    }));
                }
                self.bash_cancellable(args.command, network, cancel).await?
            }
            Arguments::Web(request) => {
                if reviewed.is_none() {
                    return Ok(pending(Review::Web {
                        recipient: request.recipient().to_owned(),
                        argument: request.argument().to_owned(),
                        search: call.name == "web_search",
                    }));
                }
                request.run().await?
            }
        };
        Ok(ToolOutcome::Complete { output, grant })
    }
}
