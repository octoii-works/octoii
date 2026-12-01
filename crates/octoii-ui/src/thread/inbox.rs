use std::sync::Arc;

use octara::prelude::*;
use octoii_client::{DeviceId, reactive::PendingInboxMessage};

use super::message;
use crate::{App, bridge, bridge::SharedThread};

#[derive(Clone)]
pub(super) struct HostInbox {
    pub host: String,
    pub sender: DeviceId,
    pub messages: Arc<Vec<PendingInboxMessage>>,
}

impl PartialEq for HostInbox {
    fn eq(&self, other: &Self) -> bool {
        self.host == other.host
            && self.sender == other.sender
            && Arc::ptr_eq(&self.messages, &other.messages)
    }
}

impl HostInbox {
    pub fn read(
        r: &mut ReadCx<'_>,
        app: App,
        thread: &str,
        projection: ReadSignal<SharedThread>,
    ) -> Option<Self> {
        if !app.remote_workspace_has_no_path(r, thread) {
            return None;
        }
        let workspace = app.data.workspace(r, thread)?;
        let sender = app.local_device(r);
        let messages = r.with(projection, |projection| {
            Some(projection.0.as_ref()?.pending_inbox_messages.clone())
        })?;
        if messages.is_empty() {
            return None;
        }
        let host = bridge::host_name(r, app, &workspace);
        Some(Self {
            host,
            sender,
            messages,
        })
    }

    pub fn own_messages(&self) -> impl Iterator<Item = &PendingInboxMessage> {
        self.messages
            .iter()
            .filter(|item| item.message.sender_device == self.sender)
    }

    pub fn render(&self, b: &mut BuildCx<'_>, app: App) -> Vec<El> {
        let status = format!("Waiting for {}", self.host);
        self.own_messages()
            .map(|item| message::inbox(b, app, &item.message.parts, &status))
            .collect()
    }
}
