//! Inline line-comment staging for the Changes diff view.

use std::sync::Arc;

use octara::prelude::*;
use octara_kit::button;
use octoii_ui_core::{
    App,
    design::{inputs::FramelessInput, stream::mono_meta},
};

#[derive(Clone)]
pub(super) struct CommentContext {
    pub path: String,
    pub target: Signal<Option<(String, u64)>>,
    pub draft: Signal<String>,
}

pub(super) type CommentHandler = Arc<dyn Fn(&mut WriteCx<'_>)>;

pub(super) fn send_diff_comments(
    w: &mut WriteCx<'_>,
    app: App,
    _thread: &str,
    comments: Signal<Vec<DiffComment>>,
) {
    let entries = w.read(|r| r.get(comments));
    if entries.is_empty() {
        return;
    }
    let formatted = entries
        .into_iter()
        .map(|entry| format!("{}:{}: {}", entry.path, entry.line, entry.text))
        .collect::<Vec<_>>()
        .join("\n");
    w.update(app.composer.text, |draft| {
        if !draft.is_empty() && !draft.ends_with('\n') {
            draft.push('\n');
        }
        draft.push_str(&formatted);
    });
    w.set(comments, Vec::new());
    w.request_command_after_commit("octoii.focus");
}

pub(super) fn diff_comment_input(
    _app: App,
    comment_target: Signal<Option<(String, u64)>>,
    comment_draft: Signal<String>,
    comments: Signal<Vec<DiffComment>>,
) -> El {
    let submit = move |w: &mut WriteCx<'_>| {
        let Some((path, line)) = w.get(comment_target) else {
            return;
        };
        let body = w.get(comment_draft);
        let text = body.trim().to_owned();
        if !text.is_empty() {
            w.update(comments, |list| {
                list.push(DiffComment { path, line, text });
            });
        }
        w.set(comment_draft, String::new());
        w.set(comment_target, None);
    };
    row()
        .test_id("panel-diff-comment-box")
        .min_h(32.0)
        .w(rel(1.0))
        .px_4()
        .py_1()
        .gap(6.0)
        .align(AlignItems::Center)
        .child(
            mono_meta(bind(move |r| {
                r.with(comment_target, |target| {
                    target
                        .as_ref()
                        .map_or_else(String::new, |(path, line)| format!("{path}:{line}"))
                })
            }))
            .text_size(11.0)
            .text_color(ColorToken::TextMuted)
            .shrink(0.0),
        )
        .child(
            FramelessInput::single_line(comment_draft.into())
                .test_id("panel-diff-comment-input")
                .label("Line comment")
                .placeholder("Write a comment, Enter to stage…")
                .on_submit(submit)
                .build()
                .text_size(12.0)
                .h(24.0)
                .py_0()
                .px_2()
                .on_key(move |w, event| {
                    if event.key == Key::Escape && event.modifiers.is_empty() {
                        w.set(comment_draft, String::new());
                        w.set(comment_target, None);
                        return true;
                    }
                    false
                })
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            button("Cancel")
                .sm()
                .ghost()
                .on_press(move |w| {
                    w.set(comment_draft, String::new());
                    w.set(comment_target, None);
                })
                .build()
                .h(22.0)
                .text_size(11.0),
        )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiffComment {
    pub path: String,
    pub line: u64,
    pub text: String,
}
