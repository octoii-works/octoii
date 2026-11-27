//! Minimalist design system layer: tokens, surfaces, disclosure, code, and controls.

pub(crate) mod code;
pub(crate) mod controls;
pub(crate) mod disclosure;
pub(crate) mod modal;
pub(crate) mod popups;
pub(crate) mod surface;
pub(crate) mod tokens;

use octara::prelude::*;

/// Detached portals have a separate physical parent in Octara 0.0.5.
pub(crate) fn theme_portal<C>(b: &mut BuildCx<'_>, portal: El<C>) -> El<C> {
    let patch = b
        .context::<Memo<ThemePatch>>()
        .expect("application theme scope");
    portal.theme_patch(patch)
}

pub(crate) fn keyed_by<K: PartialEq + 'static>(
    name: &'static str,
    mut key: impl FnMut(&mut ReadCx<'_>) -> K + 'static,
    mut build: impl FnMut(&mut BuildCx<'_>, &K) -> El + 'static,
) -> View {
    #[derive(PartialEq)]
    struct Branch<K>(&'static str, K);

    impl<K> std::fmt::Display for Branch<K> {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.0)
        }
    }

    keyed(
        move |r| Branch(name, key(r)),
        move |b, branch| build(b, &branch.1),
    )
}
