//! Models & Harnesses settings section.

use octara::prelude::*;
use octara_kit::text_field;
use octoii_ui_core::{App, design::inputs::FormRow};

use super::{super::registry::Setting, frameless_field};

pub(crate) fn model(b: &mut BuildCx<'_>, app: App, setting: &Setting) -> El {
    let model = b.binding(
        move |r| r.get(app.composer.model),
        move |w, model| w.set(app.composer.model, model),
    );
    FormRow::new(
        setting.name,
        frameless_field(
            text_field(model)
                .test_id("settings-model-identifier")
                .label(setting.name)
                .placeholder("provider/model")
                .text_family(FontFamilyToken::Mono)
                .build(),
        ),
    )
    .description(setting.help)
    .build()
}
