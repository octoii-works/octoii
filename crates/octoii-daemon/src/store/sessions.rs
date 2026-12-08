//! Session catalog, enrollment and authoritative Proc records.
use super::*;
use crate::error::DaemonError;
use octoii_e2ee::XWingSecretKey;
use octoii_storage::grant::ScopedRecipient;
use octoii_storage::keys::PROC_PREFIX;
use zeroize::Zeroizing;

impl StateStore {
    #[cfg(test)]
    pub(crate) async fn open(profile: &crate::LocalProfile) -> Result<Self> {
        Self::open_on_owner(profile, profile.clock(), None).await
    }

    #[cfg(test)]
    pub(crate) async fn open_with_hub_route(
        profile: &crate::LocalProfile,
        hub_route: Box<HubRoute>,
    ) -> Result<Self> {
        Self::open_on_owner(profile, profile.clock(), Some(hub_route)).await
    }

    pub(super) async fn open_on_owner(
        profile: &crate::LocalProfile,
        clock: octoii_runtime::HostClock,
        hub_route: Option<Box<HubRoute>>,
    ) -> Result<Self> {
        let hub_route = match hub_route {
            Some(route) => route,
            None => {
                let endpoints = HubEndpoints::load(&profile.directory().join(PROFILE_DIR))
                    .map_err(host_error)?;
                Box::new(move |id| {
                    endpoints
                        .transport(id)
                        .map(|route| route.map(|transport| HubTransport(Box::new(transport))))
                })
            }
        };
        let private = profile.directory().join(PROFILE_DIR);
        files::private_directory(&private).map_err(host_error)?;
        files::private_directory(&profile.directory().join("scripts")).map_err(host_error)?;
        if private
            .join("volumes/volumes.v1")
            .try_exists()
            .map_err(host_error)?
        {
            return Err(invalid_store(
                "the local Proc volume image requires migration before opening the Siphon backend",
            ));
        }
        let native = configured_native_library()?;
        let bindings = private.join("pty");
        files::private_directory(&bindings).map_err(host_error)?;
        let pack_path = private.join(PACK_DIR);
        files::private_directory(&pack_path).map_err(host_error)?;
        let authority = StoreHostId(profile.authority_id().to_ed25519_bytes());
        let engine = Rc::new(native.open(&pack_path).map_err(host_error)?);
        let backend = NativeVolumeStore::new(engine).map_err(host_error)?;
        let exec_replicas =
            exec_authority::ExecReplicas::open(profile, &native, &private, &*hub_route)?
                .map(Rc::new);
        let enrollment = profile
            .proc_native_enrollment(&private)
            .map_err(host_error)?;
        let read_grants = private.join(READER_DIR);
        files::private_directory(&read_grants).map_err(host_error)?;
        let recipient_path = read_grants.join(RECIPIENT_FILE);
        let read_recipient = match files::read(&recipient_path, ScopedRecipient::ENCODED_LEN)
            .map_err(host_error)?
        {
            Some(record) => ScopedRecipient::decode(&Zeroizing::new(record)).map_err(host_error)?,
            None => {
                let key = XWingSecretKey::generate(&mut rand::rngs::OsRng).map_err(host_error)?;
                let read_recipient = ScopedRecipient {
                    authority: authority.0,
                    seed: Zeroizing::new(key.as_seed().try_into().expect("X-Wing seed width")),
                };
                files::publish(&recipient_path, read_recipient.encode().as_ref())
                    .map_err(host_error)?;
                read_recipient
            }
        };
        if read_recipient.authority != authority.0 {
            return Err(DaemonError::Unauthorized);
        }
        let read_public = XWingSecretKey::from_seed(&read_recipient.seed)
            .map_err(host_error)?
            .public_key();
        let mut store = Self {
            clock,
            volumes: OctoiiStore::daemon_writer(backend, authority),
            storage_authority: authority,
            #[cfg(test)]
            proc_write_fault: Default::default(),
            #[cfg(test)]
            proc_write_pause: Default::default(),
            exec_replicas,
            hub_route,
            hub_approvers: BTreeMap::new(),
            enrollment,
            roster_retry_ms: 0,
            memory: super::memory::MemoryMaintenance::new(profile.host_id()),
            issue_desktop_read: Box::new(profile.desktop_read_issuer(read_public)),
            read_grants,
            private,
            bindings,
        };
        store.recover_pending_rosters().await?;
        store.enroll(ScopedVolume::Catalog).await?;
        store.enroll(ScopedVolume::Memory).await?;
        store.enroll_provider_secrets(false).await?;
        for session in store.load_session_index().await? {
            store.enroll(ScopedVolume::Session(session.0)).await?;
        }
        Ok(store)
    }

    pub(super) async fn enroll(&mut self, scoped_volume: ScopedVolume) -> Result<()> {
        let volume = scoped_volume.volume();
        let id = self.volumes.volume_id(volume);
        let grant = self.enrollment.credentials(id.0).map_err(host_error)?;
        let spec = volume.spec(StoreHostId(grant.authority));
        let access = VolumeReadAccess {
            volume: id,
            authority: grant.authority,
            trusted_roster: grant.trusted_roster,
            device: grant.device,
            recipient_seed: &grant.recipient_seed,
            rosters: &grant.rosters,
            envelopes: &grant.envelopes,
            strict: spec.privacy == VolumePrivacy::Strict,
        };
        let backend = self.volumes.substrate_mut();
        match (self.hub_route)(id).map_err(host_error)? {
            Some(transport) => {
                if !backend.is_enrolled(id) {
                    backend.enroll_hub_writer(spec, access, &grant.signer, transport)?;
                }
                if let ScopedVolume::Session(session) = scoped_volume {
                    self.hub_approvers.insert(
                        SessionId(session),
                        grant.inbox_signers().map_err(host_error)?,
                    );
                }
            }
            None => backend.enroll(spec, access, Some(&grant.signer))?,
        }
        // Opening a Hub writer's volume refreshes its verified replica first.
        self.volumes.open_volume(volume).await?;
        let delegation = (self.issue_desktop_read)(&grant).map_err(host_error)?;
        let bytes = encode_record(&delegation)?;
        files::publish(&self.read_grants.join(scoped_volume.record()), &bytes)
            .map_err(host_error)?;
        Ok(())
    }

    pub(crate) fn load_workspaces(&self) -> Result<Vec<WorkspaceRegistration>> {
        files::read(&self.private.join(WORKSPACES_FILE), WORKSPACE_RECORD_LIMIT)
            .map_err(host_error)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(host_error))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub(crate) fn write_workspaces(&self, workspaces: &[WorkspaceRegistration]) -> Result<()> {
        let bytes = serde_json::to_vec(workspaces).map_err(host_error)?;
        files::publish(&self.private.join(WORKSPACES_FILE), &bytes).map_err(host_error)
    }

    pub(crate) async fn load_session_index(&self) -> Result<Vec<SessionId>> {
        let catalog = self
            .volumes
            .open_view(Volume::Catalog)
            .await
            .map_err(DaemonError::Store)?;
        catalog
            .get(CATALOG_SESSION_INDEX)
            .await
            .map_err(DaemonError::Store)?
            .map(|bytes| Ok(records::CATALOG_SESSION_INDEX.decode(&bytes)?))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub(crate) async fn load_sessions(&self) -> Result<Vec<SessionRecord>> {
        let mut sessions = Vec::new();
        for id in self.load_session_index().await? {
            let view = self
                .volumes
                .open_view(Volume::Session(id.0))
                .await
                .map_err(DaemonError::Store)?;
            let bytes = view
                .get(&StoreKey::Meta.encode())
                .await
                .map_err(DaemonError::Store)?
                .ok_or_else(|| invalid_store("catalog points to a missing Session record"))?;
            let session = records::SESSION.decode(&bytes)?;
            if session.id != id {
                return Err(invalid_store("Session record is in the wrong volume"));
            }
            sessions.push(session);
        }
        Ok(sessions)
    }

    pub(crate) async fn load_kernel(&self, host: HostId) -> Result<Kernel> {
        let workspaces = self.load_workspaces()?;
        let sessions = self.load_sessions().await?;
        let mut rows = SessionProcs::default();
        for session in &sessions {
            let view = self
                .volumes
                .open_view(Volume::Session(session.id.0))
                .await?;
            let current = read_session_procs(&view, session.id).await?;
            rows.next_display = rows.next_display.max(current.next_display);
            rows.processes.extend(current.processes);
            rows.policies.extend(current.policies);
            rows.stopping.extend(current.stopping);
        }
        Kernel::rehydrate(KernelSnapshot {
            host,
            next_display: rows.next_display.max(1),
            workspaces,
            sessions,
            processes: rows.processes,
            policies: rows.policies,
            stopping: rows.stopping,
        })
        .map_err(DaemonError::Gate)
    }

    pub(crate) async fn write_session(&mut self, session: &SessionRecord) -> Result<()> {
        let volume = Volume::Session(session.id.0);
        self.enroll(ScopedVolume::Session(session.id.0)).await?;
        self.commit(
            volume,
            vec![put_typed(
                StoreKey::Meta.encode(),
                records::SESSION,
                session,
            )?],
        )
        .await?;
        self.index_session(session.id).await
    }

    #[cfg(test)]
    pub(crate) async fn enroll_test_foreign_session(&mut self, session: SessionId) -> Result<()> {
        self.enroll(ScopedVolume::Session(session.0)).await?;
        self.index_session(session).await
    }

    async fn index_session(&self, session: SessionId) -> Result<()> {
        let mut ids = self.load_session_index().await?;
        if !ids.contains(&session) {
            ids.push(session);
            self.commit(
                Volume::Catalog,
                vec![put_typed(
                    Bytes::from_static(CATALOG_SESSION_INDEX),
                    records::CATALOG_SESSION_INDEX,
                    &ids,
                )?],
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) fn proc_writes(
        delta: &octoii_core::KernelDelta,
    ) -> Result<Vec<(SessionId, Vec<WriteOp>)>> {
        let mut writes = BTreeMap::<SessionId, Vec<WriteOp>>::new();
        // Fence the cascade's spawner before any descendant volume.
        let mut first = None;
        for change in delta.procs() {
            let row = change
                .after
                .as_ref()
                .ok_or_else(|| invalid_store("Proc removal is not supported"))?;
            let record = &row.record;
            let instance = record.instance();
            let previous = change
                .before
                .as_ref()
                .filter(|previous| previous.record.instance() == instance);
            if row.stopping
                && previous.is_none_or(|previous| !previous.stopping)
                && first.is_none_or(|(depth, _)| record.depth() < depth)
            {
                first = Some((record.depth(), record.session_id));
            }
            let rows = writes.entry(record.session_id).or_default();
            rows.push(put_typed(
                StoreKey::Proc(record.id.0).encode(),
                records::PROC,
                record,
            )?);
            if previous.is_none() {
                let artifact_id = record.id.to_string();
                let artifact = HostArtifact {
                    owner: instance,
                    title: format!("Process {}", record.display_ref),
                    text: format!(
                        "Process {}\nSession {}\nDriver {:?}\nAccess {:?}\n",
                        record.display_ref, record.session_id, record.driver, record.access_mode
                    ),
                };
                let key = StoreKey::Artifact(artifact_id.as_bytes()).encode();
                rows.push(WriteOp::ExpectAbsent { key: key.clone() });
                rows.push(put(key, &artifact)?);
            }
            rows.push(put(
                StoreKey::Driver {
                    proc: record.id.0,
                    key: ADMISSION_KEY,
                }
                .encode(),
                &StoredAdmission {
                    policy: row.policy.clone(),
                    stopping: row.stopping,
                },
            )?);
        }
        let first =
            first.and_then(|(_, session)| writes.remove(&session).map(|ops| (session, ops)));
        Ok(first.into_iter().chain(writes).collect())
    }

    pub(crate) async fn write_session_procs(
        &self,
        session: SessionId,
        ops: Vec<WriteOp>,
    ) -> Result<u64> {
        #[cfg(test)]
        let pause = self
            .proc_write_pause
            .borrow_mut()
            .take_if(|(target, ..)| *target == session);
        #[cfg(test)]
        if let Some((_, started, duration)) = pause {
            let _ = started.send(());
            tokio::time::sleep(duration).await;
        }
        #[cfg(test)]
        let fault = {
            let mut fault = self.proc_write_fault.borrow_mut();
            if fault
                .as_ref()
                .is_some_and(|(target, ..)| *target == session)
            {
                fault.take().map(|(_, error, after)| (error, after))
            } else {
                None
            }
        };
        #[cfg(test)]
        if let Some((error, false)) = &fault {
            return Err(error.clone().into());
        }
        let epoch = self
            .commit_with_epoch(Volume::Session(session.0), ops)
            .await?;
        #[cfg(test)]
        if let Some((error, true)) = fault {
            return Err(error.into());
        }
        Ok(epoch)
    }
}

impl SessionStore {
    pub(crate) async fn recover_procs(&self) -> Result<(SessionRecord, SessionProcs, u64)> {
        let session = self.session;
        let volume = Volume::Session(session.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        if view.cursor().epoch() != lease.epoch {
            return Err(StoreError::HeadConflict {
                current_hash: None,
                current_epoch: Some(view.cursor().epoch()),
                current_seq: None,
            }
            .into());
        }
        let row = records::SESSION.decode(
            &view
                .get(&StoreKey::Meta.encode())
                .await?
                .ok_or_else(|| invalid_store("catalog points to a missing Session record"))?,
        )?;
        if row.id != session {
            return Err(invalid_store("Session record is in the wrong volume"));
        }
        let procs = read_session_procs(&view, session).await?;
        self.volumes.lease_time(&lease).await?;
        Ok((row, procs, lease.epoch))
    }
}

#[derive(Default)]
pub(crate) struct SessionProcs {
    pub(crate) processes: Vec<ProcRecord>,
    pub(crate) policies: Vec<ProcPolicy>,
    pub(crate) stopping: Vec<ProcInstance>,
    pub(crate) next_display: u64,
}

async fn read_session_procs(view: &impl ReadView, session: SessionId) -> Result<SessionProcs> {
    let mut rows = SessionProcs::default();
    let mut after = None;
    loop {
        let page = view
            .scan_prefix(PROC_PREFIX, ScanOrder::Asc, after.as_deref(), PAGE)
            .await
            .map_err(DaemonError::Store)?;
        for (key, payload) in page.entries {
            let proc = records::PROC.decode(&payload)?;
            if proc.session_id != session || key != StoreKey::Proc(proc.id.0).encode() {
                return Err(invalid_store("Proc record is in the wrong row or volume"));
            }
            let key = StoreKey::Driver {
                proc: proc.id.0,
                key: ADMISSION_KEY,
            }
            .encode();
            let payload = view
                .get(&key)
                .await
                .map_err(DaemonError::Store)?
                .ok_or_else(|| invalid_store("missing Proc driver admission record"))?;
            let admission: StoredAdmission = decode(&payload)?;
            if admission.policy.instance != proc.instance() {
                return Err(invalid_store(
                    "Proc admission record is for a different instance",
                ));
            }
            if admission.stopping {
                rows.stopping.push(proc.instance());
            }
            if let Some(ordinal) = proc
                .display_ref
                .strip_prefix('p')
                .and_then(|value| value.parse::<u64>().ok())
            {
                rows.next_display = rows.next_display.max(
                    ordinal
                        .checked_add(1)
                        .ok_or_else(|| invalid_store("Proc ordinal is exhausted"))?,
                );
            }
            rows.policies.push(admission.policy);
            rows.processes.push(proc);
        }
        after = page.next_cursor;
        if after.is_none() {
            break;
        }
    }
    Ok(rows)
}
