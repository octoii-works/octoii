//! Fenced dispatch reservations, entries and delivery records.
use super::*;

impl SessionLedger {
    pub(crate) async fn reserve_dispatch(
        &self,
        proc: &ProcRecord,
        prompt: &str,
        delivery: Option<&OutboxMessage>,
        checkout_generation: u64,
    ) -> Result<PendingDispatch> {
        let id = delivery.map_or_else(
            || DispatchId(rand::random()),
            |row| DispatchId(row.dispatch_id),
        );
        let volume = Volume::Session(proc.session_id.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let approved_until = if let Some(delivery) = delivery {
            self.verify_approved_dispatch(
                delivery,
                prompt,
                proc,
                checkout_generation,
                &lease,
                &view,
            )
            .await?
        } else {
            None
        };
        let record = DispatchRecord {
            owner: proc.instance(),
            digest: *blake3::hash(prompt.as_bytes()).as_bytes(),
            epoch: lease.epoch,
            status: None,
        };
        let dispatch = StoreKey::Dispatch(id.0).encode();
        let pending = pending_key(proc.id);
        let mut writes = vec![
            WriteOp::ExpectAbsent {
                key: dispatch.clone(),
            },
            WriteOp::ExpectAbsent {
                key: pending.clone(),
            },
            put(dispatch, &record)?,
            put(pending, &id)?,
        ];
        if let Some(delivery) = delivery {
            if delivery.target != proc.session_id.0 || delivery.recipient != proc.id.0 {
                return Err(invalid_store("queued input targets a different Proc"));
            }
            let key = StoreKey::ReadyDelivery(id.0).encode();
            let encoded = postcard::to_stdvec(delivery).map_err(host_error)?;
            writes.push(WriteOp::ExpectHash {
                key: key.clone(),
                blake3: *blake3::hash(&encoded).as_bytes(),
            });
            writes.push(WriteOp::Delete { key });
        }
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await?;
        Ok(PendingDispatch {
            id,
            lease,
            approved_until,
        })
    }

    pub(crate) async fn enqueue_input(&self, message: &OutboxMessage) -> Result<()> {
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(message.source), LEASE_MS)
            .await?;
        self.volumes.enqueue_outbox(&lease, message).await?;
        Ok(())
    }

    pub(crate) async fn schedule_wake(&self, alarm: &Alarm) -> Result<()> {
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(alarm.message.source), LEASE_MS)
            .await?;
        self.volumes.schedule_alarm(&lease, alarm).await?;
        Ok(())
    }

    pub(crate) async fn fire_alarm(&self, alarm: &Alarm) -> Result<()> {
        let source = alarm.message.source;
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(source), LEASE_MS)
            .await?;
        self.volumes
            .fire_alarm(source, alarm.message.dispatch_id, &lease)
            .await?;
        Ok(())
    }

    pub(crate) async fn relay_input(&self, message: &OutboxMessage) -> Result<()> {
        let source = self
            .volumes
            .acquire_lease(Volume::Session(message.source), LEASE_MS)
            .await?;
        let target = self
            .volumes
            .acquire_lease(Volume::Session(message.target), LEASE_MS)
            .await?;
        self.volumes
            .deliver_outbox(message.source, message.dispatch_id, &source, &target)
            .await?;
        Ok(())
    }

    pub(crate) async fn scan_delivery_queue(
        &self,
        session: SessionId,
        prefix: &[u8],
        after: Option<&[u8]>,
    ) -> Result<ScanPage> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let page = view.scan_prefix(prefix, ScanOrder::Asc, after, 16).await?;
        if let Some(blob) = page.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        Ok(page)
    }

    pub(crate) async fn maintain_dispatch(&self, dispatch: &mut PendingDispatch) -> Result<()> {
        let trusted_time = match self.volumes.lease_time(&dispatch.lease).await {
            Ok(now) => now,
            Err(StoreError::EpochFenced(FenceState::Held {
                holder,
                epoch,
                expires_hlc,
            })) if dispatch.lease.epoch == epoch && dispatch.lease.holder == holder => {
                // Another Proc under the same Session renewed the live lease.
                dispatch.lease.expires_hlc = expires_hlc;
                self.volumes.lease_time(&dispatch.lease).await?
            }
            Err(error) => return Err(error.into()),
        };
        if dispatch.lease.expires_hlc.physical_ms <= trusted_time.physical_ms.saturating_add(9_000)
        {
            dispatch.lease = self.volumes.renew_lease(&dispatch.lease, LEASE_MS).await?;
        }
        Ok(())
    }

    pub(crate) async fn check_dispatch_start(&self, dispatch: &mut PendingDispatch) -> Result<()> {
        if let Some(deadline) = dispatch.approved_until {
            self.maintain_dispatch(dispatch).await?;
            if self.volumes.lease_time(&dispatch.lease).await?.physical_ms >= deadline {
                return Err(octoii_core::GateError::Expired.into());
            }
        }
        Ok(())
    }

    pub(crate) async fn finish_dispatch(
        &self,
        proc: &ProcRecord,
        dispatch: &PendingDispatch,
        status: NoticeKind,
        entries: &[ProcEntry],
    ) -> Result<()> {
        let volume = Volume::Session(proc.session_id.0);
        if status == NoticeKind::Expired {
            let mut expired = dispatch.clone();
            expired.lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
            let view = self.volumes.open_view(volume).await?;
            return self
                .close_dispatch(proc, &expired, status, entries, &view)
                .await;
        }
        let view = self.volumes.open_view(volume).await?;
        self.close_dispatch(proc, dispatch, status, entries, &view)
            .await
    }

    pub(crate) async fn reconcile_dispatch(&self, proc: &ProcRecord) -> Result<()> {
        let volume = Volume::Session(proc.session_id.0);
        let view = self.volumes.open_view(volume).await?;
        let Some(id) = view.get(&pending_key(proc.id)).await? else {
            return Ok(());
        };
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        self.finish_dispatch(
            proc,
            &PendingDispatch {
                id: decode(&id)?,
                lease,
                approved_until: None,
            },
            NoticeKind::Unknown,
            &[],
        )
        .await
    }

    async fn close_dispatch(
        &self,
        proc: &ProcRecord,
        dispatch: &PendingDispatch,
        status: NoticeKind,
        entries: &[ProcEntry],
        view: &impl ReadView,
    ) -> Result<()> {
        let key = StoreKey::Dispatch(dispatch.id.0).encode();
        let pending = pending_key(proc.id);
        let wire = view
            .get(&key)
            .await?
            .ok_or_else(|| invalid_store("missing Proc dispatch reservation"))?;
        let mut record: DispatchRecord = decode(&wire)?;
        if record.owner != proc.instance()
            || record.status.is_some()
            || (record.epoch != dispatch.lease.epoch
                && !matches!(status, NoticeKind::Unknown | NoticeKind::Expired))
        {
            return Err(invalid_store(
                "Proc dispatch reservation does not authorize this outcome",
            ));
        }
        record.status = Some(status);
        let mut writes = vec![
            WriteOp::ExpectHash {
                key: pending.clone(),
                blake3: *blake3::hash(&postcard::to_stdvec(&dispatch.id).map_err(host_error)?)
                    .as_bytes(),
            },
            WriteOp::ExpectHash {
                key: key.clone(),
                blake3: *blake3::hash(&wire).as_bytes(),
            },
            WriteOp::Delete { key: pending },
            put(key, &record)?,
        ];
        writes.extend(approvals::settlement(view, dispatch.id, proc, status).await?);
        let mut entries_end = None;
        if !entries.is_empty() {
            let last_seq =
                Self::append_entries(proc, dispatch.id, entries, view, &mut writes).await?;
            entries_end = Some(last_seq);
            if proc.driver == DriverKind::Builtin && status == NoticeKind::Completed {
                let answer = entries
                    .iter()
                    .rev()
                    .find_map(|item| match &item.body {
                        EntryBody::Message {
                            role: MessageRole::Assistant,
                            markdown,
                        } => Some(Bytes::copy_from_slice(markdown.as_bytes())),
                        _ => None,
                    })
                    .unwrap_or_default();
                writes.extend(
                    self.volumes
                        .builtin_completion_ops(view, proc.id.0, last_seq, answer)
                        .await?,
                );
            }
        }
        self.volumes
            .commit(
                Volume::Session(proc.session_id.0),
                &dispatch.lease,
                Some(view.cursor()),
                writes,
            )
            .await?;
        let hot_tail = u64::from(StoreKey::log_archive_policy().hot_tail_keys);
        if entries_end.is_some_and(|last_seq| last_seq > hot_tail)
            && let Err(error) = self
                .volumes
                .seal_entries(proc.session_id.0, proc.id.0, &dispatch.lease)
                .await
        {
            // Dispatch completion already committed. Later runs can retry sealing.
            tracing::warn!(proc = %proc.id, %error, "could not seal the Proc entries");
        }
        Ok(())
    }

    async fn append_entries(
        proc: &ProcRecord,
        id: DispatchId,
        entries: &[ProcEntry],
        view: &impl ReadView,
        writes: &mut Vec<WriteOp>,
    ) -> Result<u64> {
        let prefix = StoreKey::log_prefix(proc.id.0);
        let tail = view.scan_prefix(&prefix, ScanOrder::Desc, None, 1).await?;
        if let Some(blob) = tail.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        let mut seq = match tail.entries.first() {
            Some((key, _)) => match StoreKey::decode(key) {
                Some(StoreKey::Log { proc: id, seq }) if id == proc.id.0 => seq,
                _ => return Err(invalid_store("invalid Proc entries tail")),
            },
            None => 0,
        };
        for item in entries {
            if item.dispatch_id != Some(id) {
                return Err(invalid_store("entry belongs to another dispatch"));
            }
            seq = seq
                .checked_add(1)
                .ok_or_else(|| invalid_store("Proc log sequence exhausted"))?;
            writes.push(put(
                StoreKey::Log {
                    proc: proc.id.0,
                    seq,
                }
                .encode(),
                item,
            )?);
        }
        Ok(seq)
    }

    pub(crate) async fn can_read_session(&self, session: SessionId) -> bool {
        self.volumes
            .open_view(Volume::Session(session.0))
            .await
            .is_ok()
    }

    pub(crate) async fn builtin_context(&self, proc: &ProcRecord) -> Result<Option<String>> {
        self.volumes
            .builtin_context(proc.session_id.0, proc.id.0)
            .await?
            .map(|bytes| String::from_utf8(bytes.to_vec()).map_err(host_error))
            .transpose()
    }

    pub(crate) async fn rewind_builtin(&self, proc: &ProcRecord, checkpoint: u64) -> Result<()> {
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(proc.session_id.0), LEASE_MS)
            .await?;
        self.volumes
            .rewind_builtin(proc.session_id.0, proc.id.0, checkpoint, &lease)
            .await?;
        Ok(())
    }

    pub(crate) async fn entries(&self, proc: &ProcRecord, after: Option<u64>) -> Result<EntryPage> {
        if !proc.driver.has_entries() {
            return Ok(EntryPage {
                entries: Vec::new(),
                next_after: None,
                cold_gap: false,
            });
        }
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        let prefix = StoreKey::log_prefix(proc.id.0);
        let after = after.map(|seq| {
            StoreKey::Log {
                proc: proc.id.0,
                seq,
            }
            .encode()
        });
        let page = view
            .scan_prefix(&prefix, ScanOrder::Asc, after.as_deref(), 16)
            .await?;
        let entries = page
            .entries
            .into_iter()
            .map(|(key, value)| {
                let Some(StoreKey::Log { proc: id, seq }) = StoreKey::decode(&key) else {
                    return Err(invalid_store("invalid Proc entry key"));
                };
                if id != proc.id.0 {
                    return Err(invalid_store("entry key belongs to another Proc"));
                }
                Ok((seq, decode(&value)?))
            })
            .collect::<Result<Vec<_>>>()?;
        let cold_gap = page.cold_gap.is_some();
        let next_after = if page.next_cursor.is_some() || cold_gap {
            entries.last().map(|(seq, _)| *seq)
        } else {
            None
        };
        Ok(EntryPage {
            entries,
            next_after,
            cold_gap,
        })
    }
}
