//! Session catalog, enrollment and authoritative Proc records.
use super::*;
use octoii_client::scoped_reader::ScopedRecipient;
use octoii_e2ee::XWingSecretKey;
use zeroize::Zeroizing;

impl StateStore {
    pub(crate) async fn open(profile: &crate::LocalProfile) -> Result<Self> {
        let endpoints =
            HubEndpoints::load(&profile.directory().join(PROFILE_DIR)).map_err(host_error)?;
        Self::open_with_hub_route(
            profile,
            Box::new(move |id| {
                endpoints
                    .transport(id)
                    .map(|route| route.map(|transport| HubTransport(Box::new(transport))))
            }),
        )
        .await
    }

    pub(crate) async fn open_with_hub_route(
        profile: &crate::LocalProfile,
        hub_route: Box<HubRoute>,
    ) -> Result<Self> {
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
            exec_authority::ExecReplicas::open(profile, &native, &private, &*hub_route)?;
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
            return Err(RpcError::Unauthorized);
        }
        let read_public = XWingSecretKey::from_seed(&read_recipient.seed)
            .map_err(host_error)?
            .public_key();
        let mut store = Self {
            volumes: OctoiiStore::daemon_writer(backend, authority),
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
            store.enroll(ScopedVolume::Session(session)).await?;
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
                    self.hub_approvers
                        .insert(session, grant.inbox_signers().map_err(host_error)?);
                }
            }
            None => backend.enroll(spec, access, Some(&grant.signer))?,
        }
        // Opening a Hub writer's volume refreshes its verified replica first.
        self.volumes.open_volume(volume).await?;
        let delegation = (self.issue_desktop_read)(&grant).map_err(host_error)?;
        let bytes = postcard::to_stdvec(&delegation).map_err(host_error)?;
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
            .map_err(RpcError::Store)?;
        catalog
            .get(CATALOG_SESSION_INDEX)
            .await
            .map_err(RpcError::Store)?
            .map(|bytes| decode(&bytes))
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
                .map_err(RpcError::Store)?;
            let bytes = view
                .get(&StoreKey::Meta.encode())
                .await
                .map_err(RpcError::Store)?
                .ok_or_else(|| invalid_store("catalog points to a missing Session record"))?;
            let session: SessionRecord = decode(&bytes)?;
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
        let mut processes = Vec::new();
        let mut policies = Vec::new();
        let mut stopping = Vec::new();
        let mut next_display = 1;
        for session in &sessions {
            let view = self
                .volumes
                .open_view(Volume::Session(session.id.0))
                .await
                .map_err(RpcError::Store)?;
            let mut after = None;
            loop {
                let page = view
                    .scan_prefix(b"procs/", ScanOrder::Asc, after.as_deref(), PAGE)
                    .await
                    .map_err(RpcError::Store)?;
                for (key, payload) in page.entries {
                    let proc: ProcRecord = decode(&payload)?;
                    if proc.session_id != session.id || key != StoreKey::Proc(proc.id.0).encode() {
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
                        .map_err(RpcError::Store)?
                        .ok_or_else(|| invalid_store("missing Proc driver admission record"))?;
                    let admission: StoredAdmission = decode(&payload)?;
                    if admission.policy.instance != proc.instance() {
                        return Err(invalid_store(
                            "Proc admission record is for a different instance",
                        ));
                    }
                    if admission.stopping {
                        stopping.push(proc.instance());
                    }
                    if let Some(ordinal) = proc
                        .display_ref
                        .strip_prefix('p')
                        .and_then(|value| value.parse::<u64>().ok())
                    {
                        next_display = next_display.max(
                            ordinal
                                .checked_add(1)
                                .ok_or_else(|| invalid_store("Proc ordinal is exhausted"))?,
                        );
                    }
                    policies.push(admission.policy);
                    processes.push(proc);
                }
                after = page.next_cursor;
                if after.is_none() {
                    break;
                }
            }
        }
        Kernel::rehydrate(KernelSnapshot {
            host,
            next_display,
            workspaces,
            sessions,
            processes,
            policies,
            stopping,
        })
        .map_err(RpcError::Gate)
    }

    pub(crate) async fn write_session(&mut self, session: &SessionRecord) -> Result<()> {
        let volume = Volume::Session(session.id.0);
        self.enroll(ScopedVolume::Session(session.id)).await?;
        self.commit(volume, vec![put(StoreKey::Meta.encode(), session)?])
            .await?;
        let mut ids = self.load_session_index().await?;
        if !ids.contains(&session.id) {
            ids.push(session.id);
            self.commit(
                Volume::Catalog,
                vec![put(Bytes::from_static(CATALOG_SESSION_INDEX), &ids)?],
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn write_procs(
        &self,
        old: &KernelSnapshot,
        new: &KernelSnapshot,
    ) -> Result<()> {
        let before: BTreeMap<_, _> = old
            .processes
            .iter()
            .map(|record| (record.instance(), record))
            .collect();
        let before_policies = policies(old);
        let current_policies = policies(new);
        let mut writes = BTreeMap::<SessionId, Vec<WriteOp>>::new();
        // Persist a cascade's spawner fence first. No stop effects start until all writes complete.
        let first = new
            .processes
            .iter()
            .filter(|record| {
                let instance = record.instance();
                new.stopping.contains(&instance) && !old.stopping.contains(&instance)
            })
            .min_by_key(|record| record.depth())
            .map(ProcRecord::instance);
        let mut first_session = None;
        for record in &new.processes {
            let instance = record.instance();
            let policy = current_policies
                .get(&instance)
                .ok_or_else(|| invalid_store("missing Proc admission policy"))?;
            let stopping = new.stopping.contains(&instance);
            let unchanged = before.get(&instance) == Some(&record)
                && before_policies.get(&instance) == Some(policy)
                && old.stopping.contains(&instance) == stopping;
            if unchanged {
                continue;
            }
            if Some(instance) == first {
                first_session = Some(record.session_id);
            }
            let rows = writes.entry(record.session_id).or_default();
            rows.push(put(StoreKey::Proc(record.id.0).encode(), record)?);
            if !before.contains_key(&instance) {
                let artifact_id = record.id.to_string();
                let title = format!("Process {}", record.display_ref);
                let artifact = HostArtifact {
                    owner: instance,
                    title,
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
                    policy: (*policy).clone(),
                    stopping,
                },
            )?);
        }
        if let Some(session) = first_session
            && let Some(rows) = writes.remove(&session)
        {
            self.commit(Volume::Session(session.0), rows).await?;
        }
        for (session, ops) in writes {
            self.commit(Volume::Session(session.0), ops).await?;
        }
        Ok(())
    }
}
