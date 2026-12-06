//! Trusted native browser gestures and window-local presentation.

use octara::Redacted;
use octoii_core::browser::{BrowserOwner, BrowserProfile};

use super::*;

const MAX_QUEUED_ACTIONS: usize = 32;

/// A human gesture for the native host. This payload never crosses the Proc wire.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BrowserAction {
    Navigate(Redacted<String>),
    Back,
    Forward,
    Reload,
    SetProfile(BrowserProfile),
    TakeControl,
    Release,
    BeginCite {
        composer: ProcInstance,
        request_id: u64,
    },
    Close,
}

/// The address and history exposed only to the local native window.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BrowserPresentation {
    pub revision: u64,
    pub address: Redacted<String>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub loading: bool,
}

#[derive(Clone, PartialEq)]
pub(crate) struct BrowserMount {
    pane: PaneRef,
    configuration: BrowserPane,
}

impl BrowserMount {
    fn matches(&self, pane: &PaneRef, handle: &BrowserHandle) -> bool {
        &self.pane == pane && &self.configuration.handle == handle
    }

    fn intent(&self, action: BrowserAction) -> Intent {
        Intent::Browser {
            pane: self.pane.clone(),
            handle: self.configuration.handle,
            revision: self.configuration.revision,
            action,
        }
    }
}

#[derive(Clone, PartialEq)]
struct PendingCite {
    source: BrowserMount,
    composer: ProcInstance,
    request_id: u64,
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct BrowserUi {
    mounts: BTreeMap<BlockRef, BrowserMount>,
    presentation: BTreeMap<BlockRef, BrowserPresentation>,
    queue: VecDeque<Intent>,
    pending_cite: Option<PendingCite>,
    next_request: u64,
}

impl BrowserUi {
    fn mount(&self, pane: &PaneRef, handle: &BrowserHandle) -> Option<&BrowserMount> {
        self.mounts
            .get(&pane.block)
            .filter(|mount| mount.matches(pane, handle))
    }

    pub(crate) fn configuration(
        &self,
        pane: &PaneRef,
        handle: &BrowserHandle,
    ) -> Option<&BrowserPane> {
        self.mount(pane, handle).map(|mount| &mount.configuration)
    }

    pub(crate) fn presentation(
        &self,
        pane: &PaneRef,
        handle: &BrowserHandle,
    ) -> Option<&BrowserPresentation> {
        self.mount(pane, handle)?;
        self.presentation.get(&pane.block)
    }

    pub(crate) fn citing(&self, pane: &PaneRef, handle: &BrowserHandle) -> bool {
        self.pending_cite
            .as_ref()
            .is_some_and(|cite| cite.source.matches(pane, handle))
    }

    fn update_configuration(&mut self, mount: BrowserMount) {
        let key = mount.pane.block;
        if self
            .pending_cite
            .as_ref()
            .is_some_and(|cite| cite.source.pane.block == key && cite.source != mount)
        {
            self.pending_cite = None;
        }
        self.presentation.remove(&key);
        self.mounts.insert(key, mount);
    }
}

impl State {
    pub(super) fn put_browser(
        &mut self,
        block: MountedBlock,
        place: BlockPlacement,
        focus: bool,
        host: HostId,
    ) -> Result<(), WindowError> {
        let browser = valid_mount(&block)?;
        let session = browser.handle.session;
        let content = PaneContent {
            block: block.pane.block,
            kind: block.pane.kind.clone(),
            title: block.title.clone(),
            instance: Some(block.pane.owner),
            cwd: None,
        };
        if let Some(existing) = self.browser_mounts().get(&content.block) {
            if !existing.matches(&block.pane, &browser.handle) {
                return Err(WindowError::PaneChanged);
            }
            if focus {
                self.window.activate_session(host, session);
                if let Some(id) = self
                    .window
                    .active_layout()
                    .and_then(|layout| {
                        layout
                            .tree
                            .panes()
                            .into_iter()
                            .find(|leaf| leaf.content.block == content.block)
                    })
                    .map(|leaf| leaf.id)
                {
                    self.window.focus_local(id);
                }
            }
            return Ok(());
        }
        if focus && place == BlockPlacement::Peek {
            self.inline_diff = None;
            self.window.close_overlay();
            self.window.set_peek(Some(Peek { host, content }));
        } else {
            let axis = match (place, focus) {
                (BlockPlacement::Down, _) => Some(SplitAxis::Vertical),
                (BlockPlacement::Right, _) | (_, false) => Some(SplitAxis::Horizontal),
                _ => None,
            };
            if focus || (self.window.active_session().is_none() && self.window.peek().is_none()) {
                if self.window.active_session() != Some(session) {
                    self.inline_diff = None;
                }
                self.window.activate_session(host, session);
            } else {
                self.window.open_background_session(session);
            }
            self.window
                .mount_resolved(host, session, content, axis, focus)
                .map_err(host_error)?;
        }
        self.blocks.insert(block.pane.block, Arc::new(block));
        Ok(())
    }

    pub(super) fn browser_mounts(&self) -> BTreeMap<BlockRef, BrowserMount> {
        self.window
            .layouts()
            .iter()
            .flat_map(|layout| layout.tree.panes())
            .map(|pane| &pane.content)
            .chain(self.window.peek().map(|peek| &peek.content))
            .filter_map(|content| {
                let block = self.resolved(content)?;
                let configuration = block.browser.as_deref()?.clone();
                Some((
                    content.block,
                    BrowserMount {
                        pane: block.pane.clone(),
                        configuration,
                    },
                ))
            })
            .collect()
    }

    fn visible_browser(&self, pane: &PaneRef, handle: &BrowserHandle) -> bool {
        self.visible().any(|block| {
            &block.pane == pane
                && block
                    .browser
                    .as_ref()
                    .is_some_and(|browser| &browser.handle == handle)
        })
    }

    fn composer(&self, session: SessionId) -> Option<ProcInstance> {
        let candidate = |pane: &Pane| {
            (matches!(pane.content.kind, BlockKind::Agent(_))
                && pane.content.block.session_id == session)
                .then_some(pane.content.instance)
                .flatten()
        };
        let layout = self.window.active_layout()?;
        if let Some(selected) = candidate(layout.focused()) {
            return Some(selected);
        }
        if self.window.zoomed_pane().is_some() {
            return None;
        }
        let mut candidates = layout.tree.panes().into_iter().filter_map(candidate);
        let first = candidates.next()?;
        candidates.next().is_none().then_some(first)
    }
}

pub(super) fn valid_mount(block: &MountedBlock) -> Result<&BrowserPane, WindowError> {
    let browser = block.browser.as_deref().ok_or(WindowError::PaneChanged)?;
    let kind = BlockKind::Browser(browser.handle);
    if block.pane.kind != kind
        || block.pane.block != BlockRef::for_kind(browser.handle.session, &kind)
        || block.pane.recorded.is_some()
        || block.text.is_some()
        || !valid_controller(browser)
        || matches!(browser.created_by, BrowserOwner::Proc(owner) if owner != block.pane.owner)
    {
        return Err(WindowError::PaneChanged);
    }
    Ok(browser)
}

fn valid_controller(browser: &BrowserPane) -> bool {
    browser.controller == BrowserOwner::Human
        || (browser.controller == browser.created_by
            && browser.profile == BrowserProfile::Ephemeral)
}

impl Shell {
    pub(crate) fn browser_notice(self, w: &mut WriteCx<'_>, message: &'static str) {
        w.set_if_changed(self.notice, Some(message.into()));
    }
    pub(super) fn sync_browsers(
        self,
        w: &mut WriteCx<'_>,
        mounts: BTreeMap<BlockRef, BrowserMount>,
    ) {
        let mut browser = w.get(self.browser_ui);
        browser.mounts.retain(|key, old| {
            if mounts
                .get(key)
                .is_some_and(|new| old.matches(&new.pane, &new.configuration.handle))
            {
                true
            } else {
                browser.presentation.remove(key);
                browser.queue.push_back(old.intent(BrowserAction::Close));
                false
            }
        });
        for (key, mount) in mounts {
            if browser
                .mounts
                .get(&key)
                .is_none_or(|old| old.configuration.revision < mount.configuration.revision)
            {
                browser.update_configuration(mount);
            }
        }
        if browser.pending_cite.as_ref().is_some_and(|cite| {
            browser
                .mount(&cite.source.pane, &cite.source.configuration.handle)
                .is_none()
        }) {
            browser.pending_cite = None;
        }
        w.set_if_changed(self.browser_ui, browser);
    }

    pub(super) fn take_browser_intent(self, w: &mut WriteCx<'_>) -> Option<Intent> {
        let mut browser = w.get(self.browser_ui);
        while let Some(intent) = browser.queue.pop_front() {
            let Intent::Browser {
                pane,
                handle,
                revision,
                action,
            } = &intent
            else {
                continue;
            };
            let current = if matches!(action, BrowserAction::Close) {
                browser
                    .mounts
                    .get(&pane.block)
                    .is_none_or(|mount| mount.configuration.handle != *handle)
            } else {
                browser
                    .mount(pane, handle)
                    .is_some_and(|mount| mount.configuration.revision == *revision)
            };
            if current {
                w.set(self.browser_ui, browser);
                return Some(intent);
            }
        }
        w.set_if_changed(self.browser_ui, browser);
        None
    }

    pub(crate) fn browser_action(
        self,
        w: &mut WriteCx<'_>,
        pane: &PaneRef,
        handle: &BrowserHandle,
        action: BrowserAction,
    ) -> bool {
        if w.with(self.security, Option::is_some)
            || !w.with(self.state, |state| state.visible_browser(pane, handle))
        {
            return false;
        }
        let mut browser = w.get(self.browser_ui);
        let Some(mount) = browser.mount(pane, handle).cloned() else {
            return false;
        };
        if browser.queue.len() >= MAX_QUEUED_ACTIONS {
            w.set_if_changed(self.notice, Some("Browser controls are busy".into()));
            return false;
        }
        if browser.citing(pane, handle) {
            browser.pending_cite = None;
        }
        browser.queue.push_back(mount.intent(action));
        w.set(self.browser_ui, browser);
        true
    }

    pub(crate) fn begin_browser_cite(
        self,
        w: &mut WriteCx<'_>,
        pane: &PaneRef,
        handle: &BrowserHandle,
    ) {
        if w.with(self.security, Option::is_some) {
            return;
        }
        if w.with(self.submission, Submission::busy) || w.with(self.draft, Option::is_some) {
            w.set_if_changed(
                self.notice,
                Some("Finish the current citation first".into()),
            );
            return;
        }
        let mut browser = w.get(self.browser_ui);
        if browser.pending_cite.is_some() {
            return;
        }
        if browser.queue.len() >= MAX_QUEUED_ACTIONS {
            w.set_if_changed(self.notice, Some("Browser controls are busy".into()));
            return;
        }
        let session = pane.block.session_id;
        let composer = w
            .with(self.state, |state| {
                state
                    .visible_browser(pane, handle)
                    .then(|| state.composer(session))
                    .flatten()
            })
            .filter(|composer| self.live_composer(w, session, *composer));
        let Some(composer) = composer else {
            w.set_if_changed(
                self.notice,
                Some("Select an Agent pane in this session to cite the page".into()),
            );
            return;
        };
        let Some(source) = browser.mount(pane, handle).cloned() else {
            return;
        };
        let Some(request_id) = browser.next_request.checked_add(1) else {
            return;
        };
        browser.next_request = request_id;
        browser.pending_cite = Some(PendingCite {
            source: source.clone(),
            composer,
            request_id,
        });
        browser
            .queue
            .push_back(source.intent(BrowserAction::BeginCite {
                composer,
                request_id,
            }));
        w.set(self.browser_ui, browser);
    }

    fn live_composer(
        self,
        w: &mut WriteCx<'_>,
        session: SessionId,
        instance: ProcInstance,
    ) -> bool {
        w.with(self.snapshot, |snapshot| {
            !snapshot.unavailable
                && snapshot.processes.iter().any(|proc| {
                    proc.session_id == session
                        && proc.instance() == instance
                        && proc.driver.has_entries()
                        && proc.state.accepts_input()
                })
        })
    }
}

/// Lists every logical browser attachment, including inactive Session tabs.
pub fn mounted_browsers(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<Vec<(PaneRef, BrowserHandle)>, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(Vec::new());
    };
    app.update_window(window, |w| {
        w.with(shell.state, |state| {
            state
                .browser_mounts()
                .into_values()
                .map(|mount| (mount.pane, mount.configuration.handle))
                .collect()
        })
    })
}

/// Remove an attachment that the daemon has already closed.
pub fn remove_browser_pane(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    pane: &PaneRef,
    handle: &BrowserHandle,
) -> Result<bool, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(false);
    };
    app.update_window(window, |w| {
        let mut state = w.get(shell.state);
        if !state.browser_mounts().get(&pane.block).is_some_and(|old| old.matches(pane, handle)) {
            return false;
        }
        state.window.remove_browser(*handle);
        state.blocks.remove(&pane.block);
        let mut local = w.get(shell.browser_ui);
        local.mounts.remove(&pane.block);
        local.presentation.remove(&pane.block);
        local.queue.retain(|intent| {
            !matches!(intent, Intent::Browser { pane: queued, handle: identity, .. } if queued == pane && identity == handle)
        });
        if local.citing(pane, handle) {
            local.pending_cite = None;
        }
        w.set_if_changed(shell.browser_ui, local);
        w.set_if_changed(shell.state, state);
        true
    })
}

/// Apply a trusted host update to an existing exact attachment without remounting it.
pub fn update_browser_pane(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    pane: &PaneRef,
    configuration: BrowserPane,
) -> Result<bool, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(false);
    };
    app.update_window(window, |w| update_browser(shell, w, pane, configuration))
}

pub(super) fn update_browser(
    shell: Shell,
    w: &mut WriteCx<'_>,
    pane: &PaneRef,
    configuration: BrowserPane,
) -> bool {
    let mounts = w.with(shell.state, State::browser_mounts);
    if !mounts
        .get(&pane.block)
        .is_some_and(|old| old.matches(pane, &configuration.handle))
    {
        return false;
    }
    shell.sync_browsers(w, mounts);
    let mut browser = w.get(shell.browser_ui);
    let Some(old) = browser.mount(pane, &configuration.handle) else {
        return false;
    };
    if !valid_controller(&configuration)
        || old.configuration.created_by != configuration.created_by
        || old.configuration.revision > configuration.revision
    {
        return false;
    }
    if old.configuration.revision == configuration.revision {
        return old.configuration == configuration;
    }
    browser.update_configuration(BrowserMount {
        pane: pane.clone(),
        configuration,
    });
    w.set(shell.browser_ui, browser);
    true
}

/// Accept history and address data from the actual native view for this revision.
pub fn update_browser_presentation(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    pane: &PaneRef,
    handle: &BrowserHandle,
    presentation: BrowserPresentation,
) -> Result<bool, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(false);
    };
    app.update_window(window, |w| {
        let mounts = w.with(shell.state, State::browser_mounts);
        if !mounts
            .get(&pane.block)
            .is_some_and(|old| old.matches(pane, handle))
        {
            return false;
        }
        shell.sync_browsers(w, mounts);
        let mut browser = w.get(shell.browser_ui);
        if browser
            .mount(pane, handle)
            .is_none_or(|mount| mount.configuration.revision != presentation.revision)
        {
            return false;
        }
        browser.presentation.insert(pane.block, presentation);
        w.set_if_changed(shell.browser_ui, browser);
        true
    })
}

/// Stage an immutable citation returned by the trusted host. The Send gesture is separate.
pub fn complete_browser_cite(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    pane: &PaneRef,
    handle: &BrowserHandle,
    request_id: u64,
    result: Result<AnchoredDraft, String>,
) -> Result<bool, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(false);
    };
    app.update_window(window, |w| {
        let mut browser = w.get(shell.browser_ui);
        let Some(pending) = browser.pending_cite.as_ref() else {
            return false;
        };
        if pending.request_id != request_id || !pending.source.matches(pane, handle) {
            return false;
        }
        let session = pane.block.session_id;
        let composer = pending.composer;
        let still_current = browser.mount(pane, handle) == Some(&pending.source)
            && w.with(shell.state, |state| {
                state.visible_browser(pane, handle) && state.composer(session) == Some(composer)
            })
            && shell.live_composer(w, session, composer);
        browser.pending_cite = None;
        w.set(shell.browser_ui, browser);
        if !still_current
            || w.with(shell.draft, Option::is_some)
            || w.with(shell.submission, Submission::busy)
        {
            return false;
        }
        let draft = match result {
            Ok(draft)
                if draft.owner() == composer
                    && draft.pane.block.session_id == session
                    && matches!(draft.pane.kind, BlockKind::Artifact(_))
                    && draft.message_seq.is_none()
                    && !draft.excerpt.is_empty() =>
            {
                draft
            }
            Ok(_) => return false,
            Err(error) => {
                w.set_if_changed(shell.notice, Some(error));
                return false;
            }
        };
        w.set(shell.draft, Some(Arc::new(draft)));
        w.set(shell.comment, String::new());
        w.set(shell.submission, Submission::Idle);
        w.set(shell.selection, None);
        true
    })
}

pub(crate) fn may_release(configuration: &BrowserPane) -> bool {
    matches!(configuration.created_by, BrowserOwner::Proc(_))
        && configuration.controller == BrowserOwner::Human
        && configuration.profile == BrowserProfile::Ephemeral
}
