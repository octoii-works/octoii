use crate::{
    permissions::{Bounds, Effect, Grants, Mode, Verdict, weigh},
    schema::Audience,
};

/// A policy can further restrict dispatch after the kernel checks its bounds.
pub trait TurnInterceptor {
    fn before_act(&self, effect: &Effect, mode: Mode, audience: Audience) -> ActDecision;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActDecision {
    Allow,
    Ask,
    Deny,
}

pub(super) fn admission(
    effect: &Effect,
    mode: Mode,
    audience: Audience,
    grants: &Grants,
    bounds: &Bounds,
    policy: Option<&dyn TurnInterceptor>,
) -> Option<Verdict> {
    let verdict = weigh(effect, mode, audience, grants, bounds).ok()?;
    match policy.map_or(ActDecision::Allow, |policy| {
        policy.before_act(effect, mode, audience)
    }) {
        ActDecision::Allow => Some(verdict),
        ActDecision::Ask => Some(Verdict::Ask),
        ActDecision::Deny => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedDecision(ActDecision);

    impl TurnInterceptor for FixedDecision {
        fn before_act(&self, _: &Effect, _: Mode, _: Audience) -> ActDecision {
            self.0
        }
    }

    #[test]
    fn interceptor_cannot_open_an_explorer_to_mutation() {
        let bounds = Bounds::default();
        let grants = Grants::default();
        assert_eq!(
            admission(
                &Effect::External,
                Mode::FullAccess,
                Audience::Explorer,
                &grants,
                &bounds,
                Some(&FixedDecision(ActDecision::Allow)),
            ),
            None
        );
        assert_eq!(
            admission(
                &Effect::Reads,
                Mode::Default,
                Audience::Root,
                &grants,
                &bounds,
                Some(&FixedDecision(ActDecision::Ask)),
            ),
            Some(Verdict::Ask)
        );
    }
}
