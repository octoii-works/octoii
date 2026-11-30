//! Git supplies context, diff views, and workspace preparation; never tools.git.
use octoii_core::{
    extension::{
        Context, ContextContributor, Extension, ExtensionRegistrar, LocalFuture, Section,
        ThreadCleanup, WorkspacePreparer,
    },
    view::{DurableView, ViewPayload, ViewTarget},
};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use tokio::io::AsyncReadExt;

#[derive(Clone)]
pub struct GitExtension {
    root: PathBuf,
}
impl GitExtension {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    pub async fn diff_view(&self, id: String) -> Result<DurableView, String> {
        let diff = git(
            &self.root,
            &["--no-pager", "diff", "--no-ext-diff", "--no-textconv"],
        )
        .await?;
        Ok(DurableView {
            id,
            title: "Git diff".into(),
            revision: 0,
            open: true,
            content: ViewPayload::Target(ViewTarget::Diff {
                path: None,
                old: None,
                new: Some(diff),
            }),
        })
    }
    pub fn worktree(&self, thread: &str) -> PathBuf {
        self.root
            .parent()
            .unwrap_or(&self.root)
            .join(".octoii-worktrees")
            .join(hex::encode(
                &blake3::hash(thread.as_bytes()).as_bytes()[..16],
            ))
    }

    pub async fn command(&self, args: &[&str]) -> Result<String, String> {
        git(&self.root, args).await
    }

    /// An isolated index records the exact worktree, including untracked files.
    pub async fn snapshot_tree(&self) -> Result<String, String> {
        let directory = tempfile::tempdir().map_err(|e| e.to_string())?;
        let index = directory.path().join("index");
        git_with_index(&self.root, &["add", "-A", "--", "."], Some(&index)).await?;
        let tree = git_with_index(&self.root, &["write-tree"], Some(&index)).await?;
        Ok(tree.trim().into())
    }

    pub async fn existing_worktree(&self, thread: &str) -> Result<Option<PathBuf>, String> {
        let path = self.worktree(thread);
        if !path.exists() {
            return Ok(None);
        }
        let common_args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let candidate = git(&path, &common_args).await?;
        let repository = git(&self.root, &common_args).await?;
        let canonical = |value: &str| {
            Path::new(value.trim())
                .canonicalize()
                .map_err(|error| error.to_string())
        };
        if canonical(&candidate)? != canonical(&repository)?
            || path
                .symlink_metadata()
                .map_err(|error| error.to_string())?
                .is_symlink()
        {
            return Err("worktree path is occupied by another repository".into());
        }
        Ok(Some(path))
    }
}
impl Extension for GitExtension {
    fn name(&self) -> &str {
        "git"
    }
    fn title(&self) -> &str {
        "Git"
    }
    fn description(&self) -> &str {
        "Repository context, isolated workspaces and diff views"
    }
    fn build(self: Box<Self>, registrar: &mut ExtensionRegistrar<'_>) -> Result<(), String> {
        let git = Rc::new(*self);
        registrar.context_contributor(git.clone());
        registrar.workspace_preparer(git.clone());
        registrar.on_thread_deleted(git);
        Ok(())
    }
}
impl ContextContributor for GitExtension {
    fn contribute<'a>(&'a self, context: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>> {
        Box::pin(async move {
            let status = git(
                context.workspace.unwrap_or(&self.root),
                &["status", "--short", "--branch"],
            )
            .await?;
            Ok(vec![Section {
                order: 30,
                name: "repository".into(),
                text: status,
            }])
        })
    }
}
impl WorkspacePreparer for GitExtension {
    fn prepare<'a>(&'a self, thread: &'a str, _: &'a Path) -> LocalFuture<'a, PathBuf> {
        Box::pin(async move {
            if let Some(path) = self.existing_worktree(thread).await? {
                return Ok(path);
            }
            let path = self.worktree(thread);
            tokio::fs::create_dir_all(path.parent().ok_or("worktree has no parent")?)
                .await
                .map_err(|e| e.to_string())?;
            git(
                &self.root,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    path.to_str().ok_or("worktree path is not UTF-8")?,
                    "HEAD",
                ],
            )
            .await?;
            Ok(path)
        })
    }
}
impl ThreadCleanup for GitExtension {
    fn deleted<'a>(&'a self, thread: &'a str) -> LocalFuture<'a, ()> {
        Box::pin(async move {
            let path = self.worktree(thread);
            if path.exists() {
                git(
                    &self.root,
                    &[
                        "worktree",
                        "remove",
                        path.to_str().ok_or("worktree path is not UTF-8")?,
                    ],
                )
                .await?;
            }
            Ok(())
        })
    }
}
async fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    git_with_index(root, args, None).await
}

async fn git_with_index(
    root: &Path,
    args: &[&str],
    index: Option<&Path>,
) -> Result<String, String> {
    const LIMIT: u64 = 768 * 1024;
    let mut command = tokio::process::Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args([
            "--literal-pathspecs",
            "--no-pager",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().expect("piped stdout").take(LIMIT + 1);
    let mut stderr = child.stderr.take().expect("piped stderr").take(LIMIT + 1);
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::try_join!(
            stdout.read_to_end(&mut output),
            stderr.read_to_end(&mut errors)
        )?;
        drop(stdout);
        drop(stderr);
        child.wait().await
    })
    .await
    .map_err(|_| "Git command timed out".to_owned())?
    .map_err(|e| e.to_string())?;
    if output.len() > LIMIT as usize || errors.len() > LIMIT as usize {
        return Err("Git output exceeds the workspace preview limit".into());
    }
    if !result.success() {
        return Err(String::from_utf8_lossy(&errors).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn worktrees_are_prepared_contextualized_and_cleaned_without_a_model_git_tool() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        tokio::fs::create_dir(&root).await.unwrap();
        git(&root, &["init"]).await.unwrap();
        tokio::fs::write(root.join("file.txt"), "before\n")
            .await
            .unwrap();
        git(&root, &["add", "file.txt"]).await.unwrap();
        git(
            &root,
            &[
                "-c",
                "user.name=Octoii test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "initial",
            ],
        )
        .await
        .unwrap();
        let extension = GitExtension::new(root.clone());
        let mut registrar = octoii_core::extension::Registrar::default();
        registrar.extension(Box::new(extension.clone())).unwrap();
        let worktree = registrar.prepare_workspace("thread", &root).await.unwrap();
        assert_ne!(worktree, root);
        assert!(worktree.join(".git").is_file());
        assert!(registrar.tools().next().is_none());
        tokio::fs::write(worktree.join("file.txt"), "after\n")
            .await
            .unwrap();
        let context = registrar
            .context(&Context {
                thread_id: "thread",
                workspace: Some(&worktree),
            })
            .await
            .unwrap();
        assert!(context.contains("file.txt"));
        assert!(registrar.thread_deleted("thread").await.is_err());
        let view = GitExtension::new(worktree.clone())
            .diff_view("diff".into())
            .await
            .unwrap();
        assert!(
            matches!(view.content,ViewPayload::Target(ViewTarget::Diff {new:Some(patch),..}) if patch.contains("+after"))
        );
        tokio::fs::write(worktree.join("file.txt"), "before\n")
            .await
            .unwrap();
        registrar.thread_deleted("thread").await.unwrap();
        assert!(!worktree.exists());
    }
}
