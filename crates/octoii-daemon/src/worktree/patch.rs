use std::{collections::BTreeSet, fs::File};

use bytes::Bytes;
use octoii_protocol::syscall::WorktreeDiff;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

const MAX_PATCH: usize = 512 * 1024;
const MAX_FILES: usize = 256;

#[derive(Serialize, Deserialize)]
pub(crate) struct RemoteWorktree {
    pub(crate) base: String,
    patch: String,
}

impl RemoteWorktree {
    pub(crate) async fn capture(
        source: &WorkspaceRegistration,
        reference: Option<&str>,
        sync_dirty: bool,
    ) -> io::Result<Bytes> {
        verify_source(source).await?;
        let reference = reference.unwrap_or("HEAD");
        if !valid_ref(reference) {
            return Err(invalid("invalid Worktree base ref"));
        }
        let base = git_text(
            &source.root,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        )
        .await?;
        if !commit_id(&base) {
            return Err(invalid("Git did not resolve the Worktree base commit"));
        }
        let patch = if sync_dirty {
            if git_text(&source.root, &["rev-parse", "--verify", "HEAD"]).await? != base {
                return Err(invalid(
                    "dirty synchronization requires a base equal to the origin HEAD",
                ));
            }
            read_patch(&source.root, &base).await?
        } else {
            String::new()
        };
        postcard::to_stdvec(&Self { base, patch })
            .map(Bytes::from)
            .map_err(io::Error::other)
    }

    pub(crate) fn decode(wire: &[u8]) -> io::Result<Self> {
        let (snapshot, trailing): (Self, _) =
            postcard::take_from_bytes(wire).map_err(io::Error::other)?;
        if !trailing.is_empty() || !commit_id(&snapshot.base) {
            return Err(invalid("invalid remote Worktree snapshot"));
        }
        check_text(&snapshot.patch)?;
        Ok(snapshot)
    }
}

impl Worktrees {
    pub(crate) async fn prepare_remote(
        &mut self,
        instance: ProcInstance,
        workspace: &WorkspaceRegistration,
        snapshot: &RemoteWorktree,
        effect_id: [u8; 16],
        action_digest: [u8; 32],
    ) -> io::Result<(PathBuf, File)> {
        let path = self.directory.join(key(instance));
        if !self.entries.contains_key(&instance) {
            // Inspect the paths that Git will apply before creating the linked checkout.
            verify_source(workspace).await?;
            check_patch(&workspace.root, &snapshot.patch).await?;
            let checkout = self
                .create_checkout(
                    instance,
                    workspace,
                    Some(&snapshot.base),
                    Some(RemoteCheckout {
                        effect_id,
                        action_digest,
                        ready: false,
                    }),
                )
                .await?;
            if self.entries[&instance].base != snapshot.base {
                return Err(invalid("receiver checkout does not match the signed base"));
            }
            if !snapshot.patch.is_empty() {
                let args = ["apply", "--index", "--whitespace=nowarn", "-"];
                run_bounded(
                    &mut git(
                        &checkout.root,
                        &["apply", "--check", "--index", "--whitespace=nowarn", "-"],
                    ),
                    Some(snapshot.patch.as_bytes()),
                )
                .await?;
                run_bounded(
                    &mut git(&checkout.root, &args),
                    Some(snapshot.patch.as_bytes()),
                )
                .await?;
            }
            let mut entry = self.entries[&instance].clone();
            entry.remote.as_mut().expect("remote checkout record").ready = true;
            save(&path.with_extension("json"), &entry)?;
            self.entries.insert(instance, entry);
        }
        let entry = self
            .entries
            .get(&instance)
            .ok_or_else(|| invalid("remote Worktree is missing"))?;
        if &entry.source != workspace || entry.base != snapshot.base {
            return Err(invalid(
                "remote Worktree preparation does not match this launch",
            ));
        }
        self.open_remote(instance, effect_id, action_digest)
            .await
            .map(|(directory, _)| (path, directory))
    }

    pub(crate) async fn remote_diff(
        &self,
        instance: ProcInstance,
        effect_id: [u8; 16],
        action_digest: [u8; 32],
    ) -> io::Result<WorktreeDiff> {
        let (_directory, entry) = self.open_remote(instance, effect_id, action_digest).await?;
        let root = self.directory.join(key(instance));
        let patch = read_patch(&root, &entry.base).await?;
        Ok(WorktreeDiff {
            base: entry.base.clone(),
            patch,
        })
    }

    async fn open_remote(
        &self,
        instance: ProcInstance,
        effect_id: [u8; 16],
        action_digest: [u8; 32],
    ) -> io::Result<(File, &Checkout)> {
        let entry = self
            .entries
            .get(&instance)
            .filter(|entry| {
                entry.remote.is_some_and(|remote| {
                    remote.ready
                        && remote.effect_id == effect_id
                        && remote.action_digest == action_digest
                })
            })
            .ok_or_else(|| invalid("remote Worktree is unavailable"))?;
        let root = self.directory.join(key(instance));
        entry.verify(&root).await?;
        let directory = crate::platform::workspace::open_workspace(&root)?;
        if Some(crate::platform::workspace::identity(&directory)?) != entry.identity {
            return Err(invalid("remote Worktree identity changed"));
        }
        Ok((directory, entry))
    }
}

async fn read_patch(root: &Path, base: &str) -> io::Result<String> {
    let args = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        "--ignore-submodules=none",
    ];
    let untracked = run_bounded(
        &mut git(root, &["ls-files", "--others", "--exclude-standard", "-z"]),
        None,
    )
    .await?;
    if !untracked.is_empty() {
        return Err(invalid(
            "stage reviewed new files before exporting a Worktree patch",
        ));
    }
    let paths = run_bounded(
        git(root, &args).args(["--name-only", "-z", base, "--"]),
        None,
    )
    .await?;
    let mut changes = BTreeSet::new();
    for path in paths
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
    {
        changes.insert(check_path(path)?);
    }
    if changes.len() > MAX_FILES {
        return Err(invalid("remote Worktree patch contains too many paths"));
    }
    let patch = run_bounded(
        git(root, &args).args([
            "--full-index",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            base,
            "--",
        ]),
        None,
    )
    .await?;
    let patch = String::from_utf8(patch).map_err(io::Error::other)?;
    if check_patch(root, &patch).await? != changes {
        return Err(invalid("Worktree paths changed while capturing the patch"));
    }
    Ok(patch)
}

pub(super) async fn read_owned_patch(root: &Path, base: &str) -> io::Result<(String, Vec<u8>)> {
    let changed = run_bounded(
        &mut git(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                base,
                "--",
            ],
        ),
        None,
    )
    .await?;
    let untracked = run_bounded(
        &mut git(root, &["ls-files", "--others", "--exclude-standard", "-z"]),
        None,
    )
    .await?;
    let paths: BTreeSet<_> = [&changed, &untracked]
        .into_iter()
        .flat_map(|list| list.split(|&byte| byte == 0))
        .filter(|path| !path.is_empty())
        .map(check_path)
        .collect::<io::Result<_>>()?;
    if paths.len() > MAX_FILES {
        return Err(invalid("Worktree output contains too many paths"));
    }
    if paths.is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let mut total = 0u64;
    for name in &paths {
        match fs::symlink_metadata(root.join(name)) {
            Ok(metadata) if metadata.is_file() && metadata.nlink() == 1 => {
                total = total.saturating_add(metadata.len());
                if total > MAX_PATCH as u64 {
                    return Err(invalid("Worktree files exceed the patch budget"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(invalid(
                    "Worktree patch requires regular, singly linked files",
                ));
            }
            Err(error) => return Err(error),
        }
    }

    // Stage only the approved paths into a private temporary index, so
    // untracked files can be exported without changing the checkout's index.
    let scratch = tempfile::tempdir_in(
        root.parent()
            .ok_or_else(|| invalid("missing Worktree owner directory"))?,
    )?;
    let index = scratch.path().join("index");
    run_bounded(
        git(root, &["read-tree", base]).env("GIT_INDEX_FILE", &index),
        None,
    )
    .await?;
    run_bounded(
        git(root, &["add", "-A", "--"])
            .args(&paths)
            .env("GIT_INDEX_FILE", &index),
        None,
    )
    .await?;
    let patch = run_bounded(
        git(
            root,
            &[
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--ignore-submodules=none",
                "--full-index",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                base,
                "--",
            ],
        )
        .env("GIT_INDEX_FILE", &index),
        None,
    )
    .await?;
    let text = std::str::from_utf8(&patch).map_err(|_| invalid("Worktree patch must be UTF-8"))?;
    if !check_patch(root, text).await?.is_subset(&paths) {
        return Err(invalid("Worktree paths changed while capturing the patch"));
    }
    let stats = run_bounded(&mut git(root, &["apply", "--stat", "-"]), Some(&patch)).await?;
    let mut stats = String::from_utf8(stats).map_err(io::Error::other)?;
    stats.truncate(stats.floor_char_boundary(octoii_core::MAX_WORKTREE_STAT_BYTES));
    Ok((stats, patch))
}

async fn check_patch(root: &Path, patch: &str) -> io::Result<BTreeSet<String>> {
    check_text(patch)?;
    if patch.is_empty() {
        return Ok(BTreeSet::new());
    }
    let stats = run_bounded(
        &mut git(root, &["apply", "--numstat", "-z", "-"]),
        Some(patch.as_bytes()),
    )
    .await?;
    let mut paths = BTreeSet::new();
    for row in stats.split(|&byte| byte == 0).filter(|row| !row.is_empty()) {
        let mut fields = row.splitn(3, |&byte| byte == b'\t');
        let mut count = || {
            fields
                .next()
                .filter(|field| !field.is_empty() && field.iter().all(u8::is_ascii_digit))
        };
        if count().is_none() || count().is_none() {
            return Err(invalid(
                "remote Worktree patch must contain regular text edits",
            ));
        }
        let path = fields
            .next()
            .ok_or_else(|| invalid("missing Worktree patch path"))?;
        if !paths.insert(check_path(path)?) || paths.len() > MAX_FILES {
            return Err(invalid(
                "remote Worktree patch contains duplicate or too many paths",
            ));
        }
    }
    if paths.is_empty() {
        return Err(invalid("remote Worktree patch has no text edits"));
    }
    Ok(paths)
}

fn check_path(path: &[u8]) -> io::Result<String> {
    let path = std::str::from_utf8(path).map_err(io::Error::other)?;
    if path.len() > 512
        || path.split('/').any(|component| {
            let lower = component.to_ascii_lowercase();
            component.is_empty()
                || matches!(component, "." | "..")
                || !component
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b" ._-".contains(&byte))
                || [".git", ".env", ".ssh", ".gnupg", ".aws", ".kube", ".config"]
                    .iter()
                    .any(|prefix| lower.starts_with(prefix))
                || ["credential", "secret", "password", "token", "private_key"]
                    .iter()
                    .any(|word| lower.contains(word))
                || [".pem", ".key", ".p12", ".pfx", ".keystore"]
                    .iter()
                    .any(|suffix| lower.ends_with(suffix))
                || matches!(
                    lower.as_str(),
                    ".netrc" | ".npmrc" | ".pypirc" | "id_rsa" | "id_ed25519"
                )
        })
    {
        return Err(invalid(
            "remote Worktree patch contains an unsafe or credential path",
        ));
    }
    Ok(path.to_owned())
}

fn check_text(patch: &str) -> io::Result<()> {
    if patch.len() > MAX_PATCH
        || patch
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Err(invalid(
            "remote Worktree patch exceeds the text or size limit",
        ));
    }
    for line in patch.lines() {
        let lower = line.to_ascii_lowercase();
        let compact: String = lower
            .chars()
            .filter(|ch| !ch.is_ascii_whitespace() && !matches!(ch, '\'' | '"'))
            .collect();
        if [
            "GIT binary patch",
            "Binary files ",
            "old mode ",
            "new mode ",
            "rename ",
            "copy ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
            || (line.starts_with("index ")
                && (line.ends_with(" 120000") || line.ends_with(" 160000")))
            || (["new file mode ", "deleted file mode "]
                .iter()
                .any(|prefix| line.starts_with(prefix))
                && !(line.ends_with(" 100644") || line.ends_with(" 100755")))
            || (lower.contains("-----begin ") && lower.contains("private key-----"))
            || [
                "authorization:",
                "bearer ",
                "password=",
                "secret=",
                "api_key=",
                "access_token=",
                "client_secret",
                "private_key",
            ]
            .iter()
            .any(|text| lower.contains(text))
            || [
                "password",
                "passwd",
                "api_key",
                "access_token",
                "auth_token",
                "client_secret",
                "database_url",
            ]
            .iter()
            .any(|key| {
                compact
                    .match_indices(key)
                    .any(|(offset, _)| compact[offset + key.len()..].starts_with(['=', ':']))
            })
        {
            return Err(invalid(
                "remote Worktree patch contains unsupported Git metadata or credential material",
            ));
        }
    }
    Ok(())
}

pub(super) async fn run_bounded(
    command: &mut Command,
    input: Option<&[u8]>,
) -> io::Result<Vec<u8>> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped Git stdout");
    let run = async {
        let write = async {
            if let (Some(mut stdin), Some(input)) = (stdin, input) {
                stdin.write_all(input).await?;
            }
            Ok(())
        };
        let read = async {
            let mut output = Vec::new();
            stdout
                .take((MAX_PATCH + 1) as u64)
                .read_to_end(&mut output)
                .await?;
            if output.len() > MAX_PATCH {
                return Err(invalid("Git Worktree output exceeds the transfer limit"));
            }
            Ok(output)
        };
        let (_, output, status) = tokio::try_join!(write, read, child.wait())?;
        if !status.success() {
            return Err(invalid("Git Worktree transfer failed"));
        }
        Ok(output)
    };
    timeout(GIT_TIMEOUT, run)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Git Worktree transfer timed out"))?
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_patch_rejects_escape_binary_metadata_and_credentials() {
        for path in [
            b"../outside".as_slice(),
            b"/outside",
            b"code/.git/config",
            b".env.local",
            b"keys/id_ed25519",
            b"x/.kube/config",
        ] {
            assert!(check_path(path).is_err(), "{path:?}");
        }
        assert_eq!(check_path(b"code/library.rs").unwrap(), "code/library.rs");
        for patch in [
            "GIT binary patch\n",
            "index 01..02 120000\n",
            "rename to elsewhere\n",
            "+password = 'abc'\n",
            "+\"access_token\": \"test\"\n",
            "+-----BEGIN PRIVATE KEY-----\n",
        ] {
            assert!(check_text(patch).is_err(), "{patch}");
        }
        assert!(check_text("-old text\n+new text\n").is_ok());
    }
}
