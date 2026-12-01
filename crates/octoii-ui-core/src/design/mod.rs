//! Minimalist design system layer: tokens, surfaces, disclosure, code, and controls.

pub mod code;
pub mod controls;
pub mod disclosure;
pub mod navigation;
pub mod popups;
pub mod surface;
pub mod tokens;
pub mod workbench;

use octara::prelude::*;

pub fn keyed_by<K: PartialEq + 'static>(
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
