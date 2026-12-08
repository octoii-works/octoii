//! Recoverable local authority roster rotations for native Hub volumes.

use crate::error::DaemonError;
use octoii_runtime::{ProcVolumeCredentials, profile::RosterRotation};
use {octoii_core::HostId, octoii_protocol::peer::RosterRevocationReport};

use super::*;

const JOURNAL: &str = "pending-hub-rosters.json";
const JOURNAL_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Scope {
    Catalog,
    Memory,
    Session(SessionId),
}

impl Scope {
    fn scoped(self) -> ScopedVolume {
        match self {
            Self::Catalog => ScopedVolume::Catalog,
            Self::Memory => ScopedVolume::Memory,
            Self::Session(session) => ScopedVolume::Session(session.0),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    scope: Scope,
    rotation: RosterRotation,
}

impl StateStore {
    pub(crate) async fn revoke_host_rosters(
        &mut self,
        host: HostId,
    ) -> Result<RosterRevocationReport> {
        // Resolve earlier ambiguous Hub publications before preparing another
        // successor. Two partially applied rotations cannot share a predecessor.
        self.try_pending_rosters().await?;
        let mut report = RosterRevocationReport {
            foreign: self
                .exec_replicas
                .iter()
                .flat_map(|replicas| replicas.session_ids())
                .count()
                .try_into()
                .unwrap_or(u32::MAX),
            ..RosterRevocationReport::default()
        };
        let mut journal = Vec::new();
        for scope in [Scope::Catalog, Scope::Memory].into_iter().chain(
            self.load_session_index()
                .await?
                .into_iter()
                .map(Scope::Session),
        ) {
            let volume = scope.scoped().volume();
            let id = self.volumes.volume_id(volume);
            let Some(rotation) = self
                .enrollment
                .prepare_revoke(id.0, host)
                .map_err(host_error)?
            else {
                continue;
            };
            if (self.hub_route)(id).map_err(host_error)?.is_some() {
                journal.push(Pending { scope, rotation });
            } else {
                report.local_only += 1;
            }
        }
        if journal.is_empty() {
            return Ok(report);
        }
        self.write_roster_journal(&journal)?;
        let (remaining, _) = self.apply_roster_journal(journal, &mut report).await;
        self.write_roster_journal(&remaining)?;
        report.pending = remaining.len().try_into().unwrap_or(u32::MAX);
        Ok(report)
    }

    pub(super) async fn recover_pending_rosters(&mut self) -> Result<()> {
        let deadline = self.clock.now_ms().saturating_add(LEASE_MS + 5_000);
        loop {
            match self.try_pending_rosters().await {
                Err(DaemonError::Store(StoreError::EpochFenced(FenceState::Held { .. })))
                    if self.clock.now_ms() < deadline =>
                {
                    let retry = self.clock.now_ms().saturating_add(250).min(deadline);
                    self.clock.sleep_until(retry).await;
                }
                result => return result,
            }
        }
    }

    pub(crate) async fn retry_pending_rosters(&mut self, now_ms: u64) {
        if now_ms < self.roster_retry_ms {
            return;
        }
        self.roster_retry_ms = now_ms.saturating_add(1_000);
        if let Err(error) = self.try_pending_rosters().await {
            tracing::debug!(%error, "Hub roster rotation remains pending");
        }
    }

    pub(crate) fn pending_catalog_revoke(&self, host: HostId) -> Result<bool> {
        let id = self.volumes.volume_id(Volume::Catalog);
        for entry in self.read_roster_journal()? {
            if matches!(entry.scope, Scope::Catalog)
                && entry.rotation.volume == id.0
                && entry.rotation.revoked == host
            {
                self.enrollment
                    .verify_pending(&entry.rotation)
                    .map_err(host_error)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_roster_journal(&self) -> Result<Vec<Pending>> {
        files::read(&self.private.join(JOURNAL), JOURNAL_LIMIT)
            .map_err(host_error)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(host_error))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    async fn try_pending_rosters(&mut self) -> Result<()> {
        let journal = self.read_roster_journal()?;
        if journal.is_empty() {
            return Ok(());
        }
        let (remaining, error) = self
            .apply_roster_journal(journal, &mut RosterRevocationReport::default())
            .await;
        self.write_roster_journal(&remaining)?;
        error.map_or(Ok(()), Err)
    }

    async fn apply_roster_journal(
        &mut self,
        journal: Vec<Pending>,
        report: &mut RosterRevocationReport,
    ) -> (Vec<Pending>, Option<DaemonError>) {
        let mut remaining = Vec::new();
        let mut failure = None;
        for pending in journal {
            match self.finish_roster_rotation(&pending).await {
                Ok(()) => {
                    report.rotated += 1;
                    report.envelopes_pending = report.envelopes_pending.saturating_add(
                        pending
                            .rotation
                            .other_envelopes()
                            .try_into()
                            .unwrap_or(u32::MAX),
                    );
                }
                Err(error) => {
                    tracing::debug!(%error, "could not finish the pending Hub roster rotation");
                    failure.get_or_insert(error);
                    remaining.push(pending);
                }
            }
        }
        (remaining, failure)
    }

    fn write_roster_journal(&self, entries: &[Pending]) -> Result<()> {
        let path = self.private.join(JOURNAL);
        if entries.is_empty() {
            match std::fs::remove_file(path) {
                Ok(()) => std::fs::File::open(&self.private)
                    .and_then(|directory| directory.sync_all())
                    .map_err(host_error),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(host_error(error)),
            }
        } else {
            let bytes = serde_json::to_vec(entries).map_err(host_error)?;
            if bytes.len() > JOURNAL_LIMIT {
                return Err(host_error(
                    "pending roster journal exceeds its durable limit",
                ));
            }
            files::publish(&path, &bytes).map_err(host_error)
        }
    }

    async fn finish_roster_rotation(&mut self, pending: &Pending) -> Result<()> {
        let scoped = pending.scope.scoped();
        let volume = scoped.volume();
        let id = self.volumes.volume_id(volume);
        let rotation = &pending.rotation;
        if rotation.volume != id.0 {
            return Err(invalid_store(
                "pending roster rotation is in the wrong volume",
            ));
        }
        let successor = self
            .enrollment
            .successor_credentials(rotation)
            .map_err(host_error)?;
        let current = self.enrollment.credentials(id.0).map_err(host_error)?;
        let spec = volume.spec(StoreHostId(successor.authority));
        let route = || {
            (self.hub_route)(id).map_err(host_error)?.ok_or_else(|| {
                host_error("pending roster rotation needs its authoritative Hub route")
            })
        };
        let backend = self.volumes.substrate_mut();
        let mut publication_error = None;
        if current.trusted_roster != successor.trusted_roster {
            if !backend.is_enrolled(id) {
                // A process restart may have left only the predecessor
                // enrollment on disk. Bind it without refreshing its old tip.
                if let Err(error) = backend.enroll_hub_writer(
                    spec.clone(),
                    access(&current, &spec),
                    &current.signer,
                    route()?,
                ) {
                    publication_error = Some(error);
                }
            }
            if backend.is_enrolled(id)
                && let Err(error) = backend.publish_hub_roster(id, &rotation.successor).await
            {
                publication_error = Some(error);
            }
        }
        // Hub requests authorize an exact roster hash and epoch. A successful
        // refresh with successor credentials therefore proves that the pending
        // tip was published, including when the original acknowledgement was lost.
        if let Err(error) = backend
            .replace_verified_hub_writer(
                spec.clone(),
                access(&successor, &spec),
                &successor.signer,
                route()?,
                LEASE_MS,
            )
            .await
        {
            if let Some(publish) = publication_error {
                tracing::debug!(%publish, "pending roster publication was not acknowledged");
            }
            return Err(error.into());
        }
        self.enrollment
            .complete_rotation(rotation)
            .map_err(host_error)?;
        let delegation = (self.issue_desktop_read)(&successor).map_err(host_error)?;
        let bytes = encode_record(&delegation)?;
        files::publish(&self.read_grants.join(scoped.record()), &bytes).map_err(host_error)?;
        match scoped {
            ScopedVolume::Session(session) => {
                self.hub_approvers.insert(
                    SessionId(session),
                    successor.inbox_signers().map_err(host_error)?,
                );
            }
            ScopedVolume::Catalog => self.remove_host_contact(rotation.revoked).await?,
            ScopedVolume::Memory => {}
        }
        Ok(())
    }
}

fn access<'a>(
    grant: &'a ProcVolumeCredentials,
    spec: &octoii_storage::VolumeSpec,
) -> VolumeReadAccess<'a> {
    VolumeReadAccess {
        volume: spec.id,
        authority: grant.authority,
        trusted_roster: grant.trusted_roster,
        device: grant.device,
        recipient_seed: &grant.recipient_seed,
        rosters: &grant.rosters,
        envelopes: &grant.envelopes,
        strict: spec.privacy == VolumePrivacy::Strict,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::test_hub::{Loopback, profile_pair, serve_hub};
    use ed25519_dalek::SigningKey;
    use octoii_core::WorkspaceId;
    use octoii_e2ee::{
        DeviceRoster, KeyEnvelope, KeyError, Permission, RosterDevice, ScopeId, ScopeKey,
        ScopeKeyMode, XWingSecretKey,
    };

    #[tokio::test]
    #[ignore = "requires OCTOII_SIPHON_LOCK and SIPHON_HUB_TEST_BINARY"]
    async fn interrupted_hub_roster_revoke_recovers_exact_successor() {
        let root = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(&root.path().join("owner"))
            .await
            .unwrap();
        let private = profile.directory().join(PROFILE_DIR);
        files::private_directory(&private).unwrap();
        let session = SessionId([72; 16]);
        let authority = StoreHostId(profile.authority_id().to_ed25519_bytes());
        let volume = Volume::Session(session.0);
        let id = volume.id(authority);
        let scope = ScopeId(id.0);
        let owner = profile.device_id();
        let revoked = crate::test_profile::init(&root.path().join("revoked"))
            .await
            .unwrap();
        let survivor = crate::test_profile::init(&root.path().join("survivor"))
            .await
            .unwrap();
        let [seed, _] = profile_pair(&profile);
        let signing = SigningKey::from_bytes(&seed);
        let mut genesis = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
        let members = [
            (
                &profile,
                [
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                    Permission::Admin,
                ]
                .into(),
            ),
            (
                &revoked,
                [
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                ]
                .into(),
            ),
            (&survivor, [Permission::Read].into()),
        ];
        let mut envelopes = Vec::new();
        for (member, permissions) in members {
            let agreement_key = member.agreement_key();
            let envelope = KeyEnvelope::seal(
                scope,
                0,
                &ScopeKey([73; 32]),
                &agreement_key,
                &signing,
                &mut rand::rngs::OsRng,
            )
            .unwrap();
            envelopes.push(hex::encode(envelope.encode()));
            genesis.devices.insert(
                member.device_id(),
                RosterDevice {
                    agreement_key,
                    permissions,
                },
            );
        }
        genesis.sign(&signing).unwrap();
        let wire = genesis.encode().unwrap();
        let membership = serde_json::json!({
            "authority": hex::encode(authority.0),
            "scopes": [{ "rosters": [hex::encode(&wire)], "envelopes": envelopes }],
        });
        files::publish(
            &private.join("membership.json"),
            &serde_json::to_vec(&membership).unwrap(),
        )
        .unwrap();

        let hub_dir = root.path().join("hub");
        std::fs::create_dir(&hub_dir).unwrap();
        let bootstrap = hub_dir.join("bootstrap.roster");
        std::fs::write(&bootstrap, &wire).unwrap();
        let (_hub, address) = serve_hub(&hub_dir, authority, &bootstrap).await;
        let route = move |volume| {
            if volume == id {
                Ok(Some(HubTransport(Box::new(Loopback::connect(
                    address, None,
                )?))))
            } else {
                Ok(None)
            }
        };
        let mut store = StateStore::open_with_hub_route(&profile, Box::new(route))
            .await
            .unwrap();
        store
            .enroll(ScopedVolume::Session(session.0))
            .await
            .unwrap();
        let original = SessionRecord {
            id: session,
            workspace: WorkspaceId([74; 16]),
            title: "Committed before revocation".into(),
            created_ms: profile.clock().now_ms(),
        };
        let lease = store.volumes.acquire_lease(volume, 3_000).await.unwrap();
        let from = store.volumes.open_view(volume).await.unwrap();
        let head = store
            .volumes
            .commit(
                volume,
                &lease,
                Some(from.cursor()),
                vec![put_typed(StoreKey::Meta.encode(), records::SESSION, &original).unwrap()],
            )
            .await
            .unwrap();
        drop(from);
        store
            .commit(
                Volume::Catalog,
                vec![
                    put_typed(
                        Bytes::from_static(CATALOG_SESSION_INDEX),
                        records::CATALOG_SESSION_INDEX,
                        &vec![session],
                    )
                    .unwrap(),
                ],
            )
            .await
            .unwrap();
        let before = store.enrollment.credentials(id.0).unwrap();
        let pending = Pending {
            scope: Scope::Session(session),
            rotation: store
                .enrollment
                .prepare_revoke(id.0, revoked.host_id())
                .unwrap()
                .unwrap(),
        };
        assert_eq!(pending.rotation.other_envelopes(), 1);
        store
            .write_roster_journal(std::slice::from_ref(&pending))
            .unwrap();
        assert!(!store.pending_catalog_revoke(revoked.host_id()).unwrap());
        store
            .volumes
            .substrate_mut()
            .publish_hub_roster(id, &pending.rotation.successor)
            .await
            .unwrap();
        assert!(store.volumes.substrate_mut().refresh_hub(id).await.is_err());
        assert_eq!(
            store.enrollment.credentials(id.0).unwrap().trusted_roster,
            before.trusted_roster
        );
        // Simulate losing the process after Hub publication and before any local update.
        drop(store);

        let store = StateStore::open_with_hub_route(&profile, Box::new(route))
            .await
            .unwrap();
        assert!(!private.join(JOURNAL).exists());
        assert_eq!(store.load_sessions().await.unwrap(), [original]);
        let after = store.enrollment.credentials(id.0).unwrap();
        assert_eq!(after.rosters[0], wire);
        let tip = DeviceRoster::decode(after.rosters.last().unwrap()).unwrap();
        assert_eq!(tip.prev_roster_id, Some(genesis.id().unwrap()));
        assert_eq!(tip.key_epoch, 1);
        assert_eq!(tip.devices.keys().copied().collect::<Vec<_>>(), {
            let mut expected = vec![owner, survivor.device_id()];
            expected.sort_unstable();
            expected
        });
        assert_eq!(after.envelopes.len(), 2);
        let grant = std::fs::read(
            store
                .read_grants
                .join(ScopedVolume::Session(session.0).record()),
        )
        .unwrap();
        let grant: ReadGrant = decode_record(&grant).unwrap();
        assert_eq!(grant.trusted_roster, after.trusted_roster);
        assert_eq!(grant.envelopes.len(), 2);

        let local = std::fs::read(private.join("membership.json")).unwrap();
        let local: serde_json::Value = serde_json::from_slice(&local).unwrap();
        let survivor_seed = crate::exec::test_hub::profile_recipient_seed(&survivor);
        let survivor_secret = XWingSecretKey::from_seed(&survivor_seed).unwrap();
        let revoked_seed = crate::exec::test_hub::profile_recipient_seed(&revoked);
        let revoked_secret = XWingSecretKey::from_seed(&revoked_seed).unwrap();
        let mut survivor_receives = false;
        for grant in local["scopes"].as_array().unwrap() {
            for wire in grant["envelopes"].as_array().unwrap() {
                let wire = hex::decode(wire.as_str().unwrap()).unwrap();
                let envelope = KeyEnvelope::decode(&wire).unwrap();
                if envelope.scope_id == scope && envelope.key_epoch == 1 {
                    assert!(matches!(
                        envelope.open(&revoked_secret, &signing.verifying_key()),
                        Err(KeyError::RecipientMismatch)
                    ));
                    survivor_receives |= envelope
                        .open(&survivor_secret, &signing.verifying_key())
                        .is_ok();
                }
            }
        }
        assert!(survivor_receives);
        let next = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                match store.volumes.acquire_lease(volume, 3_000).await {
                    Ok(lease) => break lease,
                    Err(StoreError::EpochFenced(FenceState::Held { .. })) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => panic!("could not advance the rotated Hub lease: {error}"),
                }
            }
        })
        .await
        .expect("successor could not acquire a Hub lease");
        assert!(next.epoch > lease.epoch);
        assert_eq!(
            store
                .volumes
                .open_view(volume)
                .await
                .unwrap()
                .cursor()
                .key_epoch(),
            head.key_epoch() + 1
        );
    }
}
