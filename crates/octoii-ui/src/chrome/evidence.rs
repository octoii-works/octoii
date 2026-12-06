//! Handoff affordances derived only from daemon-verified browser evidence.

use octoii_core::{
    BrowserEvidence, EntryBody,
    browser::{BrowserTarget, normalize_http_url},
};

use super::*;

impl Shell {
    pub(crate) fn browser_evidence(
        self,
        r: &mut ReadCx<'_>,
        block: BlockRef,
    ) -> Option<BrowserEvidence> {
        self.browser_evidence_in(r, block.session_id)
            .remove(&block)
            .flatten()
    }

    pub(crate) fn browser_evidence_palette(self, r: &mut ReadCx<'_>) -> Vec<BrowserEvidence> {
        let Some(session) = r.with(self.state, |state| state.window.active_session()) else {
            return Vec::new();
        };
        self.browser_evidence_in(r, session)
            .into_values()
            .flatten()
            .collect()
    }

    fn browser_evidence_in(
        self,
        r: &mut ReadCx<'_>,
        session: SessionId,
    ) -> BTreeMap<BlockRef, Option<BrowserEvidence>> {
        let mut evidence = BTreeMap::new();
        let readable = r.with(self.snapshot, |snapshot| {
            if snapshot.unavailable || !snapshot.sessions.iter().any(|record| record.id == session)
            {
                return false;
            }
            for tail in snapshot.proc_entries.values() {
                for (_, entry) in &tail.entries {
                    if let EntryBody::BrowserEvidence(candidate) = &entry.body {
                        insert(&mut evidence, session, candidate);
                    }
                }
            }
            true
        });
        if readable {
            r.with(self.state, |state| {
                for (key, mounted) in &state.blocks {
                    if key.session_id != session
                        || !matches!(mounted.pane.kind, BlockKind::Artifact(_))
                    {
                        continue;
                    }
                    if let Some(candidate) = mounted.browser_evidence.as_deref()
                        && candidate.artifact.block == *key
                        && mounted.pane.block == *key
                    {
                        insert(&mut evidence, session, candidate);
                    }
                }
            });
        }
        evidence
    }

    pub(crate) fn open_browser_evidence(self, w: &mut WriteCx<'_>, block: BlockRef) {
        if w.read(|r| self.browser_evidence(r, block).is_some())
            && self.post(w, Intent::OpenBrowserEvidence { block })
        {
            self.close_overlay(w);
        }
    }
}

fn insert(
    evidence: &mut BTreeMap<BlockRef, Option<BrowserEvidence>>,
    session: SessionId,
    candidate: &BrowserEvidence,
) {
    let block = candidate.artifact.block;
    if block.session_id != session || candidate.target.validate().is_err() {
        return;
    }
    let existing = evidence
        .entry(block)
        .or_insert_with(|| Some(candidate.clone()));
    if existing.as_ref() != Some(candidate) {
        // An ambiguous projection cannot select the target of a native handoff.
        *existing = None;
    }
}

/// Show the logical address and omit query credentials or fragments from chrome.
pub(crate) fn target_label(target: &BrowserTarget) -> String {
    match target {
        BrowserTarget::Url(url) => normalize_http_url(url)
            .ok()
            .and_then(|url| url.split(['?', '#']).next().map(str::to_owned))
            .unwrap_or_default(),
        BrowserTarget::HostPort { host, port, path } => {
            format!("{host}:{port}{}", path.split('?').next().unwrap_or("/"))
        }
    }
}
