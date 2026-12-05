use octoii_core::{
    proc_kernel::{
        AccessMode, AgentProfile, DriverKind, GateError, ProcKind, PtySnapshot, SkillPrompt,
        SpawnRequest, WorkMode,
    },
    secrets::Redacted,
};
use octoii_term::{ScreenBoundary, TermSpawnSpec, vt::ProgramState};

pub(super) use octoii_core::proc_kernel::PtySnapshotTrigger as Trigger;

const MASK: &str = "[redacted]";

pub(super) fn authorize(
    request: &SpawnRequest,
    profile: Option<&AgentProfile>,
    launch: &TermSpawnSpec,
) -> Result<(), GateError> {
    if request.kind != ProcKind::Agent
        || !matches!(request.driver, DriverKind::Pty { .. })
        || request.access_mode == AccessMode::ReadOnly
        || request.work_mode == WorkMode::Plan
        || !request.granted_caps.is_empty()
        || profile.is_some_and(|profile| !profile.allows_snapshot_sync(true))
    {
        return Err(GateError::Unauthorized);
    }
    if launch.interactive_shell
        || request.initial_input.is_some()
        || !request.env_overrides.is_empty()
        || matches!(request.skill_prompt, SkillPrompt::Custom(_))
    {
        return Err(GateError::InvalidRequest(
            "PTY snapshot sync requires a fresh, non-interactive launch without initial input, environment overrides, or a custom skill prompt".into(),
        ));
    }
    Ok(())
}

pub(super) fn trigger(boundary: ScreenBoundary) -> Option<Trigger> {
    match boundary {
        ScreenBoundary::Status(ProgramState::Blocked) => Some(Trigger::Blocked),
        ScreenBoundary::Status(ProgramState::Done) => Some(Trigger::Done),
        ScreenBoundary::Status(ProgramState::Error) => Some(Trigger::Error),
        ScreenBoundary::Exit => Some(Trigger::Exit),
        ScreenBoundary::Status(_) => None,
    }
}

pub(super) fn filter(
    sentinel: Option<Redacted<String>>,
) -> impl Fn(String) -> Option<String> + Send + Sync {
    move |mut text| {
        if let Some(sentinel) = &sentinel {
            sentinel.with(|value| {
                if !value.is_empty() && text.contains(value) {
                    text = text.replace(value, MASK);
                }
            });
        }
        PtySnapshot::valid_text(&text).then_some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_known_sentinels_and_rejects_oversize_screens() {
        let redact = filter(Some("test-credential".into()));
        assert_eq!(redact("test-credential".into()).unwrap(), MASK);
        let input = format!(
            "{}test-credential界",
            "x".repeat(PtySnapshot::MAX_VISIBLE_BYTES - MASK.len() - 1)
        );
        assert_eq!(redact(input), None);
        assert_eq!(redact("unsafe\x1b".into()), None);
    }
}
