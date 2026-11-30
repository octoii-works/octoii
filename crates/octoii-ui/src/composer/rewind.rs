use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{icon_button, popover};
use octoii_core::agent::AgentPhase;

use crate::{
    App,
    design::{
        popups::{picker_option, picker_popup},
        tokens::SPACE_2,
    },
};

pub(crate) fn rewind_menu(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    turn_id: u64,
    prompt: String,
) -> El {
    let open = b.signal(false);
    let thread = thread.to_owned();
    let selected = thread.clone();
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id(format!("rewind-turn-{turn_id}"))
        .popup(picker_popup().placement(Placement::BELOW.align(Align::Start).fit(true)))
        .trigger(
            icon_button(icons::UNDO_2)
                .label("Rewind")
                .build()
                .size(24.0)
                .disabled(move |r: &mut ReadCx<'_>| {
                    app.data.thread(r, &selected).is_none_or(|state| {
                        !matches!(state.phase, AgentPhase::Idle | AgentPhase::Dormant)
                            || state.pending_approval.is_some()
                    })
                }),
        )
        .content(move |_| {
            let thread = thread.clone();
            let prompt = prompt.clone();
            col()
                .child(
                    picker_option("Conversation")
                        .test_id("rewind-conversation")
                        .on_press(move |w| {
                            if w.get(open) {
                                w.set(open, false);
                                app.rewind_conversation(w, &thread, turn_id, prompt.clone());
                            }
                        }),
                )
                .child(
                    picker_option("Files")
                        .test_id("rewind-files")
                        .disabled(true),
                )
                .child(
                    picker_option("Conversation and files")
                        .test_id("rewind-conversation-and-files")
                        .disabled(true),
                )
                .child(
                    text("File checkpoints unavailable")
                        .px(SPACE_2)
                        .text_size(FontSizeToken::Xs)
                        .text_color(ColorToken::TextMuted),
                )
        })
        .build(b)
}
