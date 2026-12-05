use octoii_core::extension::{
    Context, ContextContributor, Extension, ExtensionRegistrar, LocalFuture, Section,
};
use octoii_sandbox::{Executor, SandboxError};
use std::rc::Rc;

use crate::workspace::ConfinedWorkspace;

const MAX_INSTRUCTION_BYTES: usize = 128 * 1024;

pub(crate) struct BaseExtension<E>(pub(crate) Rc<ConfinedWorkspace<E>>);

impl<E: Executor + 'static> Extension for BaseExtension<E> {
    fn name(&self) -> &str {
        "base"
    }
    fn title(&self) -> &str {
        "Environment"
    }
    fn description(&self) -> &str {
        "Environment and workspace instructions"
    }
    fn build(self: Box<Self>, registrar: &mut ExtensionRegistrar<'_>) -> Result<(), String> {
        registrar.context_contributor(Rc::new(*self));
        Ok(())
    }
}
impl<E: Executor> ContextContributor for BaseExtension<E> {
    fn contribute<'a>(&'a self, context: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>> {
        Box::pin(async move {
            let mut sections = vec![Section {
                order: 0,
                name: "environment".into(),
                text: format!(
                    "Runtime OS: {}\nThread: {}\nWorkspace: {}",
                    std::env::consts::OS,
                    context.thread_id,
                    self.0
                        .root
                        .as_deref()
                        .map_or_else(|| "none".into(), |p| p.display().to_string())
                ),
            }];
            if let Some(root) = &self.0.root {
                match self.0.executor.read_file(&root.join("AGENTS.md")).await {
                    Ok(bytes) => {
                        if bytes.len() > MAX_INSTRUCTION_BYTES {
                            return Err("workspace instructions exceed 128 KiB".into());
                        }
                        sections.push(Section {
                            order: 10,
                            name: "workspace_instructions".into(),
                            text: String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())?,
                        });
                    }
                    Err(SandboxError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
            Ok(sections)
        })
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use octoii_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};

    #[tokio::test]
    async fn instructions_follow_the_bound_directory_capability() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("project");
        std::fs::create_dir(&root).unwrap();
        let executor = LocalExecutor::new(
            PathPolicy::new([root.clone()]).unwrap(),
            PlatformSandbox::None,
        );
        let extension = BaseExtension(Rc::new(ConfinedWorkspace {
            executor,
            root: Some(root.clone()),
        }));
        let context = Context {
            thread_id: "fixture",
            workspace: Some(&root),
        };
        assert_eq!(extension.contribute(&context).await.unwrap().len(), 1);
        std::fs::write(root.join("AGENTS.md"), "owning checkout").unwrap();
        std::fs::rename(&root, base.join("bound")).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("AGENTS.md"), "other checkout").unwrap();
        assert_eq!(
            extension.contribute(&context).await.unwrap()[1].text,
            "owning checkout"
        );
    }
}
