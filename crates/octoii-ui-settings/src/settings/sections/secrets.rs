//! Secrets settings section.

use octara::prelude::*;
use octoii_ui_core::{App, security::SecurityRequest};

use super::{secondary_action, section_title};

pub(crate) fn credentials(b: &mut BuildCx<'_>, app: App) -> El {
    let names = b.derive_list(move |r| {
        r.with(app.data.catalog, |catalog| {
            catalog
                .secret_names
                .iter()
                .map(|name| (name.clone(), name.clone()))
                .collect()
        })
    });
    col()
        .gap_2()
        .py_2()
        .child(section_title("Credentials"))
        .child(each(names, move |_, _, row| {
            text(bind(move |r| r.try_get(row).unwrap_or_default()))
                .text_sm()
                .text_color(ColorToken::TextMuted)
        }))
        .child(
            secondary_action("Add credential…", move |w| {
                if w.with(app.security, Option::is_none) {
                    w.set(app.security, Some(SecurityRequest::SaveCredential));
                }
            })
            .test_id("credential-open-security")
            .align_self(AlignItems::Start),
        )
}
