//! Explicit workspace inspection and editing commands for interactive clients.

use std::{
    path::{Component, Path},
    time::Duration,
};

use octoii_client::workspace::{
    ATTACHMENT_LIMIT, AttachmentData, AttachmentReply, DiffFile, DiffLine, DiffLineKind, DiffScope,
    WorkspaceAction, WorkspaceDiff, WorkspaceReply,
};
use octoii_core::{
    llm::InputContent,
    schema::{META, decode},
    view::ViewEvidence,
};
use octoii_ext_std::GitExtension;
use octoii_sandbox::{ChildProcess, CommandSpec, Executor, PtySize};
use serde::{Deserialize, Serialize};
use siphon_db::BlobStore;
use siphon_store::Durability;

use crate::{Error, LocalProfile, Node, Result};

const DIFF_LIMIT: usize = 768 * 1024;
const FILE_LIMIT: usize = 1024 * 1024;

impl Node {
    /// Uses the same registered workspace and executor as the agent. Inspection does not open a session.
    pub async fn workspace_action(
        &self,
        thread: &str,
        action: WorkspaceAction,
    ) -> Result<WorkspaceReply> {
        let profile = self.profile();
        let thread = profile.thread(thread).await?;
        let workspace = thread
            .workspace_id
            .as_deref()
            .ok_or(Error::InvalidService("this thread has no workspace"))?;
        let (host_device, _) = profile.workspace_checkout(workspace).await?;
        let local = host_device == profile.device_id();
        let prepared = if local {
            let root = profile.workspace_root(workspace).await?;
            if root.join(".git").exists() {
                GitExtension::new(root)
                    .existing_worktree(&thread.id)
                    .await
                    .map_err(Error::Extension)?
            } else {
                None
            }
        } else {
            None
        };
        let worktree = prepared.is_some();
        let meta = profile.thread_metadata(thread.scope_id).await?;
        let host = self.workspace_for_ui(&meta, prepared.as_deref()).await?;
        if host.host != host_device {
            return Err(Error::WorkspaceBindingChanged(workspace.to_owned()));
        }
        let root = host.directory.ok_or(Error::InvalidWorkspace)?;
        let executor = &host.executor;
        let repo = if local {
            Repository::Local(GitExtension::new(root.clone()))
        } else {
            Repository::Remote {
                executor,
                root: &root,
            }
        };
        match action {
            WorkspaceAction::Diff(scope) => {
                let baseline = profile.workspace_baseline(&thread.id).await?;
                let mut diff = workspace_diff(&repo, scope, baseline).await?;
                diff.root = Some(root.to_string_lossy().into_owned());
                diff.worktree = worktree;
                Ok(WorkspaceReply::Diff(diff))
            }
            WorkspaceAction::Revisions { old, new } => {
                let old = checked_revision(&repo, old.as_deref().unwrap_or("HEAD")).await?;
                let new = match new {
                    Some(new) => Some(checked_revision(&repo, &new).await?),
                    None => None,
                };
                let files = diff_revisions(&repo, &old, new.as_deref()).await?;
                Ok(WorkspaceReply::Diff(WorkspaceDiff {
                    root: Some(root.to_string_lossy().into_owned()),
                    worktree,
                    files,
                    old: Some(old),
                    new,
                    ..WorkspaceDiff::default()
                }))
            }
            WorkspaceAction::Files => {
                let paths = executor.glob(&root, "**/*").await?;
                let files = paths
                    .iter()
                    .filter_map(|path| {
                        path.strip_prefix(&root)
                            .ok()
                            .or_else(|| path.is_relative().then_some(path))
                    })
                    .filter(|path| {
                        !path
                            .components()
                            .any(|part| matches!(part, Component::Normal(name) if name == ".git"))
                    })
                    .filter_map(Path::to_str)
                    .take(10_000)
                    .map(str::to_owned)
                    .collect();
                Ok(WorkspaceReply::Files(files))
            }
            WorkspaceAction::Read(path) => {
                let path = root.join(relative_path(&path)?);
                let data = executor.read_file(&path).await?;
                if data.len() > FILE_LIMIT {
                    return Err(Error::InvalidService(
                        "file exceeds the workspace preview limit",
                    ));
                }
                Ok(WorkspaceReply::Bytes(data.to_vec()))
            }
            WorkspaceAction::Revert(path) => {
                let path = relative_path(&path)?
                    .to_str()
                    .ok_or(Error::InvalidWorkspace)?;
                let gate = self.turn_gate(&thread.id);
                let _guard = gate.try_lock().map_err(|_| {
                    Error::InvalidService("finish the running turn before reverting a file")
                })?;
                repo.run(&[
                    "restore",
                    "--source=HEAD",
                    "--staged",
                    "--worktree",
                    "--",
                    path,
                ])
                .await?;
                Ok(WorkspaceReply::Ack)
            }
            WorkspaceAction::Commit(message) => {
                let message = message.trim();
                if message.is_empty() {
                    return Err(Error::InvalidService("a commit message is required"));
                }
                let gate = self.turn_gate(&thread.id);
                let _guard = gate.try_lock().map_err(|_| {
                    Error::InvalidService("finish the running turn before committing")
                })?;
                repo.run(&["add", "-A", "--", "."]).await?;
                repo.run(&[
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-m",
                    message,
                ])
                .await?;
                Ok(WorkspaceReply::Ack)
            }
            WorkspaceAction::Branches => Ok(WorkspaceReply::Branches(branches(&repo).await?)),
            WorkspaceAction::SwitchBranch(branch) => {
                let gate = self.turn_gate(&thread.id);
                let _guard = gate.try_lock().map_err(|_| {
                    Error::InvalidService("finish the running turn before switching branches")
                })?;
                if !branches(&repo).await?.contains(&branch) {
                    return Err(Error::InvalidService("choose an existing local branch"));
                }
                repo.run(&["-c", "core.hooksPath=/dev/null", "switch", "--", &branch])
                    .await?;
                Ok(WorkspaceReply::Ack)
            }
        }
    }

    pub async fn stage_evidence(
        &self,
        thread: &str,
        bytes: Vec<u8>,
        media_type: String,
    ) -> Result<ViewEvidence> {
        if bytes.is_empty() || bytes.len() > ATTACHMENT_LIMIT {
            return Err(Error::InvalidService(
                "attachment must be between 1 byte and 8 MiB",
            ));
        }
        let thread = self.open_thread(thread).await?;
        let scope = thread.scope;
        let snapshot = scope.reader().snapshot().await?;
        let (blob, _pin) = BlobStore::new(scope.reader().chunks(), snapshot.crypto())
            .write(bytes.as_slice(), Durability::FullSync)
            .await?
            .into_parts();
        self.upload_attachment(&scope, blob.clone()).await?;
        Ok(ViewEvidence::Snapshot {
            blob: blob.0,
            media_type,
        })
    }

    pub async fn attach_file(
        &self,
        thread: &str,
        name: String,
        media_type: String,
        bytes: Vec<u8>,
    ) -> Result<InputContent> {
        if media_type.starts_with("text/") {
            let text = String::from_utf8(bytes).map_err(std::io::Error::other)?;
            if text.len() > FILE_LIMIT {
                return Err(Error::InvalidService("text attachment exceeds 1 MiB"));
            }
            return Ok(InputContent::text(format!("Attachment {name}\n\n{text}")));
        }
        let ViewEvidence::Snapshot { blob, media_type } =
            self.stage_evidence(thread, bytes, media_type).await?
        else {
            unreachable!("staged evidence is snapshot-backed");
        };
        let file = octoii_core::llm::FileRef {
            reference: format!("blob:{}", hex::encode(blob.encode())),
            filename: Some(name),
            media_type,
        };
        Ok(if file.media_type.starts_with("image/") {
            InputContent::InputImage {
                file,
                detail: Default::default(),
            }
        } else {
            InputContent::InputFile { file }
        })
    }

    pub async fn attachment(&self, thread: &str, data: AttachmentData) -> Result<AttachmentReply> {
        match data {
            AttachmentData::Snapshot { media_type, bytes } => Ok(AttachmentReply::Evidence(
                self.stage_evidence(thread, bytes, media_type).await?,
            )),
            AttachmentData::File {
                name,
                media_type,
                bytes,
            } => Ok(AttachmentReply::Content(
                self.attach_file(thread, name, media_type, bytes).await?,
            )),
            AttachmentData::Path(path) => {
                use tokio::io::AsyncReadExt;
                if !tokio::fs::metadata(&path).await?.is_file() {
                    return Err(Error::InvalidService(
                        "an attachment must be a regular file",
                    ));
                }
                let file = tokio::fs::File::open(&path).await?;
                let mut data = Vec::new();
                file.take(ATTACHMENT_LIMIT as u64 + 1)
                    .read_to_end(&mut data)
                    .await?;
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or(Error::InvalidService("attachment name is not UTF-8"))?;
                let media = match path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "png" => "image/png",
                    "jpg" | "jpeg" => "image/jpeg",
                    "webp" => "image/webp",
                    "gif" => "image/gif",
                    "pdf" => "application/pdf",
                    _ if str::from_utf8(&data).is_ok() => "text/plain",
                    _ => "application/octet-stream",
                };
                Ok(AttachmentReply::Content(
                    self.attach_file(thread, name.into(), media.into(), data)
                        .await?,
                ))
            }
        }
    }
}

async fn branches(repo: &Repository<'_>) -> Result<Vec<String>> {
    let output = repo
        .run(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .await?;
    Ok(output
        .lines()
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned)
        .collect())
}

impl LocalProfile {
    pub(crate) async fn thread_metadata(
        &self,
        scope: siphon_store::ScopeId,
    ) -> Result<octoii_core::schema::ThreadMeta> {
        let scope = self.scope(scope)?;
        let snapshot = scope.reader().snapshot().await?;
        let metadata = scope
            .reader()
            .get(&snapshot, META)
            .await?
            .ok_or(Error::InvalidService("thread metadata is missing"))?;
        Ok(decode(metadata.as_ref())?)
    }

    async fn workspace_baseline(&self, thread: &str) -> Result<Option<WorkspaceBaseline>> {
        self.catalog_value(baseline_key(thread)).await
    }

    pub(crate) async fn begin_workspace_baseline(
        &self,
        thread: &str,
        turn: u64,
        root: &Path,
    ) -> Result<()> {
        if !root.join(".git").exists()
            || self
                .workspace_baseline(thread)
                .await?
                .is_some_and(|record| record.turn == turn)
        {
            return Ok(());
        }
        let before = GitExtension::new(root.into())
            .snapshot_tree()
            .await
            .map_err(Error::Extension)?;
        self.set_catalog(
            baseline_key(thread),
            &WorkspaceBaseline {
                turn,
                before,
                after: None,
            },
        )
        .await
    }

    pub(crate) async fn finish_workspace_baseline(&self, thread: &str, root: &Path) -> Result<()> {
        let Some(mut record) = self
            .workspace_baseline(thread)
            .await?
            .filter(|record| record.after.is_none())
        else {
            return Ok(());
        };
        let after = GitExtension::new(root.into())
            .snapshot_tree()
            .await
            .map_err(Error::Extension)?;
        record.after = Some(after);
        self.set_catalog(baseline_key(thread), &record).await
    }
}

#[derive(Deserialize, Serialize)]
struct WorkspaceBaseline {
    turn: u64,
    before: String,
    after: Option<String>,
}

pub(crate) fn baseline_key(thread: &str) -> bytes::Bytes {
    format!("workspace_baseline/{thread}").into()
}

fn relative_path(path: &str) -> Result<&Path> {
    let path = Path::new(path);
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(name) if name != ".git"))
    {
        return Err(Error::InvalidService(
            "expected a project-relative file path",
        ));
    }
    Ok(path)
}

enum Repository<'a> {
    Local(GitExtension),
    Remote {
        executor: &'a crate::ExecutorHandle,
        root: &'a Path,
    },
}

impl Repository<'_> {
    async fn run(&self, args: &[&str]) -> Result<String> {
        match self {
            Self::Local(git) => git.command(args).await.map_err(Error::Extension),
            Self::Remote { executor, root } => remote_git(executor, root, args).await,
        }
    }

    async fn tree(&self) -> Result<Option<String>> {
        match self {
            Self::Local(git) => git
                .snapshot_tree()
                .await
                .map(Some)
                .map_err(Error::Extension),
            Self::Remote { .. } => Ok(None),
        }
    }
}

async fn workspace_diff(
    repo: &Repository<'_>,
    scope: DiffScope,
    last_turn: Option<WorkspaceBaseline>,
) -> Result<WorkspaceDiff> {
    let (old, after) = match scope {
        DiffScope::LastTurn => match last_turn {
            Some(record) => (record.before, record.after),
            None => return Ok(WorkspaceDiff::default()),
        },
        DiffScope::Uncommitted | DiffScope::Branch => {
            let Ok(head) = repo.run(&["rev-parse", "--verify", "HEAD"]).await else {
                return Ok(WorkspaceDiff::default());
            };
            let reference = if scope == DiffScope::Branch {
                repo.run(&["merge-base", "HEAD", "@{upstream}"])
                    .await
                    .map_err(|_| {
                        Error::InvalidService("this branch needs an upstream for branch comparison")
                    })?
            } else {
                head
            };
            (reference.trim().to_owned(), None)
        }
    };
    let branch = repo
        .run(&["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()
        .map(|output| output.trim().to_owned());
    let new = match after {
        Some(after) => Some(after),
        None => repo.tree().await?,
    };
    let files = diff_revisions(repo, &old, new.as_deref()).await?;
    Ok(WorkspaceDiff {
        branch,
        files,
        old: Some(old),
        new,
        ..WorkspaceDiff::default()
    })
}

async fn checked_revision(repo: &Repository<'_>, revision: &str) -> Result<String> {
    Ok(repo
        .run(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{tree}}"),
        ])
        .await?
        .trim()
        .to_owned())
}

async fn diff_revisions(
    repo: &Repository<'_>,
    old: &str,
    new: Option<&str>,
) -> Result<Vec<DiffFile>> {
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        old,
    ];
    args.extend(new);
    args.push("--");
    Ok(parse_diff(&repo.run(&args).await?))
}

pub fn parse_diff(patch: &str) -> Vec<DiffFile> {
    let mut files = Vec::<DiffFile>::new();
    let mut left = 0;
    let mut right = 0;
    let mut hunk = false;
    let mut binary_path = None;
    for line in patch.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            hunk = false;
            // Git includes the same path twice when rename detection is disabled.
            binary_path = header.strip_prefix("a/").and_then(|header| {
                header.match_indices(" b/").find_map(|(split, marker)| {
                    let left = &header[..split];
                    (left == &header[split + marker.len()..]).then_some(left)
                })
            });
            files.push(DiffFile::default());
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if !hunk
            && (line == "GIT binary patch" || line.starts_with("Binary files "))
            && let Some(path) = binary_path
        {
            file.path = path.to_owned();
            continue;
        }
        if !hunk
            && let Some(path) = line
                .strip_prefix("--- a/")
                .or_else(|| line.strip_prefix("+++ b/"))
        {
            file.path = path.trim_end_matches('\t').to_owned();
            continue;
        }
        let (old, new, kind, text) = match line.as_bytes().first().copied() {
            Some(b'@') => {
                let mut locations = line.split_ascii_whitespace().skip(1);
                let position = |location: &str| {
                    location
                        .trim_start_matches(['-', '+'])
                        .split(',')
                        .next()
                        .unwrap_or_default()
                        .parse::<u64>()
                        .unwrap_or_default()
                };
                left = locations.next().map(position).unwrap_or_default();
                right = locations.next().map(position).unwrap_or_default();
                hunk = true;
                (None, None, DiffLineKind::Header, line)
            }
            Some(b'+') if hunk => {
                file.added += 1;
                let number = right;
                right += 1;
                (None, Some(number), DiffLineKind::Added, &line[1..])
            }
            Some(b'-') if hunk => {
                file.removed += 1;
                let number = left;
                left += 1;
                (Some(number), None, DiffLineKind::Removed, &line[1..])
            }
            Some(b' ') if hunk => {
                let location = (left, right);
                left += 1;
                right += 1;
                (
                    Some(location.0),
                    Some(location.1),
                    DiffLineKind::Context,
                    &line[1..],
                )
            }
            _ => continue,
        };
        file.lines.push(DiffLine {
            old,
            new,
            kind,
            text: text.to_owned(),
        });
    }
    files.retain(|file| !file.path.is_empty());
    files
}

async fn remote_git(
    executor: &crate::ExecutorHandle,
    root: &Path,
    args: &[&str],
) -> Result<String> {
    let command = CommandSpec {
        program: "git".into(),
        args: std::iter::once("--literal-pathspecs".to_owned())
            .chain(args.iter().map(|arg| (*arg).to_owned()))
            .collect(),
        cwd: Some(root.to_owned()),
        env: [
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_PAGER".into(), "cat".into()),
            ("TERM".into(), "dumb".into()),
        ]
        .into(),
    };
    let (mut reader, mut child) = executor
        .open_pty(
            command,
            PtySize {
                rows: 24,
                cols: 200,
            },
        )
        .await?
        .into_parts();
    let output = tokio::task::spawn_blocking(move || -> Result<String> {
        let mut output = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut buffer = [0; 8192];
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() || output.len() > DIFF_LIMIT {
                child.terminate()?;
                let _ = child.wait();
                return Err(Error::InvalidService(
                    "Git command exceeded the workspace inspection budget",
                ));
            }
            let count = reader.read_timeout(&mut buffer, remaining)?;
            if count == 0 {
                break;
            }
            output.extend_from_slice(&buffer[..count]);
        }
        let status = child.wait()?;
        let output = String::from_utf8_lossy(&output).replace("\r\n", "\n");
        if status.code == Some(0) {
            Ok(output)
        } else {
            Err(Error::Extension(output.trim().to_owned()))
        }
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_changes_keep_their_unquoted_paths_without_inventing_text() {
        let files = parse_diff(concat!(
            "diff --git a/sample b/file.bin b/sample b/file.bin\n",
            "new file mode 100644\n",
            "Binary files /dev/null and b/sample b/file.bin differ\n",
        ));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "sample b/file.bin");
        assert!(files[0].lines.is_empty());
    }

    #[tokio::test]
    async fn last_turn_is_frozen_and_does_not_stage_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitExtension::new(dir.path().into());
        git.command(&["init", "-b", "main"]).await.unwrap();
        let path = dir.path().join("tracked file.txt");
        tokio::fs::write(&path, "initial\n").await.unwrap();
        git.command(&["add", "--", "tracked file.txt"])
            .await
            .unwrap();
        git.command(&[
            "-c",
            "user.name=Octoii",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "Initial",
        ])
        .await
        .unwrap();
        tokio::fs::write(&path, "before turn\n").await.unwrap();
        let before = git.snapshot_tree().await.unwrap();
        tokio::fs::write(&path, "during turn\n").await.unwrap();
        tokio::fs::write(dir.path().join("new.txt"), "new content\n")
            .await
            .unwrap();
        let after = git.snapshot_tree().await.unwrap();
        tokio::fs::write(&path, "after turn\n").await.unwrap();

        assert!(
            git.command(&["diff", "--cached", "--name-only"])
                .await
                .unwrap()
                .is_empty()
        );
        let repo = Repository::Local(git);
        let diff = workspace_diff(
            &repo,
            DiffScope::LastTurn,
            Some(WorkspaceBaseline {
                turn: 1,
                before,
                after: Some(after),
            }),
        )
        .await
        .unwrap();
        assert_eq!(diff.branch.as_deref(), Some("main"));
        assert!(
            diff.files
                .iter()
                .any(|file| file.path == "new.txt" && file.added == 1)
        );
        let file = diff
            .files
            .iter()
            .find(|file| file.path == "tracked file.txt")
            .unwrap();
        assert_eq!((file.added, file.removed), (1, 1));
        assert_eq!(
            file.lines
                .iter()
                .find(|line| line.kind == DiffLineKind::Removed)
                .unwrap()
                .text,
            "before turn"
        );
        assert_eq!(
            file.lines
                .iter()
                .find(|line| line.kind == DiffLineKind::Added)
                .unwrap()
                .text,
            "during turn"
        );
    }
}
