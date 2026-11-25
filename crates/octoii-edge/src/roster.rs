use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ed25519_dalek::VerifyingKey;
use siphon_store::{
    AuthError, AuthVerifier, DeviceRoster, Permission, PersonalVerifier, ScopeId, SignedRefHead,
    StoreError, VerifiedActor,
};

use crate::{EdgeError, Result};

/// Durable, public membership for a standalone hub.
pub struct HubRosterVerifier {
    authority: VerifyingKey,
    directory: PathBuf,
    state: Mutex<RosterState>,
}

struct RosterState {
    verifier: PersonalVerifier,
    revisions: BTreeMap<ScopeId, u64>,
}

impl HubRosterVerifier {
    pub fn open(
        directory: impl AsRef<Path>,
        authority: VerifyingKey,
        bootstrap: impl IntoIterator<Item = DeviceRoster>,
    ) -> Result<Self> {
        let directory = directory.as_ref().to_path_buf();
        fs::create_dir_all(&directory)?;
        let mut verifier = PersonalVerifier::new(authority);
        let mut revisions = BTreeMap::new();
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path
                .extension()
                .is_none_or(|extension| extension != "roster")
            {
                continue;
            }
            let roster = DeviceRoster::decode(&fs::read(&path)?)
                .map_err(|_| EdgeError::Protocol("invalid persisted roster"))?;
            if path != roster_path(&directory, roster.scope_id) {
                return Err(EdgeError::Protocol("invalid persisted roster filename"));
            }
            let (scope, revision) = (roster.scope_id, roster.revision);
            verifier.install_roster(roster).map_err(auth_error)?;
            revisions.insert(scope, revision);
        }
        let auth = Self {
            authority,
            directory,
            state: Mutex::new(RosterState {
                verifier,
                revisions,
            }),
        };
        for roster in bootstrap {
            roster.verify_signature(&authority).map_err(auth_error)?;
            let revision = auth
                .state
                .lock()
                .map_err(|_| StoreError::Poisoned)?
                .revisions
                .get(&roster.scope_id)
                .copied();
            if revision.is_none_or(|revision| roster.revision >= revision) {
                auth.install(roster)?;
            }
        }
        Ok(auth)
    }

    pub(crate) fn install(&self, roster: DeviceRoster) -> Result<()> {
        roster
            .verify_signature(&self.authority)
            .map_err(auth_error)?;
        let scope = roster.scope_id;
        let revision = roster.revision;
        let encoded = roster.encode().map_err(auth_error)?;
        let mut state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        let mut next = state.verifier.clone();
        next.install_roster(roster).map_err(auth_error)?;
        if state.revisions.get(&scope) == Some(&revision) {
            // Siphon accepts equal revisions only when the canonical roster ID matches.
            return Ok(());
        }
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        file.write_all(&encoded)?;
        file.as_file().sync_all()?;
        file.persist(roster_path(&self.directory, scope))
            .map_err(|error| error.error)?;
        state.verifier = next;
        state.revisions.insert(scope, revision);
        fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

impl AuthVerifier for HubRosterVerifier {
    fn verify_head(
        &self,
        scope: ScopeId,
        head: &SignedRefHead,
        permission: Permission,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        self.state
            .lock()
            .map_err(|_| AuthError::InvalidHead(StoreError::Poisoned))?
            .verifier
            .verify_head(scope, head, permission)
    }
}

fn roster_path(directory: &Path, scope: ScopeId) -> PathBuf {
    directory.join(format!("{}.roster", hex::encode(scope.0)))
}

fn auth_error(error: AuthError) -> EdgeError {
    match error {
        AuthError::StaleRoster => EdgeError::Conflict,
        _ => EdgeError::Unauthorized,
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use siphon_store::{MemStore, ScopeKeyMode};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{EdgeSyncClient, SyncHubHandler, serve_sync_tcp};

    #[test]
    fn persisted_roster_survives_restart_with_older_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let signer = SigningKey::from_bytes(&[51; 32]);
        let scope = ScopeId([10; 16]);
        let mut first = DeviceRoster::new(scope, 1, 0, ScopeKeyMode::Derived);
        first.sign(&signer).unwrap();
        let mut newer = DeviceRoster::new(scope, 2, 0, ScopeKeyMode::Derived);
        newer.sign(&signer).unwrap();
        let authority = signer.verifying_key();
        let initial = HubRosterVerifier::open(dir.path(), authority, [first.clone()]).unwrap();
        initial.install(newer.clone()).unwrap();
        drop(initial);
        let reopened = HubRosterVerifier::open(dir.path(), authority, [first.clone()]).unwrap();
        assert!(matches!(reopened.install(first), Err(EdgeError::Conflict)));
        reopened.install(newer).unwrap();
    }

    #[tokio::test]
    async fn roster_publication_requires_the_pinned_authority() {
        let dir = tempfile::tempdir().unwrap();
        let signer = SigningKey::from_bytes(&[53; 32]);
        let other = SigningKey::from_bytes(&[54; 32]);
        let scope = ScopeId([10; 16]);
        let auth = HubRosterVerifier::open(dir.path(), signer.verifying_key(), []).unwrap();
        let hub = SyncHubHandler::with_rosters(MemStore::new(), auth);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = EdgeSyncClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            let mut valid = DeviceRoster::new(scope, 1, 0, ScopeKeyMode::Derived);
            valid.sign(&signer).unwrap();
            client.publish_roster(&valid).await.unwrap();
            client.publish_roster(&valid).await.unwrap();
            let mut invalid = DeviceRoster::new(scope, 2, 0, ScopeKeyMode::Derived);
            invalid.sign(&other).unwrap();
            assert!(matches!(
                client.publish_roster(&invalid).await,
                Err(EdgeError::Unauthorized)
            ));
            let persisted = fs::read(roster_path(dir.path(), scope)).unwrap();
            assert_eq!(DeviceRoster::decode(&persisted).unwrap(), valid);
        };
        tokio::select! {
            result = serve_sync_tcp(listener, &hub) => panic!("server stopped: {result:?}"),
            _ = exercise => {},
        }
    }
}
