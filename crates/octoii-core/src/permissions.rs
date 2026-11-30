//! Permission decisions depend on declared effects, never on model intent.

use crate::schema::Audience;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Default,
    Auto,
    FullAccess,
    Plan,
}

impl std::str::FromStr for Mode {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "default" => Ok(Self::Default),
            "auto" => Ok(Self::Auto),
            "full-access" => Ok(Self::FullAccess),
            "plan" => Ok(Self::Plan),
            _ => Err("use default, plan, auto or full-access".into()),
        }
    }
}

impl Mode {
    // The delegation ceiling ranks authority to act without the user. Auto
    // may approve reviewed effects which Default would submit to the user.
    const fn authority(self) -> u8 {
        match self {
            Self::Plan => 0,
            Self::Default => 1,
            Self::Auto => 2,
            Self::FullAccess => 3,
        }
    }

    pub fn permits_target(self, target: Self) -> bool {
        target.authority() <= self.authority()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccess {
    All,
    #[default]
    Working,
    Root,
}

impl ToolAccess {
    pub fn admits(self, audience: Audience) -> bool {
        match self {
            Self::All => true,
            Self::Working => audience != Audience::Explorer,
            Self::Root => audience == Audience::Root,
        }
    }

    pub fn permits_effect(audience: Audience, mode: Mode, effect: &Effect) -> bool {
        (audience != Audience::Explorer && mode != Mode::Plan)
            || matches!(effect, Effect::Reads | Effect::PublishesOutput)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Reads,
    PublishesOutput,
    RequestSecret,
    Browses,
    Calls,
    Delegates,
    External,
    Edits(Vec<PathBuf>),
    Runs { line: String, cwd: Option<PathBuf> },
    Acts { tool: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Writes {
    Workspace,
    Anywhere,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Go(Writes),
    Ask,
    Review,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Grants {
    pub commands: Vec<String>,
    pub paths: Vec<String>,
    pub tools: Vec<String>,
}

pub fn patterns_of(effect: &Effect) -> Grants {
    match effect {
        Effect::Edits(paths) => Grants {
            paths: paths
                .iter()
                .map(|p| globset::escape(&p.to_string_lossy()))
                .collect(),
            ..Default::default()
        },
        Effect::Runs { line, .. } => Grants {
            commands: octoii_shell::Line::read(line).map_or_else(|_| vec![], |line| line.patterns),
            ..Default::default()
        },
        Effect::Acts { tool } => Grants {
            tools: vec![tool.clone()],
            ..Default::default()
        },
        _ => Grants::default(),
    }
}

impl Grants {
    pub fn cover(&self, effect: &Effect) -> bool {
        match effect {
            Effect::Edits(paths) => {
                !paths.is_empty()
                    && paths.iter().all(|path| {
                        self.paths.iter().any(|pattern| {
                            globset::Glob::new(pattern)
                                .is_ok_and(|glob| glob.compile_matcher().is_match(path))
                        })
                    })
            }
            Effect::Runs { line, .. } => octoii_shell::Line::read(line).is_ok_and(|parsed| {
                !parsed.commands.is_empty()
                    && parsed.ast.iter().all(|command| {
                        command.redirects.is_empty() && command.has_safe_environment()
                    })
                    && parsed.commands.iter().all(|command| {
                        self.commands.iter().any(|pattern| {
                            let prefix = pattern.strip_suffix(" *").unwrap_or(pattern);
                            command == prefix
                                || pattern.ends_with(" *")
                                    && command.starts_with(&format!("{prefix} "))
                        })
                    })
            }),
            Effect::Acts { tool } => self.tools.contains(tool),
            _ => false,
        }
    }

    pub fn add(&mut self, more: Self) {
        for (kept, added) in [
            (&mut self.commands, more.commands),
            (&mut self.paths, more.paths),
            (&mut self.tools, more.tools),
        ] {
            for value in added {
                if !kept.contains(&value) {
                    kept.push(value);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Sandbox {
    Confined,
    #[default]
    Unconfined,
}

#[derive(Clone, Debug, Default)]
pub struct Bounds {
    pub workspace: Option<PathBuf>,
    pub places: Vec<PathBuf>,
    pub sandbox: Sandbox,
}

impl Bounds {
    pub fn contains(&self, path: &Path) -> bool {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(root) = &self.workspace {
            root.join(path)
        } else {
            return false;
        };
        let Some(path) = normalize(&path) else {
            return false;
        };
        self.workspace
            .iter()
            .chain(&self.places)
            .any(|root| normalize(root).is_some_and(|root| path.starts_with(root)))
    }
}

/// Permission classification is pure. The executor's FD-bound PathPolicy
/// resolves actual filesystem objects and rejects symlink escapes at execution.
fn normalize(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            _ => normalized.push(part),
        }
    }
    Some(normalized)
}

#[derive(Debug, thiserror::Error)]
#[error("this thread cannot perform a mutating effect")]
pub struct ExplorerDenied;

pub fn weigh(
    effect: &Effect,
    mode: Mode,
    audience: Audience,
    grants: &Grants,
    bounds: &Bounds,
) -> Result<Verdict, ExplorerDenied> {
    if audience == Audience::Explorer || mode == Mode::Plan {
        return if ToolAccess::permits_effect(audience, mode, effect) {
            Ok(Verdict::Go(Writes::Workspace))
        } else {
            Err(ExplorerDenied)
        };
    }
    if *effect == Effect::RequestSecret {
        return Ok(Verdict::Ask);
    }
    if mode == Mode::FullAccess || grants.cover(effect) {
        return Ok(Verdict::Go(Writes::Anywhere));
    }
    let automatic = match effect {
        Effect::Reads
        | Effect::PublishesOutput
        | Effect::Browses
        | Effect::Calls
        | Effect::Delegates => true,
        Effect::Edits(paths) => !paths.is_empty() && paths.iter().all(|p| bounds.contains(p)),
        Effect::Runs { line, cwd } => {
            let cwd_valid = cwd.as_ref().is_none_or(|path| bounds.contains(path));
            cwd_valid
                && match mode {
                    Mode::Default => {
                        bounds.sandbox == Sandbox::Confined
                            && octoii_shell::Line::read(line).is_ok()
                    }
                    Mode::Auto => {
                        octoii_shell::Line::read(line).is_ok_and(|line| line.is_read_only)
                    }
                    Mode::FullAccess | Mode::Plan => unreachable!(),
                }
        }
        _ => false,
    };
    Ok(if automatic {
        Verdict::Go(Writes::Workspace)
    } else if mode == Mode::Auto {
        Verdict::Review
    } else {
        Verdict::Ask
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_mode_cannot_exceed_the_callers_authority() {
        let modes = [Mode::Plan, Mode::Default, Mode::Auto, Mode::FullAccess];
        for (caller, caller_mode) in modes.into_iter().enumerate() {
            for (target, target_mode) in modes.into_iter().enumerate() {
                assert_eq!(caller_mode.permits_target(target_mode), target <= caller);
            }
        }
    }

    #[test]
    fn plan_mode_stays_read_only_even_with_existing_grants() {
        let edits = Effect::Edits(vec![PathBuf::from("/workspace/src.rs")]);
        let grants = patterns_of(&edits);
        assert!(grants.cover(&edits));
        assert!(
            weigh(
                &edits,
                Mode::Plan,
                Audience::Root,
                &grants,
                &Bounds::default()
            )
            .is_err()
        );
        assert_eq!(
            weigh(
                &Effect::Reads,
                Mode::Plan,
                Audience::Root,
                &grants,
                &Bounds::default()
            )
            .unwrap(),
            Verdict::Go(Writes::Workspace)
        );
    }
    #[test]
    fn modes_grants_and_explorer_are_effect_based() {
        let bounds = Bounds {
            workspace: Some(std::env::temp_dir()),
            sandbox: Sandbox::Confined,
            ..Default::default()
        };
        let runs = Effect::Runs {
            line: "cargo test".into(),
            cwd: None,
        };
        assert_eq!(
            weigh(
                &runs,
                Mode::Default,
                Audience::Root,
                &Grants::default(),
                &bounds
            )
            .unwrap(),
            Verdict::Go(Writes::Workspace)
        );
        assert_eq!(
            weigh(
                &runs,
                Mode::Auto,
                Audience::Root,
                &Grants::default(),
                &bounds
            )
            .unwrap(),
            Verdict::Review
        );
        let grants = patterns_of(&Effect::Runs {
            line: "git push origin main && cargo test".into(),
            cwd: None,
        });
        assert!(grants.cover(&runs));
        assert!(!grants.cover(&Effect::Runs {
            line: "git push origin main; rm file".into(),
            cwd: None
        }));
        assert!(!grants.cover(&Effect::Runs {
            line: "git push > /etc/x".into(),
            cwd: None
        }));
        assert!(
            weigh(
                &runs,
                Mode::FullAccess,
                Audience::Explorer,
                &grants,
                &bounds
            )
            .is_err()
        );
        assert_eq!(
            weigh(
                &Effect::External,
                Mode::Default,
                Audience::Root,
                &grants,
                &bounds
            )
            .unwrap(),
            Verdict::Ask
        );
        assert_eq!(
            weigh(
                &Effect::External,
                Mode::FullAccess,
                Audience::Root,
                &grants,
                &bounds
            )
            .unwrap(),
            Verdict::Go(Writes::Anywhere)
        );
    }

    #[test]
    fn command_grants_cannot_hide_program_replacement_or_extra_effects() {
        let grants = Grants {
            commands: vec!["git status *".into()],
            ..Default::default()
        };
        for line in [
            "PATH=/tmp git status",
            "BASH_ENV=evil git status",
            "git status > outside",
            "git status; rm file",
            "git status &&",
            "git status $(touch x)",
        ] {
            assert!(
                !grants.cover(&Effect::Runs {
                    line: line.into(),
                    cwd: None
                }),
                "{line}"
            );
        }
        assert!(grants.cover(&Effect::Runs {
            line: "LANG=C git status --short".into(),
            cwd: None
        }));
    }
}
