use octoii_core::extension::{Context, Extension, LocalFuture, Registrar, Section, Teller};
use std::rc::Rc;
#[derive(Default)]
pub struct BaseExtension;
impl Extension for BaseExtension {
    fn name(&self) -> &str {
        "base"
    }
    fn title(&self) -> &str {
        "Environment"
    }
    fn description(&self) -> &str {
        "Environment and workspace instructions"
    }
    fn build(self: Box<Self>, registrar: &mut Registrar) -> Result<(), String> {
        registrar.teller(Rc::new(*self));
        Ok(())
    }
}
impl Teller for BaseExtension {
    fn tell<'a>(&'a self, context: &'a Context<'a>) -> LocalFuture<'a, Vec<Section>> {
        Box::pin(async move {
            let mut sections = vec![Section {
                order: 0,
                name: "environment".into(),
                text: format!(
                    "OS: {}\nThread: {}\nWorkspace: {}",
                    std::env::consts::OS,
                    context.thread_id,
                    context
                        .workspace
                        .map_or_else(|| "none".into(), |p| p.display().to_string())
                ),
            }];
            if let Some(root) = context.workspace {
                match tokio::fs::read_to_string(root.join("AGENTS.md")).await {
                    Ok(text) => sections.push(Section {
                        order: 10,
                        name: "workspace_instructions".into(),
                        text,
                    }),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
            Ok(sections)
        })
    }
}
