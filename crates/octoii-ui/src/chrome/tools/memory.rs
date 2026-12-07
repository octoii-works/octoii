use super::*;
use octara_kit::{switch, text_area, text_field};
use octoii_core::memory::{MemoryContext, MemoryDraft, MemoryNote, MemoryScope, MemorySummary};

#[derive(Clone, Default, PartialEq)]
pub(super) struct Memory {
    workspace: Option<WorkspaceId>,
    list: Vec<MemorySummary>,
    scopes: Vec<MemoryScope>,
    loaded: bool,
    query: String,
    include_archived: bool,
    selected: Option<MemoryNote>,
    archived_at_ms: Option<u64>,
    draft: Option<MemoryDraft>,
    tag_input: String,
}

impl Memory {
    pub(super) fn update(&mut self, request: MemoryRequest, reply: MemoryReply) {
        if matches!(&request, MemoryRequest::List { context, .. }
            | MemoryRequest::Search { context, .. }
            | MemoryRequest::Get { context, .. } if context.workspace != self.workspace)
        {
            return;
        }
        if matches!(&request, MemoryRequest::Scopes { workspace } if *workspace != self.workspace) {
            return;
        }
        match reply {
            MemoryReply::Scopes(scopes) => self.scopes = scopes,
            MemoryReply::Notes(notes) => {
                self.loaded = true;
                self.list = notes;
            }
            MemoryReply::Note {
                note,
                archived_at_ms,
            } => {
                self.selected = Some(note);
                self.archived_at_ms = archived_at_ms;
                if matches!(request, MemoryRequest::Set { .. }) {
                    self.draft = None;
                }
            }
            MemoryReply::Ack => {}
        }
    }

    fn context(&self, scope: Option<MemoryScope>) -> MemoryContext {
        MemoryContext {
            workspace: self.workspace,
            scope,
        }
    }

    fn begin_edit(&mut self) {
        self.draft = Some(if let Some(note) = &self.selected {
            MemoryDraft {
                id: note.id.clone(),
                scope: note.scope,
                pinned: note.pinned,
                title: note.title.clone(),
                body: note.body.clone(),
                tags: note.tags.clone(),
            }
        } else {
            MemoryDraft {
                id: String::new(),
                scope: self
                    .workspace
                    .map_or(MemoryScope::Global, MemoryScope::Workspace),
                title: String::new(),
                body: String::new(),
                tags: Vec::new(),
                pinned: false,
            }
        });
        self.tag_input = self
            .draft
            .as_ref()
            .map_or_else(String::new, |note| note.tags.join(", "));
    }
}

impl Shell {
    pub(super) fn load_memory(self, w: &mut WriteCx<'_>) {
        let session = w.with(self.state, |state| state.window.active_session());
        let workspace = w.with(self.snapshot, |snapshot| {
            snapshot
                .sessions
                .iter()
                .find(|row| Some(row.id) == session)
                .map(|row| row.workspace)
        });
        let mut tools = w.get(self.tools);
        if tools.memory.workspace != workspace {
            tools.memory = Memory {
                workspace,
                ..Memory::default()
            };
        }
        let memory = &tools.memory;
        let context = memory.context(None);
        let include_archived = memory.include_archived;
        let query = memory.query.trim();
        let request = if query.is_empty() {
            MemoryRequest::List {
                context,
                include_archived,
            }
        } else {
            MemoryRequest::Search {
                context,
                query: query.into(),
                include_archived,
            }
        };
        w.set_if_changed(self.tools, tools);
        self.request_tool(w, Request::Memory(request));
    }

    pub(super) fn memory(self, _b: &mut BuildCx<'_>) -> View {
        tool_view(
            move |r| {
                r.with(self.tools, |tools| {
                    (
                        tools.memory.draft.is_some(),
                        tools.memory.selected.is_some(),
                    )
                })
            },
            move |b, state| match state {
                (true, selected) => self.edit_note(b, !selected),
                (false, true) => self.note(b),
                _ => self.memory_list(b),
            },
        )
    }

    fn memory_list(self, b: &mut BuildCx<'_>) -> View {
        let query = b.binding(
            move |r| r.with(self.tools, |tools| tools.memory.query.clone()),
            move |w, value| self.update_memory(w, |memory| memory.query = value),
        );
        let archived = b.binding(
            move |r| r.with(self.tools, |tools| tools.memory.include_archived),
            move |w, value| {
                self.update_memory(w, |memory| memory.include_archived = value);
                self.load_memory(w);
            },
        );
        vstack()
            .fill()
            .min_height(0)
            .spacing(spacing_steps(2.))
            .test_id("memory-list")
            .child(
                hstack()
                    .child(
                        text_field(query)
                            .placeholder("Search memory")
                            .fill_width()
                            .on_submit(move |w| self.load_memory(w)),
                    )
                    .child(button("Search").on_tap(move |w| self.load_memory(w))),
            )
            .child(
                hstack()
                    .child(text("Show archived"))
                    .child(switch(archived).label("Show archived"))
                    .child(
                        button("New note")
                            .test_id("memory-note-new")
                            .disabled(move |r: &mut ReadCx<'_>| {
                                r.with(self.tools, |tools| tools.pending.is_some())
                            })
                            .on_tap(move |w| {
                                self.update_memory(w, Memory::begin_edit);
                                let workspace = w.with(self.tools, |tools| tools.memory.workspace);
                                self.request_tool(
                                    w,
                                    Request::Memory(MemoryRequest::Scopes { workspace }),
                                );
                            }),
                    ),
            )
            .child(tool_view(
                move |r| {
                    r.with(self.tools, |tools| {
                        (tools.memory.loaded, tools.memory.list.clone())
                    })
                },
                move |_, (loaded, rows)| {
                    let mut list = vstack()
                        .grow(1.)
                        .min_height(0)
                        .fill_width()
                        .scroll(Axis::Vertical)
                        .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y);
                    if rows.is_empty() {
                        list = list.child(caption(if *loaded {
                            "No matching notes"
                        } else {
                            "Loading notes…"
                        }));
                    }
                    for row in rows {
                        let (id, scope) = (row.id.clone(), row.scope);
                        list = list.child(
                            vstack()
                                .fill_width()
                                .child(
                                    button(row.title.clone())
                                        .test_id("memory-note-open")
                                        .ghost()
                                        .on_tap(move |w| {
                                            let context = w.with(self.tools, |tools| {
                                                tools.memory.context(Some(scope))
                                            });
                                            self.request_tool(
                                                w,
                                                Request::Memory(MemoryRequest::Get {
                                                    context,
                                                    id: id.clone(),
                                                }),
                                            );
                                        }),
                                )
                                .child(caption(format!(
                                    "{} · {}{}",
                                    row.id,
                                    scope_label(&row.scope),
                                    if row.pinned { " · Pinned" } else { "" }
                                ))),
                        );
                    }
                    list
                },
            ))
            .into_view()
    }

    fn note(self, _b: &mut BuildCx<'_>) -> View {
        vstack()
            .fill()
            .min_height(0)
            .spacing(spacing_steps(2.))
            .child(
                hstack()
                    .child(button("Back to notes").ghost().on_tap(move |w| {
                        self.update_memory(w, |memory| memory.selected = None);
                        self.load_memory(w);
                    }))
                    .child(
                        button("Edit")
                            .test_id("memory-note-edit")
                            .on_tap(move |w| self.update_memory(w, Memory::begin_edit)),
                    ),
            )
            .child(tool_view(
                move |r| {
                    r.with(self.tools, |tools| {
                        (
                            tools.memory.selected.clone(),
                            tools.memory.archived_at_ms.is_some(),
                        )
                    })
                },
                move |b, (note, archived)| {
                    let Some(note) = note else { return vstack() };
                    let scope = note.scope;
                    let id = note.id.clone();
                    let archive = !archived;
                    vstack()
                        .grow(1.)
                        .min_height(0)
                        .fill_width()
                        .test_id("memory-note")
                        .child(text(note.title.clone()))
                        .child(caption(format!(
                            "{} · {}{}",
                            note.id,
                            scope_label(&note.scope),
                            if note.pinned { " · Pinned" } else { "" }
                        )))
                        .child((!note.tags.is_empty()).then(|| caption(note.tags.join(" · "))))
                        .child(doc::DocBlock::memory(b, &note.body))
                        .child(
                            button(if archive { "Archive" } else { "Restore" })
                                .ghost()
                                .on_tap(move |w| {
                                    self.request_tool(
                                        w,
                                        Request::Memory(MemoryRequest::Archive {
                                            scope,
                                            id: id.clone(),
                                            archived: archive,
                                        }),
                                    )
                                }),
                        )
                },
            ))
            .into_view()
    }

    fn edit_note(self, b: &mut BuildCx<'_>, new: bool) -> View {
        let id = self.draft_field(b, |note| note.id.clone(), |note, value| note.id = value);
        let title = self.draft_field(
            b,
            |note| note.title.clone(),
            |note, value| note.title = value,
        );
        let body = self.draft_field(b, |note| note.body.clone(), |note, value| note.body = value);
        let tags = b.binding(
            move |r| r.with(self.tools, |tools| tools.memory.tag_input.clone()),
            move |w, value| self.update_memory(w, |memory| memory.tag_input = value),
        );
        let pinned = b.binding(
            move |r| {
                r.with(self.tools, |tools| {
                    tools.memory.draft.as_ref().is_some_and(|note| note.pinned)
                })
            },
            move |w, value| {
                self.update_memory(w, |memory| {
                    if let Some(note) = &mut memory.draft {
                        note.pinned = value;
                    }
                })
            },
        );
        vstack()
            .fill()
            .min_height(0)
            .scroll(Axis::Vertical)
            .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y)
            .spacing(spacing_steps(2.))
            .test_id("memory-editor")
            .child(new.then(|| text_field(id).placeholder("Note ID").fill_width()))
            .child(new.then(|| self.creation_scopes()))
            .child(caption(move |r: &mut ReadCx<'_>| {
                r.with(self.tools, |tools| {
                    tools
                        .memory
                        .draft
                        .as_ref()
                        .map(|note| scope_label(&note.scope))
                        .unwrap_or_default()
                })
            }))
            .child(text_field(title).placeholder("Title").fill_width())
            .child(
                text_field(tags)
                    .placeholder("Tags, separated by commas")
                    .fill_width(),
            )
            .child(
                hstack()
                    .child(text("Pinned"))
                    .child(switch(pinned).label("Pinned")),
            )
            .child(
                text_area(body)
                    .placeholder("Markdown")
                    .rows(6, 14)
                    .fill_width()
                    .test_id("memory-markdown-editor"),
            )
            .child(
                hstack()
                    .child(
                        button("Cancel")
                            .ghost()
                            .on_tap(move |w| self.update_memory(w, |memory| memory.draft = None)),
                    )
                    .child(
                        button("Save note")
                            .test_id("memory-note-save")
                            .on_tap(move |w| {
                                if let Some(note) = w.with(self.tools, |tools| {
                                    let mut note = tools.memory.draft.clone()?;
                                    note.tags = tools
                                        .memory
                                        .tag_input
                                        .split(',')
                                        .map(str::trim)
                                        .filter(|tag| !tag.is_empty())
                                        .map(str::to_owned)
                                        .collect();
                                    Some(note)
                                }) {
                                    match note.validate() {
                                        Ok(()) => self.request_tool(
                                            w,
                                            Request::Memory(MemoryRequest::Set { note }),
                                        ),
                                        Err(error) => {
                                            let mut tools = w.get(self.tools);
                                            tools.error = Some(error.to_string());
                                            w.set_if_changed(self.tools, tools);
                                        }
                                    }
                                }
                            }),
                    ),
            )
            .into_view()
    }

    fn creation_scopes(self) -> View {
        tool_view(
            move |r| r.with(self.tools, |tools| tools.memory.scopes.clone()),
            move |_, scopes| {
                if scopes.len() < 2 {
                    return hstack();
                }
                let mut controls = hstack();
                for scope in scopes {
                    let selected = *scope;
                    let chosen = *scope;
                    controls = controls.child(
                        button(scope_label(scope))
                            .test_id(format!(
                                "memory-scope-{}",
                                scope_label(scope).to_ascii_lowercase()
                            ))
                            .control_size(ControlSize::Small)
                            .selected(move |r: &mut ReadCx<'_>| {
                                r.with(self.tools, |tools| {
                                    tools
                                        .memory
                                        .draft
                                        .as_ref()
                                        .is_some_and(|note| note.scope == selected)
                                })
                            })
                            .on_tap(move |w| {
                                self.update_memory(w, |memory| {
                                    if let Some(note) = &mut memory.draft {
                                        note.scope = chosen;
                                    }
                                })
                            }),
                    );
                }
                controls
            },
        )
    }

    fn draft_field(
        self,
        b: &mut BuildCx<'_>,
        read: fn(&MemoryDraft) -> String,
        write: fn(&mut MemoryDraft, String),
    ) -> Binding<String> {
        b.binding(
            move |r| {
                r.with(self.tools, |tools| {
                    tools.memory.draft.as_ref().map(read).unwrap_or_default()
                })
            },
            move |w, value| {
                self.update_memory(w, |memory| {
                    if let Some(note) = &mut memory.draft {
                        write(note, value);
                    }
                })
            },
        )
    }

    fn update_memory(self, w: &mut WriteCx<'_>, update: impl FnOnce(&mut Memory)) {
        let mut tools = w.get(self.tools);
        update(&mut tools.memory);
        w.set_if_changed(self.tools, tools);
    }
}

fn scope_label(scope: &MemoryScope) -> &'static str {
    match scope {
        MemoryScope::Global => "Global",
        MemoryScope::Repo(_) => "Repository",
        MemoryScope::Workspace(_) => "Workspace",
    }
}
