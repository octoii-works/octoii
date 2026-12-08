//! Reconcile independent native execution and storage services.
use super::*;

impl ProcManager {
    pub(crate) async fn tick(&self) {
        let now_ms = self.now();
        let ids = {
            let mut state = ExecContext::clone(&self.state);
            state.reconcile_interrupted(now_ms).await;
            state.executions.instances()
        };
        let mut checkpoints = Vec::new();
        for instance in ids {
            let mut state = ExecContext::clone(&self.state);
            if let Err(error) = state.refresh(instance, now_ms).await {
                tracing::warn!(%error, proc = %instance.proc_id, "failed to reconcile native Proc");
                continue;
            }
            if let Some(terminal) = state.executions.terminal(instance) {
                let position = terminal.checkpoint_position();
                if terminal.checkpoint_position != Some(position)
                    && terminal.credential_binding_write.strong_count() == 0
                {
                    checkpoints.push((
                        position,
                        state.store.binding_path(instance.proc_id),
                        terminal.handle.clone(),
                        terminal.binding_record(),
                    ));
                }
            }
        }

        if !checkpoints.is_empty() {
            // The maintenance task waits for this batch before scheduling the next.
            // Refresh and viewer authorization never wait on an 8 MiB recovery tape
            // being encoded or synced to disk.
            let completed = tokio::task::spawn_blocking(move || {
                let mut completed = Vec::new();
                for (position, path, handle, mut binding) in checkpoints {
                    binding.parser = handle.checkpoint();
                    match StateStore::write_binding_at(&path, &binding) {
                        Ok(()) => completed.push((binding.state.instance, position)),
                        Err(error) => {
                            tracing::warn!(%error, "failed to save native Proc checkpoint")
                        }
                    }
                }
                completed
            })
            .await;
            match completed {
                Ok(completed) => {
                    let state = self.state.clone();
                    for (instance, position) in completed {
                        state.executions.checkpoint_saved(instance, position);
                    }
                }
                Err(error) => tracing::warn!(%error, "native Proc checkpoint task failed"),
            }
        }
        let mut state = ExecContext::clone(&self.state);
        state.recover_write_health(now_ms).await;
        state.retry_local_outcomes().await;
        let store = state.store.clone();
        if let Err(error) = store.retry_pending_rosters(now_ms).await {
            tracing::debug!(%error, "could not advance pending Hub rosters");
        }
        if state.ensure_writer().is_ok()
            && let Err(error) = store.maintain_memory(now_ms).await
        {
            tracing::debug!(%error, "could not advance Memory maintenance");
        }
        state.poll_deliveries(now_ms).await;
        state.reap_idle_children(now_ms).await;
        let receivers = state.exec_receivers.scopes();
        let exec_exits = state.exec_exits.clone();
        let replicas = state.store.exec_replicas();
        state.bearers.retain(|_, claims| claims.expires_ms > now_ms);
        state.bearers.expire(self.now());
        if let Err(error) = state.refresh_index().await {
            tracing::debug!(%error, "entry index could not advance");
        }
        let worktrees = state.worktrees.clone();
        let prune_chrome = now_ms >= state.browser_cleanup_at_ms.get();
        if prune_chrome {
            state
                .browser_cleanup_at_ms
                .set(now_ms.saturating_add(30_000));
        }
        drop(state);
        if !receivers.is_empty()
            && let Err(error) = tokio::task::spawn_blocking(move || {
                remote_receiver::ExecReceivers::refresh(receivers)
            })
            .await
        {
            tracing::warn!(%error, "receiver maintenance worker stopped");
        }
        exec_exits.lock().await.reconcile(&replicas, now_ms).await;
        self.reap_host_browsers().await;
        if prune_chrome {
            match tokio::task::spawn_blocking(move || host_chrome_cleanup::prune_stale(now_ms))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "could not clean stale Chromium profiles"),
                Err(error) => tracing::warn!(%error, "Chromium profile cleanup worker stopped"),
            }
        }
        let candidates = match worktrees.candidates(now_ms).await {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::debug!(%error, "could not read Worktree cleanup candidates");
                return;
            }
        };
        for cleanup in candidates {
            if !self.state.clone().can_reap_worktree(&cleanup) {
                continue;
            }
            let instance = cleanup.instance();
            if let Err(error) = worktrees.reap(instance).await {
                tracing::debug!(proc = %instance.proc_id, %error, "owned Worktree cleanup deferred");
            }
        }
    }
}
