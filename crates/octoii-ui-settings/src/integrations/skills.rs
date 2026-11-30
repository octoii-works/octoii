use octara::prelude::*;
use octara_kit::{text_area, text_field};
use octoii_core::memory::MemoryEntry;
use octoii_ui_core::{
    App,
    design::{
        controls::surface_control,
        disclosure::disclosure_row,
        surface::{hairline_divider, section_heading},
        tokens::{SPACE_2, SPACE_3},
    },
};

use crate::{
    action_button,
    settings::{Draft, LeaveGuard},
};

#[derive(Clone, Eq, PartialEq)]
enum Target {
    New,
    Existing(String),
}

#[derive(Clone, Copy)]
struct Editor {
    target: Signal<Option<Target>>,
    title: Signal<String>,
    instructions: Signal<String>,
    saving: Signal<bool>,
    original: Signal<(String, String)>,
}

impl Editor {
    fn open(self, w: &mut WriteCx<'_>, target: Target, title: String, instructions: String) {
        if w.get(self.saving) {
            return;
        }
        w.set(self.target, Some(target));
        w.set(self.original, (title.clone(), instructions.clone()));
        w.set(self.title, title);
        w.set(self.instructions, instructions);
    }
}

pub(crate) fn skills(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
    let entries = b.signal(None::<Vec<MemoryEntry>>);
    let error = b.signal(None::<String>);
    let editor = Editor {
        target: b.signal(None),
        title: b.signal(String::new()),
        instructions: b.signal(String::new()),
        saving: b.signal(false),
        original: b.signal((String::new(), String::new())),
    };
    guard.track(b, Draft::Skill, move |r| {
        r.get(editor.target).is_some()
            && r.get(editor.original) != (r.get(editor.title), r.get(editor.instructions))
    });
    b.spawn("Load skills", move |task| async move {
        let Some(runtime) = task.write(|w| app.runtime(w)) else {
            return;
        };
        let result = runtime.skills().await;
        task.write(|w| match result {
            Ok(skills) => w.set(entries, Some(skills)),
            Err(err) => w.set(error, Some(err.to_string())),
        });
    });
    let list = b.derive_list(move |r| {
        r.with(entries, |entries| {
            entries
                .iter()
                .flatten()
                .map(|entry| (entry.id.clone(), entry.clone()))
                .collect()
        })
    });

    col()
        .min_w(0.0)
        .gap(SPACE_3)
        .child(
            row()
                .align(AlignItems::Center)
                .gap(SPACE_2)
                .child(section_heading("Skills").grow(1.0))
                .child(
                    action_button("New skill", move |w| {
                        editor.open(w, Target::New, String::new(), String::new());
                    })
                    .test_id("new-skill")
                    .disabled(move |r: &mut ReadCx<'_>| r.get(editor.target).is_some()),
                ),
        )
        .child(show(
            move |r| r.with(entries, |entries| entries.is_none()) && r.get(error).is_none(),
            move |_| muted("Loading skills…"),
        ))
        .child(show(
            move |r| {
                r.with(entries, |entries| {
                    entries.as_ref().is_some_and(Vec::is_empty)
                })
            },
            move |_| muted("No saved skills"),
        ))
        .child(show(
            move |r| r.get(error).is_some(),
            move |_| muted(bind(move |r| r.get(error).unwrap_or_default())),
        ))
        .child(each(list, move |b, id, entry| {
            let open = b.signal(false);
            let confirm_delete = b.signal(false);
            let edit_id = id.clone();
            let delete_id = id.clone();
            let edit_action = format!("skill-{id}-edit");
            let delete_action = format!("skill-{id}-delete");
            let confirm_action = format!("skill-{id}-confirm-delete");
            col()
                .min_w(0.0)
                .gap(SPACE_2)
                .child(hairline_divider())
                .child(disclosure_row(
                    b,
                    &format!("skill-{id}"),
                    open.into(),
                    text(bind(move |r| {
                        r.try_with(entry, |entry| entry.title.clone())
                            .unwrap_or_default()
                    }))
                    .text_weight(550),
                    move |_| {
                        col()
                            .gap(SPACE_2)
                            .child(muted(bind(move |r| {
                                r.try_with(entry, |entry| entry.body.clone())
                                    .unwrap_or_default()
                            })))
                            .child(
                                row()
                                    .gap(SPACE_2)
                                    .child(
                                        action_button("Edit", {
                                            let id = edit_id.clone();
                                            move |w| {
                                                if let Some(skill) = w.try_get(entry) {
                                                    editor.open(
                                                        w,
                                                        Target::Existing(id.clone()),
                                                        skill.title,
                                                        skill.body,
                                                    );
                                                }
                                            }
                                        })
                                        .test_id(edit_action.clone())
                                        .disabled(
                                            move |r: &mut ReadCx<'_>| {
                                                r.get(editor.target).is_some()
                                            },
                                        ),
                                    )
                                    .child(
                                        action_button("Delete", move |w| {
                                            w.set(confirm_delete, true)
                                        })
                                        .test_id(delete_action.clone()),
                                    ),
                            )
                            .child(show(move |r| r.get(confirm_delete), {
                                let id = delete_id.clone();
                                let confirm_action = confirm_action.clone();
                                move |_| {
                                    let id = id.clone();
                                    row()
                                        .align(AlignItems::Center)
                                        .wrap(FlexWrap::Wrap)
                                        .gap(SPACE_2)
                                        .child(muted("Delete this skill?"))
                                        .child(
                                            action_button("Delete skill", move |w| {
                                                let runtime = app.runtime(w);
                                                let id = id.clone();
                                                let edited_id = id.clone();
                                                app.run(
                                                    w,
                                                    "Delete skill",
                                                    async move {
                                                        runtime.delete_skill(id).await?;
                                                        runtime.skills().await
                                                    },
                                                    move |w, skills| {
                                                        if w.try_get(entries).is_none() {
                                                            return;
                                                        }
                                                        w.set(entries, Some(skills));
                                                        if w.get(editor.target)
                                                            == Some(Target::Existing(edited_id))
                                                        {
                                                            w.set(editor.target, None);
                                                        }
                                                    },
                                                );
                                            })
                                            .test_id(confirm_action.clone()),
                                        )
                                        .child(action_button("Cancel", move |w| {
                                            w.set(confirm_delete, false)
                                        }))
                                }
                            }))
                    },
                ))
        }))
        .child(show(
            move |r| r.get(editor.target).is_some(),
            move |_| editor_form(app, editor, entries),
        ))
}

fn editor_form(app: App, editor: Editor, entries: Signal<Option<Vec<MemoryEntry>>>) -> El {
    col()
        .gap(SPACE_2)
        .child(hairline_divider())
        .child(
            surface_control(text_field(editor.title.into()).build())
                .disabled_when(editor.saving)
                .label("Skill name")
                .placeholder("Skill name")
                .test_id("skill-name"),
        )
        .child(
            surface_control(text_area(editor.instructions.into()).build())
                .disabled_when(editor.saving)
                .rows(3, 7)
                .label("Skill instructions")
                .placeholder("Reusable instructions")
                .test_id("skill-instructions"),
        )
        .child(
            row()
                .gap(SPACE_2)
                .child(
                    action_button("Save skill", move |w| {
                        let Some(target) = w.get(editor.target) else {
                            return;
                        };
                        let title = w.get(editor.title);
                        let instructions = w.get(editor.instructions);
                        let runtime = app.runtime(w);
                        w.set(editor.saving, true);
                        app.run(
                            w,
                            "Save skill",
                            async move {
                                let result = match target {
                                    Target::New => runtime.save_skill(title, instructions).await,
                                    Target::Existing(id) => {
                                        runtime.edit_skill(id, title, instructions).await
                                    }
                                };
                                let result = match result {
                                    Ok(()) => runtime.skills().await,
                                    Err(error) => Err(error),
                                };
                                Ok::<_, std::convert::Infallible>(result)
                            },
                            move |w, result| {
                                if w.try_get(editor.saving).is_none() {
                                    return;
                                }
                                w.set(editor.saving, false);
                                match result {
                                    Ok(skills) => {
                                        w.set(entries, Some(skills));
                                        w.set(editor.target, None);
                                    }
                                    Err(error) => app.report(w, error),
                                }
                            },
                        );
                    })
                    .disabled(move |r: &mut ReadCx<'_>| r.get(editor.saving))
                    .test_id("save-skill"),
                )
                .child(
                    action_button("Cancel", move |w| w.set(editor.target, None))
                        .disabled(move |r: &mut ReadCx<'_>| r.get(editor.saving)),
                ),
        )
}

fn muted(value: impl IntoText) -> El {
    text(value)
        .text_size(13.0)
        .text_color(ColorToken::TextMuted)
}
