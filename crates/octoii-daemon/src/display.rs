//! Authentication, lifetime and command routing for the connected display.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use octoii_protocol::window::{WindowCommand, WindowError, WindowReply, WindowStatus};
use octoii_runtime::HostClock;
use subtle::ConstantTimeEq;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

pub(crate) const DEADLINE: Duration = Duration::from_secs(4);
const TICKET_TTL_MS: u64 = 12_000;
const DISPLAY_REQUESTS: usize = 16;

type Result<T> = std::result::Result<T, WindowError>;

#[derive(Clone)]
pub(crate) struct DisplayPort {
    clock: HostClock,
    registry: Arc<Mutex<Registry>>,
}

#[derive(Default)]
struct Registry {
    ticket: Option<Ticket>,
    peer: Option<Peer>,
}

struct Ticket {
    key: [u8; 32],
    expires: u64,
}

struct Peer {
    token: [u8; 32],
    requests: mpsc::Sender<DisplayCall>,
    active: watch::Sender<()>,
    follow: Option<bool>,
}

impl Peer {
    fn matches(&self, token: &[u8; 32]) -> bool {
        bool::from(self.token.ct_eq(token))
    }
}

pub(crate) struct DisplayCall {
    pub(crate) command: WindowCommand,
    pub(crate) result: oneshot::Sender<Result<WindowReply>>,
}

pub(crate) struct DisplayConnection {
    port: DisplayPort,
    token: [u8; 32],
    pub(crate) calls: mpsc::Receiver<DisplayCall>,
}

impl DisplayConnection {
    pub(crate) fn token(&self) -> [u8; 32] {
        self.token
    }

    pub(crate) fn record_reply(&self, reply: &Result<WindowReply>, follow_change: Option<bool>) {
        let mut registry = self.port.lock();
        let Some(peer) = registry
            .peer
            .as_mut()
            .filter(|peer| peer.matches(&self.token))
        else {
            return;
        };
        match reply {
            Ok(WindowReply::Status(status)) if peer.follow.is_none() => {
                peer.follow = Some(status.follow);
            }
            Ok(WindowReply::Ack) if follow_change.is_some() => peer.follow = follow_change,
            _ => {}
        }
    }
}

impl Drop for DisplayConnection {
    fn drop(&mut self) {
        self.port.disconnect(&self.token);
    }
}

impl DisplayPort {
    pub(crate) fn new(clock: HostClock) -> Self {
        Self {
            clock,
            registry: Arc::new(Mutex::new(Registry::default())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().expect("display registry lock")
    }

    pub(crate) fn issue(&self) -> Result<[u8; 32]> {
        let key = rand::random();
        let mut registry = self.lock();
        if registry.peer.is_some() {
            return Err(WindowError::WindowOccupied);
        }
        registry.ticket = Some(Ticket {
            key,
            expires: self.clock.now_ms().saturating_add(TICKET_TTL_MS),
        });
        Ok(key)
    }

    pub(crate) fn register(&self, key: &[u8; 32]) -> Result<DisplayConnection> {
        let (requests, calls) = mpsc::channel(DISPLAY_REQUESTS);
        let (active, _) = watch::channel(());
        let token = rand::random();
        let mut registry = self.lock();
        if registry.peer.is_some() {
            return Err(WindowError::WindowOccupied);
        }
        let now = self.clock.now_ms();
        if !registry
            .ticket
            .as_ref()
            .is_some_and(|ticket| now < ticket.expires && bool::from(ticket.key.ct_eq(key)))
        {
            return Err(WindowError::Unauthorized);
        }
        registry.ticket.take();
        registry.peer = Some(Peer {
            token,
            requests,
            active,
            follow: None,
        });
        Ok(DisplayConnection {
            port: self.clone(),
            token,
            calls,
        })
    }

    fn disconnect(&self, token: &[u8; 32]) {
        let removed = {
            let mut registry = self.lock();
            if registry
                .peer
                .as_ref()
                .is_some_and(|peer| peer.matches(token))
            {
                registry.peer.take()
            } else {
                None
            }
        };
        // Dropping the peer wakes its lifetime watchers outside the registry lock.
        drop(removed);
    }

    pub(crate) fn validate(&self, token: &[u8; 32]) -> bool {
        self.lock()
            .peer
            .as_ref()
            .is_some_and(|peer| peer.matches(token))
    }

    pub(crate) fn current_viewer(&self) -> Option<([u8; 32], watch::Receiver<()>)> {
        self.lock()
            .peer
            .as_ref()
            .map(|peer| (peer.token, peer.active.subscribe()))
    }

    pub(crate) fn viewer_lifetime(&self, token: &[u8; 32]) -> Option<watch::Receiver<()>> {
        self.lock()
            .peer
            .as_ref()
            .filter(|peer| peer.matches(token))
            .map(|peer| peer.active.subscribe())
    }

    pub(crate) fn follow_snapshot(
        &self,
        expected: Option<&[u8; 32]>,
    ) -> Option<([u8; 32], Option<bool>)> {
        self.lock()
            .peer
            .as_ref()
            .filter(|peer| expected.is_none_or(|token| peer.matches(token)))
            .map(|peer| (peer.token, peer.follow))
    }

    pub(crate) fn set_follow(&self, token: &[u8; 32], enabled: bool) -> Result<()> {
        let mut registry = self.lock();
        let peer = registry
            .peer
            .as_mut()
            .filter(|peer| peer.matches(token))
            .ok_or(WindowError::Unauthorized)?;
        peer.follow = Some(enabled);
        Ok(())
    }

    pub(crate) fn follows(&self, token: &[u8; 32]) -> bool {
        self.lock()
            .peer
            .as_ref()
            .is_some_and(|peer| peer.matches(token) && peer.follow == Some(true))
    }

    pub(crate) async fn request(
        &self,
        token: Option<&[u8; 32]>,
        command: WindowCommand,
    ) -> Result<WindowReply> {
        let requests = self
            .lock()
            .peer
            .as_ref()
            .filter(|peer| token.is_none_or(|token| peer.matches(token)))
            .map(|peer| peer.requests.clone())
            .ok_or(WindowError::WindowUnavailable)?;
        let (result, reply) = oneshot::channel();
        requests
            .try_send(DisplayCall { command, result })
            .map_err(|_| WindowError::WindowUnavailable)?;
        let reply = timeout(DEADLINE, reply)
            .await
            .map_err(|_| WindowError::WindowUnavailable)?
            .map_err(|_| WindowError::WindowUnavailable)?;
        if token.is_some_and(|token| !self.validate(token)) {
            return Err(WindowError::WindowUnavailable);
        }
        reply
    }

    pub(crate) async fn status(&self, token: Option<&[u8; 32]>) -> Result<WindowStatus> {
        match self.request(token, WindowCommand::Status).await? {
            WindowReply::Status(status) => Ok(*status),
            _ => Err(WindowError::WindowUnavailable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn display_tickets_expire_at_the_deadline_and_are_consumed_once() {
        let port = DisplayPort::new(HostClock::new());
        let old = port.issue().unwrap();
        let key = port.issue().unwrap();
        assert!(matches!(
            port.register(&old),
            Err(WindowError::Unauthorized)
        ));
        tokio::time::advance(Duration::from_millis(TICKET_TTL_MS - 1)).await;
        let connection = port.register(&key).unwrap();
        assert_eq!(port.issue(), Err(WindowError::WindowOccupied));
        assert!(matches!(
            port.register(&key),
            Err(WindowError::WindowOccupied)
        ));
        drop(connection);
        assert!(matches!(
            port.register(&key),
            Err(WindowError::Unauthorized)
        ));

        let key = port.issue().unwrap();
        tokio::time::advance(Duration::from_millis(TICKET_TTL_MS)).await;
        assert!(matches!(
            port.register(&key),
            Err(WindowError::Unauthorized)
        ));
    }

    #[test]
    fn stale_follow_and_cleanup_leave_the_replacement_connection_intact() {
        let port = DisplayPort::new(HostClock::new());
        let old = port.register(&port.issue().unwrap()).unwrap();
        let token = old.token();
        let active = port.viewer_lifetime(&token).unwrap();
        port.set_follow(&token, true).unwrap();
        assert!(port.follows(&token));

        port.disconnect(&token);
        assert!(active.has_changed().is_err());
        let replacement = port.register(&port.issue().unwrap()).unwrap();
        let current = replacement.token();
        let active = port.viewer_lifetime(&current).unwrap();
        assert_eq!(
            port.set_follow(&token, true),
            Err(WindowError::Unauthorized)
        );
        old.record_reply(&Ok(WindowReply::Ack), Some(true));
        drop(old);
        assert_eq!(port.follow_snapshot(None), Some((current, None)));
        assert_eq!(port.follow_snapshot(Some(&token)), None);
        assert!(active.has_changed().is_ok());
        assert!(!port.validate(&token));
    }

    #[tokio::test]
    async fn a_reply_from_a_disconnected_display_cannot_complete_a_bound_request() {
        let port = DisplayPort::new(HostClock::new());
        let mut old = port.register(&port.issue().unwrap()).unwrap();
        let token = old.token();
        let exchange = port.request(Some(&token), WindowCommand::Status);
        let replace = async {
            let call = old.calls.recv().await.unwrap();
            port.disconnect(&token);
            let replacement = port.register(&port.issue().unwrap()).unwrap();
            call.result.send(Ok(WindowReply::Ack)).unwrap();
            replacement
        };
        let (reply, replacement) = tokio::join!(exchange, replace);
        assert!(matches!(reply, Err(WindowError::WindowUnavailable)));
        drop(old);
        assert!(port.validate(&replacement.token()));
    }
}
