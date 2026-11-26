//! Git supplies context, diff views, and workspace preparation; never tools.git.
use octoii_core::{
    extension::{
        Context, Extension, LocalFuture, Registrar, Section, Teller, ThreadCleanup,
        WorkspacePreparer,
    },
    view::{DurableView, ViewPayload, ViewTarget},
};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
};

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
    fn worktree(&self, thread: &str) -> PathBuf {
        self.root
            .parent()
            .unwrap_or(&self.root)
            .join(".octoii-worktrees")
            .join(hex::encode(
                &blake3::hash(thread.as_bytes()).as_bytes()[..16],
            ))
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
    fn build(self: Box<Self>, registrar: &mut Registrar) -> Result<(), String> {
        let git = Rc::new(*self);
        registrar.teller(git.clone());
        registrar.workspace_preparer(git.clone());
        registrar.on_thread_deleted(git);
        Ok(())
    }
}
impl Teller for GitExtension {
    fn tell<'a>(&'a self, context: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>> {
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
            let path = self.worktree(thread);
            if path.exists() {
                let root = git(&path, &["rev-parse", "--show-toplevel"]).await?;
                if Path::new(root.trim())
                    .canonicalize()
                    .map_err(|e| e.to_string())?
                    != path.canonicalize().map_err(|e| e.to_string())?
                {
                    return Err("worktree path is occupied by another repository".into());
                }
                return Ok(path);
            }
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
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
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
        let mut registrar = Registrar::default();
        Box::new(extension.clone()).build(&mut registrar).unwrap();
        let worktree = registrar.prepare_workspace("thread", &root).await.unwrap();
        assert_ne!(worktree, root);
        assert!(worktree.join(".git").is_file());
        assert!(registrar.tools.is_empty());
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
