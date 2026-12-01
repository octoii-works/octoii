use std::{collections::BTreeMap, sync::Arc};

use octara::{
    App, AppError, EditorEvent, Input,
    model::identity::{NodeId, WindowId},
    model::input::{Button, InteractionEvent},
    tree::editor::EditorSession,
};
use octoii_ui_views::views::BrowserAddressFocus;

#[derive(Clone)]
pub(super) struct DraftThread(pub(super) Arc<str>);

/// Restores UTF-8 draft selections and applies selection requests from the active editor.
#[derive(Default)]
pub struct EditorSelections {
    mounted: BTreeMap<WindowId, NodeId>,
    selection: BTreeMap<Arc<str>, (usize, usize)>,
}

impl EditorSelections {
    /// A pointer press sets a fresh caret in the editor receiving it.
    pub fn before_input(&mut self, app: &App, id: WindowId, input: &Input) {
        let Input::Interaction(InteractionEvent::PointerDown {
            button: Button::Primary,
            target,
            ..
        }) = input
        else {
            return;
        };
        let runtime = app.runtime();
        let Some(window) = runtime.window(id) else {
            return;
        };
        let tree = window.tree();
        if !tree.contains_target(target.hit) {
            return;
        }
        let editor = std::iter::successors(target.hit.node(), |&node| tree.logical_parent(node))
            .find(|&node| tree.editor(node).is_some());
        if let Some(node) = editor
            && window
                .node_context::<DraftThread>(runtime.world(), node)
                .is_some()
        {
            self.mounted.insert(id, node);
        }
    }

    pub fn sync(&mut self, app: &mut App, id: WindowId) -> Result<(), AppError> {
        let runtime = app.runtime();
        let Some(window) = runtime.window(id) else {
            self.mounted.remove(&id);
            return Ok(());
        };
        let Some(editor) = EditorSession::active(window.tree()) else {
            return Ok(());
        };
        let Some(state) = editor.state().filter(|state| !state.composing) else {
            return Ok(());
        };
        let node = state.session.node;
        let value = editor.editor().value();
        if let Some((_, focus)) = window.node_context::<BrowserAddressFocus>(runtime.world(), node)
        {
            let selection = (0, value.len());
            if focus.take() && state.selection != selection {
                app.dispatch(
                    id,
                    Input::Editor(EditorEvent::Select {
                        session: state.session,
                        expected_rev: state.revision,
                        selection,
                    }),
                )?;
            }
            return Ok(());
        }
        let Some((_, DraftThread(thread))) = window.node_context(runtime.world(), node) else {
            return Ok(());
        };
        let remounted = self.mounted.insert(id, node) != Some(node);
        let selection = if remounted {
            self.selection
                .get(&thread)
                .map_or(state.selection, |&(anchor, caret)| {
                    (
                        value.floor_char_boundary(anchor),
                        value.floor_char_boundary(caret),
                    )
                })
        } else {
            state.selection
        };
        self.selection.insert(thread, selection);
        if selection != state.selection {
            app.dispatch(
                id,
                Input::Editor(EditorEvent::Select {
                    session: state.session,
                    expected_rev: state.revision,
                    selection,
                }),
            )?;
        }
        Ok(())
    }
}
