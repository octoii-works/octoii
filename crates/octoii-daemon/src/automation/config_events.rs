//! The read projection of the last acknowledged configuration publication.

use std::{cell::RefCell, rc::Rc};

use octoii_protocol::config::{ConfigDiagnostic, ConfigEvent, ConfigSnapshot};
use tokio::sync::broadcast;

#[derive(Clone)]
pub(crate) struct ConfigEvents(Rc<Published>);

struct Published {
    snapshot: RefCell<ConfigSnapshot>,
    events: broadcast::Sender<ConfigEvent>,
}

impl ConfigEvents {
    pub(crate) fn new(snapshot: ConfigSnapshot) -> Self {
        Self(Rc::new(Published {
            snapshot: RefCell::new(snapshot),
            events: broadcast::channel(16).0,
        }))
    }

    pub(crate) fn snapshot(&self) -> ConfigSnapshot {
        self.0.snapshot.borrow().clone()
    }

    pub(crate) fn subscribe(&self) -> (ConfigSnapshot, broadcast::Receiver<ConfigEvent>) {
        (self.snapshot(), self.0.events.subscribe())
    }

    pub(crate) fn publish(&self, snapshot: ConfigSnapshot) {
        if *self.0.snapshot.borrow() == snapshot {
            return;
        }
        self.0.snapshot.replace(snapshot.clone());
        let _ = self.0.events.send(ConfigEvent::Snapshot(snapshot));
    }

    pub(crate) fn diagnostic(&self, diagnostic: ConfigDiagnostic) {
        let _ = self.0.events.send(ConfigEvent::Diagnostic(diagnostic));
    }
}
