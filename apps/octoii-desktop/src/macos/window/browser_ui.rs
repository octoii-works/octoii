//! Route authenticated display commands and natural user gestures to the exact native pane.

use std::{collections::BTreeSet, time::Duration};

use octara::model::privacy::SensitiveCx;
use octoii_client::browser::{
    BrowserCommand, BrowserCommandReply, BrowserCommandResult, BrowserPane,
};
use octoii_core::{
    BlockKind,
    browser::{BrowserError, BrowserHandle, BrowserOp, BrowserRequest, BrowserTarget},
};
use octoii_ui::chrome::BrowserAction;

use super::*;

const PICK_DEADLINE: Duration = Duration::from_secs(45);
// Complete before the resident's serial display channel terminates the connection.
const COMMAND_DEADLINE: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct BrowserTasks {
    commands: Vec<PendingBrowser>,
    known: BTreeSet<BrowserHandle>,
    closing: BTreeSet<BrowserHandle>,
    takeovers: BTreeSet<BrowserHandle>,
}

struct PendingBrowser {
    pane: PaneRef,
    handle: BrowserHandle,
    result: oneshot::Receiver<BrowserCommandResult>,
    deadline: Instant,
    destination: Destination,
}

enum Destination {
    Display {
        reply: Reply,
        configuration: Option<Box<BrowserPane>>,
        close: bool,
    },
    Cite {
        composer: ProcInstance,
        request_id: u64,
    },
}

impl BrowserTasks {
    pub(super) fn needs_poll(&self) -> bool {
        !self.commands.is_empty() || !self.closing.is_empty() || !self.takeovers.is_empty()
    }
}

impl DesktopHost {
    pub(super) fn browser_command(
        &mut self,
        app: &mut App,
        window: WindowId,
        pane: PaneRef,
        command: BrowserCommand,
        reply: Reply,
    ) -> Result<(), AppError> {
        let BlockKind::Browser(handle) = pane.kind else {
            let _ = reply.send(Err(WindowError::PaneChanged));
            return Ok(());
        };
        let close = matches!(command, BrowserCommand::Close { .. });
        let human_close = matches!(command, BrowserCommand::Close { human: true, .. });
        if security_active(&self.display, app, window)? && !human_close {
            return finish_display(reply, Err(BrowserError::HumanControlled));
        }
        if command == BrowserCommand::Cite {
            // The picker is started only by the user's local toolbar gesture.
            return finish_display(reply, Err(BrowserError::HumanControlled));
        }
        let configuration = match &command {
            BrowserCommand::Update(configuration) if configuration.handle == handle => {
                Some(Box::new(configuration.clone()))
            }
            BrowserCommand::Update(_) => {
                return finish_display(reply, Err(BrowserError::UnknownHandle));
            }
            _ => None,
        };
        match self.browser.operate(app, window, &pane, command) {
            Ok(result) => self.browser_tasks.commands.push(PendingBrowser {
                pane,
                handle,
                result,
                deadline: Instant::now() + COMMAND_DEADLINE,
                destination: Destination::Display {
                    reply,
                    configuration,
                    close,
                },
            }),
            Err(BrowserError::UnknownHandle | BrowserError::ClientUnavailable) if human_close => {
                self.remove_browser(app, window, &pane, handle)?;
                return finish_display(reply, Ok(BrowserCommandReply::Ack));
            }
            Err(BrowserError::UnknownHandle | BrowserError::ClientUnavailable)
                if configuration.is_some() =>
            {
                let configuration = configuration.expect("configuration checked");
                let changed =
                    chrome::update_browser_pane(&self.display, app, window, &pane, *configuration)?;
                return finish_display(
                    reply,
                    if changed {
                        Ok(BrowserCommandReply::Ack)
                    } else {
                        Err(BrowserError::UnknownHandle)
                    },
                );
            }
            Err(error) => return finish_display(reply, Err(error)),
        }
        Ok(())
    }

    pub(super) fn browser_action(
        &mut self,
        app: &mut App,
        window: WindowId,
        pane: PaneRef,
        handle: BrowserHandle,
        revision: u64,
        action: BrowserAction,
    ) -> Result<(), AppError> {
        if pane.kind != BlockKind::Browser(handle) || security_active(&self.display, app, window)? {
            return Ok(());
        }
        if action == BrowserAction::Close {
            let _ = self.browser.operate(
                app,
                window,
                &pane,
                BrowserCommand::Close {
                    revision,
                    human: true,
                },
            );
            self.browser_tasks.closing.insert(handle);
            return Ok(());
        }
        if self.browser.revision(window, &pane) != Some(revision) {
            if let BrowserAction::BeginCite { request_id, .. } = action {
                chrome::complete_browser_cite(
                    &self.display,
                    app,
                    window,
                    &pane,
                    &handle,
                    request_id,
                    Err(BrowserError::StaleElement.to_string()),
                )?;
            }
            return Ok(());
        }
        if let BrowserAction::BeginCite {
            composer,
            request_id,
        } = action
        {
            match self
                .browser
                .operate(app, window, &pane, BrowserCommand::Cite)
            {
                Ok(result) => self.browser_tasks.commands.push(PendingBrowser {
                    pane,
                    handle,
                    result,
                    deadline: Instant::now() + PICK_DEADLINE,
                    destination: Destination::Cite {
                        composer,
                        request_id,
                    },
                }),
                Err(error) => {
                    chrome::complete_browser_cite(
                        &self.display,
                        app,
                        window,
                        &pane,
                        &handle,
                        request_id,
                        Err(error.to_string()),
                    )?;
                }
            }
            return Ok(());
        }
        if action != BrowserAction::Release {
            self.browser.take_control(window, &pane);
        }
        let request = match action {
            BrowserAction::TakeControl => BrowserRequest::TakeControl { handle },
            BrowserAction::Release => BrowserRequest::Release { handle },
            BrowserAction::SetProfile(profile) => BrowserRequest::SetProfile { handle, profile },
            BrowserAction::Navigate(address) => {
                let address =
                    SensitiveCx::with("navigate to the user-entered browser address", |cx| {
                        cx.into_inner(address)
                    });
                BrowserRequest::Act {
                    handle,
                    op: BrowserOp::Navigate {
                        target: BrowserTarget::Url(address),
                    },
                }
            }
            BrowserAction::Back => BrowserRequest::Act {
                handle,
                op: BrowserOp::Back,
            },
            BrowserAction::Forward => BrowserRequest::Act {
                handle,
                op: BrowserOp::Forward,
            },
            BrowserAction::Reload => BrowserRequest::Act {
                handle,
                op: BrowserOp::Reload,
            },
            BrowserAction::Close | BrowserAction::BeginCite { .. } => {
                unreachable!("handled locally")
            }
        };
        if !self.enqueue(UserAction::Browser(request)) {
            chrome::show_notice(
                &self.display,
                app,
                window,
                Some(WindowError::WindowUnavailable.to_string()),
            )?;
        }
        Ok(())
    }

    pub(super) fn poll_browser_tasks(
        &mut self,
        app: &mut App,
        window: WindowId,
    ) -> Result<(), AppError> {
        for (pane, handle, presentation) in self.browser.take_presentations(window) {
            chrome::update_browser_presentation(
                &self.display,
                app,
                window,
                &pane,
                &handle,
                presentation,
            )?;
        }
        for (_, handle) in self.browser.take_takeovers(window) {
            self.browser_tasks.takeovers.insert(handle);
        }

        let current: BTreeSet<_> = chrome::mounted_browsers(&self.display, app, window)?
            .into_iter()
            .map(|(_, handle)| handle)
            .collect();
        self.browser_tasks
            .closing
            .extend(self.browser_tasks.known.difference(&current).copied());
        self.browser_tasks.known = current;
        let closing = std::mem::take(&mut self.browser_tasks.closing);
        for handle in closing {
            self.browser_tasks.takeovers.remove(&handle);
            if !self.enqueue(UserAction::Browser(BrowserRequest::Close { handle })) {
                self.browser_tasks.closing.insert(handle);
            }
        }
        let takeovers = std::mem::take(&mut self.browser_tasks.takeovers);
        for handle in takeovers {
            if self.browser_tasks.known.contains(&handle)
                && !self.enqueue(UserAction::Browser(BrowserRequest::TakeControl { handle }))
            {
                self.browser_tasks.takeovers.insert(handle);
            }
        }

        let protected = security_active(&self.display, app, window)?;
        for mut pending in std::mem::take(&mut self.browser_tasks.commands) {
            let protected = protected
                && !matches!(
                    pending.destination,
                    Destination::Display { close: true, .. }
                );
            let result = match pending.result.try_recv() {
                Ok(result) if !protected => result,
                Err(oneshot::error::TryRecvError::Empty)
                    if !protected && Instant::now() < pending.deadline =>
                {
                    self.browser_tasks.commands.push(pending);
                    continue;
                }
                _ if protected => Err(BrowserError::HumanControlled),
                _ => Err(BrowserError::ClientUnavailable),
            };
            let PendingBrowser {
                pane,
                handle,
                destination,
                ..
            } = pending;
            match destination {
                Destination::Display {
                    reply,
                    configuration,
                    close,
                } => {
                    if reply.is_closed() {
                        continue;
                    }
                    let result = match (result, configuration) {
                        (Ok(BrowserCommandReply::Ack), None) if close => {
                            self.remove_browser(app, window, &pane, handle)?;
                            Ok(BrowserCommandReply::Ack)
                        }
                        (Ok(BrowserCommandReply::Ack), Some(configuration)) => {
                            if chrome::update_browser_pane(
                                &self.display,
                                app,
                                window,
                                &pane,
                                *configuration,
                            )? {
                                Ok(BrowserCommandReply::Ack)
                            } else {
                                Err(BrowserError::StaleElement)
                            }
                        }
                        (result, _) => result,
                    };
                    finish_display(reply, result)?;
                }
                Destination::Cite {
                    composer,
                    request_id,
                } => {
                    let error = match result {
                        Ok(BrowserCommandReply::Cited(citation)) => {
                            if self.enqueue(UserAction::BrowserCite {
                                pane: pane.clone(),
                                handle,
                                target: composer,
                                request_id,
                                citation,
                            }) {
                                continue;
                            }
                            WindowError::WindowUnavailable.to_string()
                        }
                        Ok(_) => BrowserError::StaleElement.to_string(),
                        Err(error) => error.to_string(),
                    };
                    chrome::complete_browser_cite(
                        &self.display,
                        app,
                        window,
                        &pane,
                        &handle,
                        request_id,
                        Err(error),
                    )?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn clear_browsers(
        &mut self,
        app: &mut App,
        window: WindowId,
    ) -> Result<(), AppError> {
        for (pane, handle) in chrome::mounted_browsers(&self.display, app, window)? {
            if let Some(revision) = self.browser.revision(window, &pane) {
                let _ = self.browser.operate(
                    app,
                    window,
                    &pane,
                    BrowserCommand::Close {
                        revision,
                        human: true,
                    },
                );
            }
            self.remove_browser(app, window, &pane, handle)?;
        }
        self.browser_tasks = BrowserTasks::default();
        Ok(())
    }

    fn remove_browser(
        &mut self,
        app: &mut App,
        window: WindowId,
        pane: &PaneRef,
        handle: BrowserHandle,
    ) -> Result<(), AppError> {
        chrome::remove_browser_pane(&self.display, app, window, pane, &handle)?;
        self.browser_tasks.known.remove(&handle);
        self.browser_tasks.closing.remove(&handle);
        self.browser_tasks.takeovers.remove(&handle);
        Ok(())
    }
}

fn finish_display(reply: Reply, result: BrowserCommandResult) -> Result<(), AppError> {
    let _ = reply.send(Ok(PreparedReply::Wire(Box::new(WindowReply::Browser(
        result,
    )))));
    Ok(())
}
