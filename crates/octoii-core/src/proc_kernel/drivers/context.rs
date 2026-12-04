use std::{collections::BTreeSet, path::Path};

use super::super::ProcKind;

/// Host-authorized context. Paths identify files already read by the native driver.
pub struct ProjectContext<'a> {
    pub path: Option<&'a Path>,
    pub text: &'a str,
}

/// Assemble the four host context layers as a prelude to task input.
pub struct ContextBuilder<'a> {
    pub os_prompt: Option<&'a str>,
    pub project: &'a [ProjectContext<'a>],
    pub native_context_files: &'a [&'a Path],
    pub role: Option<&'a str>,
    pub handoff: Option<&'a str>,
}

impl ContextBuilder<'_> {
    pub fn task_input(&self, kind: ProcKind, input: &str) -> String {
        if kind != ProcKind::Agent {
            return input.into();
        }

        let mut native_files: BTreeSet<_> = self.native_context_files.iter().copied().collect();
        let mut layers = Vec::new();
        layers.extend(self.os_prompt);
        for context in self.project {
            if context.path.is_none_or(|path| native_files.insert(path)) {
                layers.push(context.text);
            }
        }
        layers.extend(self.role);
        layers.extend(self.handoff);
        layers.push(input);
        layers.retain(|text| !text.trim().is_empty());
        layers.join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_input_preserves_layer_order_and_excludes_native_context_files() {
        let native = Path::new("/workspace/AGENTS.md");
        let context = ContextBuilder {
            os_prompt: Some("OS rules"),
            project: &[
                ProjectContext {
                    path: Some(native),
                    text: "already loaded",
                },
                ProjectContext {
                    path: Some(Path::new("/workspace/sub/AGENTS.md")),
                    text: "subproject rules",
                },
                ProjectContext {
                    path: None,
                    text: "memory",
                },
            ],
            native_context_files: &[native],
            role: Some("role"),
            handoff: Some("handoff"),
        };
        assert_eq!(
            context.task_input(ProcKind::Agent, "task"),
            "OS rules\n\nsubproject rules\n\nmemory\n\nrole\n\nhandoff\n\ntask"
        );
        assert_eq!(context.task_input(ProcKind::Command, "task"), "task");
    }
}
