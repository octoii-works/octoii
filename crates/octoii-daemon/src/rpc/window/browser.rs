//! The BrowserService display adapter for the authenticated Window connection.

use octoii_core::{CallerPrincipal, ProcInstance, SessionId, browser::BrowserHandle};
use octoii_protocol::{
    browser::{BrowserCitation, BrowserCommand, BrowserCommandReply},
    window::{AnchoredDraft, BlockPlacement, MountedBlock, PaneRef, WindowCommand, WindowReply},
};

use crate::{
    browser::{BrowserDisplay, DisplayBinding, Result, browser_unavailable},
    display::DisplayPort,
};

use super::WindowService;

impl BrowserDisplay for DisplayPort {
    fn binding(&self) -> Option<DisplayBinding> {
        let (id, lifetime) = self.current_viewer()?;
        Some(DisplayBinding { id, lifetime })
    }

    async fn focused_session(&self) -> Result<Option<SessionId>> {
        Ok(self
            .status(None)
            .await?
            .pane
            .map(|pane| pane.block.session_id))
    }

    async fn open_browser_pane(
        &self,
        display: &DisplayBinding,
        block: MountedBlock,
        focus: bool,
        scope: Option<SessionId>,
    ) -> Result<()> {
        let result = self
            .request(
                Some(&display.id),
                WindowCommand::Open {
                    block,
                    place: BlockPlacement::Right,
                    focus,
                    scope,
                },
            )
            .await;
        match result {
            Ok(WindowReply::Ack) => Ok(()),
            _ => Err(browser_unavailable()),
        }
    }

    async fn execute_browser_command(
        &self,
        display: &DisplayBinding,
        pane: &PaneRef,
        command: BrowserCommand,
    ) -> Result<BrowserCommandReply> {
        let result = self
            .request(
                Some(&display.id),
                WindowCommand::Browser {
                    pane: pane.clone(),
                    command: Box::new(command),
                },
            )
            .await;
        match result {
            Ok(WindowReply::Browser(result)) => result.map_err(Into::into),
            _ => Err(browser_unavailable()),
        }
    }
}

impl WindowService {
    pub(super) async fn authorize_browser_pane(
        &self,
        principal: &CallerPrincipal,
        handle: BrowserHandle,
        pane: &PaneRef,
    ) -> Result<()> {
        self.runtime
            .browsers
            .authorize_client_pane(&self.runtime, &self.display, principal, handle, pane)
            .await
    }

    pub(super) async fn browser_cite(
        &self,
        pane: PaneRef,
        target: ProcInstance,
        citation: BrowserCitation,
    ) -> Result<AnchoredDraft> {
        self.runtime
            .browsers
            .cite(&self.runtime, &self.display, pane, target, citation)
            .await
    }
}
