//! Exact process credential activation and replay fences.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use octoii_core::{GateError, ProcClaims, ProcInstance};
use tokio::sync::watch;

use crate::{error::DaemonError, store::ProcCredentialRecord};

use super::Result;

pub(crate) const MAX_PENDING_WAITERS: usize = 16;

#[derive(Clone, Default)]
pub(crate) struct Bearers(Arc<Mutex<Table>>);

#[derive(Default)]
struct Table {
    active: BTreeMap<[u8; 32], ProcClaims>,
    pending: BTreeMap<[u8; 32], PendingBearer>,
}

pub(crate) struct BearerActivation {
    pub(crate) claims: ProcClaims,
    pub(crate) deadline_ms: u64,
}

struct PendingBearer {
    activation: Arc<BearerActivation>,
    ready: watch::Sender<()>,
}

pub(crate) enum Lookup {
    Active(ProcClaims),
    Pending(Arc<BearerActivation>, watch::Receiver<()>),
}

/// Dropping an interrupted launch removes only its exact pending slot.
pub(crate) struct PendingBearerRegistration {
    registry: Bearers,
    pub(crate) digest: [u8; 32],
    pub(crate) activation: Arc<BearerActivation>,
}

impl Drop for PendingBearerRegistration {
    fn drop(&mut self) {
        self.registry.cancel(self);
    }
}

impl Bearers {
    pub(super) fn register(
        &self,
        credential: &ProcCredentialRecord,
        deadline_ms: u64,
    ) -> Result<PendingBearerRegistration> {
        let mut table = self.0.lock().expect("credential table");
        if table.active.contains_key(&credential.digest)
            || table.pending.contains_key(&credential.digest)
            || table
                .pending
                .values()
                .any(|pending| pending.activation.claims.instance == credential.claims.instance)
        {
            return Err(GateError::AlreadyExists.into());
        }
        let activation = Arc::new(BearerActivation {
            claims: credential.claims.clone(),
            deadline_ms,
        });
        table.pending.insert(
            credential.digest,
            PendingBearer {
                activation: activation.clone(),
                ready: watch::channel(()).0,
            },
        );
        Ok(PendingBearerRegistration {
            registry: self.clone(),
            digest: credential.digest,
            activation,
        })
    }

    pub(crate) fn lookup(&self, digest: &[u8; 32], now: u64) -> Result<Lookup> {
        let mut table = self.0.lock().expect("credential table");
        if let Some(claims) = table.active.get(digest) {
            return Ok(Lookup::Active(claims.clone()));
        }
        let pending = table.pending.get(digest).ok_or(DaemonError::Unauthorized)?;
        if pending.activation.deadline_ms <= now {
            table.pending.remove(digest);
            return Err(GateError::Expired.into());
        }
        if pending.ready.receiver_count() >= MAX_PENDING_WAITERS {
            return Err(GateError::InvalidRequest(
                "too many requests waiting for this process credential to activate".into(),
            )
            .into());
        }
        Ok(Lookup::Pending(
            pending.activation.clone(),
            pending.ready.subscribe(),
        ))
    }

    pub(super) fn activate(
        &self,
        registration: &PendingBearerRegistration,
        now: u64,
    ) -> Result<()> {
        let mut table = self.0.lock().expect("credential table");
        let pending = table.take(registration).ok_or(GateError::StaleInstance)?;
        if registration.activation.deadline_ms <= now {
            return Err(GateError::Expired.into());
        }
        table
            .active
            .insert(registration.digest, registration.activation.claims.clone());
        pending.ready.send_replace(());
        Ok(())
    }

    pub(super) fn cancel(&self, registration: &PendingBearerRegistration) {
        self.0.lock().expect("credential table").take(registration);
    }

    pub(super) fn cancel_instance(&self, instance: ProcInstance) {
        self.0
            .lock()
            .expect("credential table")
            .pending
            .retain(|_, pending| pending.activation.claims.instance != instance);
    }

    pub(super) fn expire(&self, now: u64) {
        self.0
            .lock()
            .expect("credential table")
            .pending
            .retain(|_, pending| pending.activation.deadline_ms > now);
    }

    pub(crate) fn insert(&self, digest: [u8; 32], claims: ProcClaims) {
        self.0
            .lock()
            .expect("credential table")
            .active
            .insert(digest, claims);
    }

    pub(super) fn get(&self, digest: &[u8; 32]) -> Option<ProcClaims> {
        self.0
            .lock()
            .expect("credential table")
            .active
            .get(digest)
            .cloned()
    }

    pub(super) fn retain(&self, mut keep: impl FnMut(&[u8; 32], &mut ProcClaims) -> bool) {
        self.0
            .lock()
            .expect("credential table")
            .active
            .retain(|digest, claims| keep(digest, claims));
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, digest: &[u8; 32]) -> bool {
        self.0
            .lock()
            .expect("credential table")
            .active
            .contains_key(digest)
    }

    #[cfg(test)]
    pub(crate) fn pending_waiters(&self, digest: &[u8; 32]) -> Option<usize> {
        self.0
            .lock()
            .expect("credential table")
            .pending
            .get(digest)
            .map(|pending| pending.ready.receiver_count())
    }

    #[cfg(test)]
    pub(crate) fn pending_key(&self) -> Option<[u8; 32]> {
        self.0
            .lock()
            .expect("credential table")
            .pending
            .keys()
            .next()
            .copied()
    }
}

impl Table {
    fn take(&mut self, registration: &PendingBearerRegistration) -> Option<PendingBearer> {
        let pending = self.pending.get(&registration.digest)?;
        if !Arc::ptr_eq(&pending.activation, &registration.activation) {
            return None;
        }
        self.pending.remove(&registration.digest)
    }
}
