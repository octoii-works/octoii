use std::{collections::BTreeMap, sync::Arc};

use octoii_core::{BlockKind, BlockRef, SessionId, browser::BrowserOwner};
use octoii_protocol::window::{
    BlockPlacement, MountedBlock, PaneRef, WindowCommand, WindowError, WindowMode, WindowReply,
    WindowStatus,
};

type Result<T> = std::result::Result<T, WindowError>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountedPane {
    pub block: Arc<MountedBlock>,
    pub placement: BlockPlacement,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Layout {
    panes: Vec<MountedPane>,
    focused: Option<BlockRef>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionState {
    layouts: BTreeMap<SessionId, Layout>,
    active: Option<SessionId>,
    peek: Option<MountedPane>,
    focus_mode: bool,
    follow: bool,
    follow_scope: Option<SessionId>,
}

impl SessionState {
    pub fn active_session(&self) -> Option<SessionId> {
        self.active
    }

    pub fn select_session(&mut self, session: SessionId) {
        if self.active != Some(session) {
            self.active = Some(session);
            self.peek = None;
        }
    }

    pub fn visible(&self) -> impl Iterator<Item = &MountedPane> {
        self.active
            .and_then(|active| self.layouts.get(&active))
            .into_iter()
            .flat_map(|layout| &layout.panes)
            .chain(self.peek.iter())
    }

    pub fn status(&self) -> WindowStatus {
        let panes: Vec<_> = self.visible().map(|pane| pane.block.pane.clone()).collect();
        let focused = self
            .active
            .and_then(|session| self.layouts.get(&session)?.focused);
        let pane = focused
            .and_then(|block| panes.iter().find(|pane| pane.block == block))
            .or_else(|| panes.first())
            .cloned();
        WindowStatus {
            mode: if self.focus_mode {
                WindowMode::Focus
            } else {
                WindowMode::Standard
            },
            follow: self.focus_mode && self.follow,
            pane,
            panes,
        }
    }

    pub(crate) fn contains(&self, pane: &PaneRef) -> bool {
        self.visible().any(|current| current.block.pane == *pane)
    }

    pub(crate) fn mounted_browsers(&self) -> impl Iterator<Item = &PaneRef> {
        self.layouts
            .values()
            .flat_map(|layout| &layout.panes)
            .chain(self.peek.iter())
            .filter(|pane| pane.block.browser.is_some())
            .map(|pane| &pane.block.pane)
    }

    pub(crate) fn update_browser(
        &mut self,
        pane: &PaneRef,
        config: octoii_protocol::browser::BrowserPane,
    ) {
        for current in self
            .layouts
            .values_mut()
            .flat_map(|layout| &mut layout.panes)
            .chain(self.peek.iter_mut())
            .filter(|current| current.block.pane == *pane)
        {
            Arc::make_mut(&mut current.block).browser = Some(Box::new(config.clone()));
        }
    }

    pub(crate) fn close_browser(&mut self, pane: &PaneRef) {
        for layout in self.layouts.values_mut() {
            layout.panes.retain(|current| current.block.pane != *pane);
            if layout.focused == Some(pane.block)
                && !layout
                    .panes
                    .iter()
                    .any(|current| current.block.pane.block == pane.block)
            {
                layout.focused = layout.panes.first().map(|current| current.block.pane.block);
            }
        }
        if self
            .peek
            .as_ref()
            .is_some_and(|current| current.block.pane == *pane)
        {
            self.peek = None;
        }
    }

    fn check_scope(&self, scope: Option<SessionId>) -> Result<()> {
        if scope.is_some_and(|scope| {
            self.visible()
                .any(|pane| pane.block.pane.block.session_id != scope)
        }) {
            return Err(WindowError::Unauthorized);
        }
        Ok(())
    }

    fn put(&mut self, block: MountedBlock, placement: BlockPlacement, focus: bool) {
        let id = block.pane.block;
        let pane = MountedPane {
            block: Arc::new(block),
            placement,
        };
        if placement == BlockPlacement::Peek {
            self.peek = Some(pane);
            return;
        }
        let session = if placement == BlockPlacement::Replace {
            id.session_id
        } else {
            self.active.unwrap_or(id.session_id)
        };
        self.active = Some(session);
        let layout = self.layouts.entry(session).or_default();
        if let Some(existing) = layout
            .panes
            .iter_mut()
            .find(|current| current.block.pane.block == id)
        {
            // A remount changes the authorized contents, not the pane's placement.
            existing.block = pane.block;
        } else if placement == BlockPlacement::Replace
            && let Some(index) = layout
                .panes
                .iter()
                .position(|current| Some(current.block.pane.block) == layout.focused)
        {
            layout.panes[index] = pane;
            layout.focused = Some(id);
        } else {
            layout.panes.push(pane);
        }
        if focus || layout.focused.is_none() {
            layout.focused = Some(id);
        }
    }

    /// Apply a daemon-authorized display command. The bool requests native
    /// activation from the embedding application.
    pub fn apply(&mut self, command: WindowCommand) -> Result<(WindowReply, bool)> {
        let activate = match command {
            WindowCommand::Status => {
                return Ok((WindowReply::Status(Box::new(self.status())), false));
            }
            WindowCommand::Open {
                block,
                place,
                focus,
                scope,
            } => {
                self.check_scope(scope)?;
                if scope.is_some_and(|session| block.pane.block.session_id != session) {
                    return Err(WindowError::Unauthorized);
                }
                crate::browser::validate_mount(&block)?;
                let activate = focus
                    && scope.is_none()
                    && block
                        .browser
                        .as_ref()
                        .is_none_or(|browser| browser.controller == BrowserOwner::Human);
                self.put(block, place, activate);
                activate
            }
            WindowCommand::Focus { pane } => {
                if !self.contains(&pane) {
                    return Err(WindowError::PaneChanged);
                }
                if let Some(layout) = self
                    .active
                    .and_then(|session| self.layouts.get_mut(&session))
                    && layout
                        .panes
                        .iter()
                        .any(|current| current.block.pane == pane)
                {
                    layout.focused = Some(pane.block);
                }
                true
            }
            WindowCommand::ToggleFocus { scope, focus } => {
                self.check_scope(scope)?;
                self.focus_mode = !self.focus_mode;
                self.follow = false;
                self.follow_scope = None;
                focus && scope.is_none()
            }
            WindowCommand::FocusFollow {
                enabled,
                focus,
                scope,
            } => {
                self.check_scope(scope)?;
                self.focus_mode |= enabled;
                self.follow = enabled;
                self.follow_scope = if enabled { scope } else { None };
                focus && scope.is_none()
            }
            WindowCommand::FollowBlock(block) => {
                if self.follow
                    && self
                        .follow_scope
                        .is_none_or(|scope| scope == block.pane.block.session_id)
                    && !self.contains(&block.pane)
                {
                    if matches!(block.pane.kind, BlockKind::Browser(_)) || block.browser.is_some() {
                        return Err(WindowError::PaneChanged);
                    }
                    self.put(block, BlockPlacement::Replace, false);
                }
                false
            }
            WindowCommand::Capture { .. } => return Err(WindowError::CaptureUnavailable),
            WindowCommand::Browser { .. } => return Err(WindowError::WindowUnavailable),
        };
        Ok((WindowReply::Ack, activate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{ProcId, ProcInstance};
    use octoii_protocol::storage::{VolumeCursor, VolumeId};

    fn block(session: SessionId, proc: u8) -> MountedBlock {
        let owner = ProcInstance {
            proc_id: ProcId([proc; 16]),
            instance_gen: 1,
        };
        let kind = BlockKind::Terminal(owner.proc_id);
        MountedBlock {
            pane: PaneRef {
                block: BlockRef::for_kind(session, &kind),
                kind,
                owner,
                recorded: None,
                source_cursor: VolumeCursor::new(VolumeId([7; 16]), 1, 0, 1, [8; 32]),
            },
            title: "fixture".into(),
            text: None,
            browser: None,
            browser_evidence: None,
        }
    }

    #[test]
    fn scoped_commands_cannot_activate_or_follow_another_session() {
        let session = SessionId([1; 16]);
        let foreign = SessionId([2; 16]);
        let mut state = SessionState::default();
        let first = block(session, 3);
        let (_, activate) = state
            .apply(WindowCommand::Open {
                block: first.clone(),
                place: BlockPlacement::Replace,
                scope: Some(session),
                focus: true,
            })
            .unwrap();
        assert!(!activate);
        let error = state.apply(WindowCommand::Open {
            block: block(foreign, 4),
            place: BlockPlacement::Right,
            scope: Some(foreign),
            focus: false,
        });
        assert_eq!(error, Err(WindowError::Unauthorized));
        state
            .apply(WindowCommand::FocusFollow {
                enabled: true,
                focus: false,
                scope: Some(session),
            })
            .unwrap();
        state
            .apply(WindowCommand::FollowBlock(block(foreign, 4)))
            .unwrap();
        assert_eq!(state.status().pane, Some(first.pane));
    }
}
