use octara_inspect::HeadlessDriver;
use octoii_client::{projection::ProcEntries, rpc::WindowSnapshot};
use octoii_core::{
    BlockKind, BlockRef, EntryBody, EntryId, MessageRole, ProcEntry, ProcState, RunId, SessionId,
};

use super::*;
use crate::surface::doc::tests::{agent_snapshot, semantic};
use crate::{
    WindowMount,
    chrome::{self, Intent},
    directives::{MAX_BYTES, MAX_DIRECTIVES},
};

struct Document {
    mount: WindowMount,
    driver: HeadlessDriver,
    window: WindowId,
    snapshot: WindowSnapshot,
    instance: ProcInstance,
    session: SessionId,
}

impl Document {
    fn new() -> Self {
        let (snapshot, session, instance) = agent_snapshot();
        let mount = WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
        Self {
            mount,
            driver,
            window,
            snapshot,
            instance,
            session,
        }
    }

    fn show(&mut self, markdown: &str, committed: bool) {
        let entry = entry("primary", markdown);
        self.update(ProcEntries {
            instance: self.instance,
            entries: committed.then(|| (1, entry.clone())).into_iter().collect(),
            provisional: (!committed).then_some(entry).into_iter().collect(),
            cold_gap: None,
            has_older_items: false,
        });
    }

    fn update(&mut self, entries: ProcEntries) {
        self.snapshot
            .proc_entries
            .insert(self.instance, Arc::new(entries));
        chrome::update(
            &self.mount,
            self.driver.app_mut(),
            self.window,
            self.snapshot.clone(),
        )
        .unwrap();
    }

    fn tree(&self) -> &octara::tree::Tree {
        self.driver
            .app()
            .runtime()
            .window(self.window)
            .unwrap()
            .tree()
    }

    fn count(&self, id: &str) -> usize {
        let tree = self.tree();
        tree.test_ids(id)
            .iter()
            .filter(|&&node| tree.is_shown(node))
            .count()
    }

    fn contains(&self, fragment: &str) -> bool {
        let tree = self.tree();
        tree.subtree(tree.root()).any(|node| {
            tree.is_shown(node)
                && tree
                    .text(node)
                    .is_some_and(|text| text.text.contains(fragment))
        })
    }

    fn activate(&mut self, id: &str) {
        semantic(&mut self.driver, self.window, id, SemanticAction::Activate);
    }

    fn take_intent(&mut self) -> Option<Intent> {
        chrome::take_intent(&self.mount, self.driver.app_mut(), self.window).unwrap()
    }
}

fn entry(id: &str, markdown: &str) -> ProcEntry {
    ProcEntry {
        key: EntryKey {
            run_id: RunId("run".into()),
            entry_id: EntryId(id.into()),
        },
        dispatch_id: None,
        revision: 1,
        body: EntryBody::Message {
            role: MessageRole::Assistant,
            markdown: markdown.into(),
        },
    }
}

fn browser_evidence(session: SessionId) -> octoii_core::BrowserEvidence {
    octoii_core::BrowserEvidence {
        artifact: octoii_core::ArtifactLink {
            block: BlockRef::for_kind(session, &BlockKind::Artifact("host-page".into())),
            title: "Host page screenshot".into(),
            content: octoii_core::ArtifactPointer {
                origin: octoii_core::HostId([2; 32]),
                digest: [3; 32],
                size: 1024,
            },
        },
        target: octoii_core::browser::BrowserTarget::Url(
            "https://example.test/check?secret=query#hidden".into(),
        ),
    }
}

#[test]
fn browser_handoff_uses_committed_evidence_in_the_document_reference_and_palette() {
    let mut doc = Document::new();
    let evidence = browser_evidence(doc.session);
    let block = evidence.artifact.block;
    let mut proof = entry("proof", "");
    proof.body = EntryBody::BrowserEvidence(Box::new(evidence));
    let reference = entry("reference", &format!(":::ref block=\"{block}\"\n:::"));
    doc.update(ProcEntries {
        instance: doc.instance,
        entries: vec![(1, proof), (2, reference)],
        provisional: Vec::new(),
        cold_gap: None,
        has_older_items: false,
    });
    assert_eq!(doc.count("browser-evidence-open"), 1);
    assert!(doc.contains("Open in browser · https://example.test/check"));
    assert!(!doc.contains("secret=query"));
    doc.activate("browser-evidence-open");
    assert_eq!(
        doc.take_intent(),
        Some(Intent::OpenBrowserEvidence { block })
    );
    doc.activate("directive-ref");
    assert_eq!(
        doc.take_intent(),
        Some(Intent::OpenBrowserEvidence { block })
    );

    doc.driver
        .app_mut()
        .update_window(doc.window, |w| {
            chrome::dispatch_action(&doc.mount, w, doc.window, crate::model::Action::Palette);
        })
        .unwrap();
    assert!(doc.contains("Open in browser · Host page screenshot"));
}

#[test]
fn browser_handoff_rejects_uncommitted_and_cross_session_evidence() {
    let mut doc = Document::new();
    let evidence = browser_evidence(doc.session);
    let foreign = browser_evidence(SessionId([91; 16]));
    let block = evidence.artifact.block;
    let mut artifact = entry("ordinary", "");
    artifact.body = EntryBody::Artifact(evidence.artifact.clone());
    let mut speculative = entry("provisional", "");
    speculative.body = EntryBody::BrowserEvidence(Box::new(evidence));
    let mut other = entry("other", "");
    let foreign_block = foreign.artifact.block;
    other.body = EntryBody::BrowserEvidence(Box::new(foreign));
    doc.update(ProcEntries {
        instance: doc.instance,
        entries: vec![
            (1, artifact),
            (2, other),
            (3, entry("bad-links", &format!(
                    ":::ref block=\"{block}\"\n:::\n\n:::ref block=\"{foreign_block}\"\n:::\n\n:::ref block=\"{block}\" target=\"https://spoof.test/\"\n:::"
            ))),
        ],
        provisional: vec![speculative],
        cold_gap: None,
        has_older_items: false,
    });
    assert_eq!(doc.count("browser-evidence-open"), 0);
    assert!(!doc.contains("Open in browser"));
    for block in [block, foreign_block] {
        doc.driver
            .app_mut()
            .update_window(doc.window, |w| {
                chrome::dispatch_action(
                    &doc.mount,
                    w,
                    doc.window,
                    crate::model::Action::OpenBrowserEvidence { block },
                );
            })
            .unwrap();
        assert!(doc.take_intent().is_none());
    }
}

#[test]
fn authored_slots_grow_from_complete_lines_and_wait_for_the_scene_fence() {
    let mut doc = Document::new();
    let prefix = ":::metrics\nBuild time | 21 ms | success\nPartial metric";
    doc.show(prefix, false);
    assert!(doc.contains("Build time"));
    assert!(!doc.contains("Partial metric"));
    let chart = format!(
        "{prefix} | 5 | warning\n:::\n\n:::chart kind=line title=\"Agent throughput\"\nReady sample | 2\nPartial sample"
    );
    doc.show(&chart, false);
    assert!(doc.contains("Partial metric"));
    assert!(doc.contains("Ready sample, 2"));
    assert!(!doc.contains("Partial sample"));
    let diff = format!(
        "{chart} | 4\n:::\n\n:::diff path=\"src/lib.rs\"\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n+partial"
    );
    doc.show(&diff, false);
    assert!(doc.contains("Partial sample, 4"));
    let tree = doc.tree();
    let [added] = tree.test_ids("inline-diff-code-1") else {
        panic!("missing the complete addition")
    };
    assert_eq!(tree.text(*added).unwrap().text.as_ref(), "new");
    assert!(!doc.contains("@@ -1 +1 @@"));
    assert!(!doc.contains("partial"));

    let sealed = format!("{}:::\n\n", diff.trim_end_matches("+partial"));
    let scene = r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"text","value":"Static scene node"}}]}"#;
    let open = format!("{sealed}:::scene title=\"A safe scene\"\n{scene}");
    doc.show(&open, false);
    assert!(doc.contains("Waiting for scene"));
    assert!(!doc.contains("Static scene node"));
    doc.show(&format!("{open}\n:::"), true);
    assert_eq!(doc.count("directive-scene"), 1);
    assert!(doc.contains("Static scene node"));
    assert_eq!(doc.count("directive-code"), 0);
    doc.activate("directive-diff-peek");
    assert_eq!(doc.count("peek-content"), 1);
    let tree = doc.tree();
    let [peek] = tree.test_ids("peek-content") else {
        panic!("missing diff Peek");
    };
    assert!(tree.subtree(*peek).any(|node| {
        tree.text(node)
            .is_some_and(|text| text.text.contains("+new"))
    }));
    assert!(doc.take_intent().is_none());
}

#[test]
fn ref_tracks_verified_proc_status_and_scopes_block_references() {
    let mut doc = Document::new();
    doc.show(":::ref proc=p2\n", false);
    assert!(doc.contains("p2 · Working"));
    doc.snapshot.processes[0].state = ProcState::Exited { code: Some(0) };
    doc.show(":::ref proc=p2\n:::", true);
    assert!(doc.contains("p2 · Done"));
    doc.activate("directive-ref");
    assert_eq!(doc.count("peek-content"), 1);
    assert!(doc.take_intent().is_none());

    let mut doc = Document::new();
    let local = BlockRef::agent(doc.session, doc.instance.proc_id);
    doc.show(&format!(":::ref block=\"{local}\"\n:::"), true);
    doc.activate("directive-ref");
    assert_eq!(doc.count("peek-content"), 1);

    let block = BlockRef::for_kind(SessionId([9; 16]), &BlockKind::Agent(doc.instance.proc_id));
    // A fresh window removes the previous Peek and its second document instance.
    let mut doc = Document::new();
    doc.show(&format!(":::ref block=\"{block}\"\n:::"), true);
    assert!(doc.contains("Unavailable"));
    assert_eq!(doc.count("peek-content"), 0);
    assert!(doc.take_intent().is_none());
}

#[test]
fn unsupported_oversized_and_malformed_slots_are_literal_code() {
    let mut doc = Document::new();
    let huge = "界".repeat(MAX_BYTES / 3 + 1);
    let unsafe_scene =
        r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"press":"approve"}]}"#;
    doc.show(&format!(
        ":::approval\nInvented approval\n:::\n\n:::secret\nInvented secret\n:::\n\n:::auth\nInvented auth\n:::\n\n:::metrics\nOversized | {huge} | success\n:::\n\n:::chart kind=bar\nBad | q\n:::\n\n:::diff path=src/lib.rs\n@@ -5,2 +5 @@\n-short\n+replacement\n:::\n\n:::scene\n{unsafe_scene}\n:::"
    ), true);
    assert_eq!(doc.count("directive-code"), 7);
    assert_eq!(doc.count("host-security-surface"), 0);
    assert_eq!(doc.count("directive-scene"), 0);
    assert!(doc.contains(":::approval"));
    assert!(doc.contains("Invented approval"));
    assert!(doc.take_intent().is_none());
}

#[test]
fn document_order_limits_slots_and_rejects_duplicate_choice_ids() {
    let mut doc = Document::new();
    let mut markdown = "~~~text\n:::metrics\nFake | 0 | plain\n:::\n~~~\n\n".to_owned();
    for n in 0..=MAX_DIRECTIVES {
        use fmt::Write;
        writeln!(markdown, ":::metrics\nMetric {n} | {n} | success\n:::\n").unwrap();
    }
    doc.show(&markdown, false);
    assert_eq!(doc.count("directive-code"), 1);
    assert!(doc.contains("Metric 7"));
    assert!(doc.contains("Metric 8 | 8 | success"));
    doc.show(&markdown, true);
    assert_eq!(doc.count("directive-code"), 1);
    let choice = ":::choice id=again mode=single\n- [a] Choose A\n:::\n\n";
    doc.show(&choice.repeat(2), true);
    assert_eq!(doc.count("directive-code"), 2);
    assert_eq!(doc.count("directive-choice"), 0);
}

#[test]
fn choice_retries_with_the_exact_composer_receipt_and_freezes_only_its_entry() {
    let mut doc = Document::new();
    let prefix = ":::choice id=deploy mode=single title=\"Deploy target\"\n- [dev] Development\n- [prod] Produc";
    doc.show(prefix, false);
    assert!(doc.contains("Development"));
    assert!(!doc.contains("Produc"));
    assert_eq!(doc.count("directive-choice-send"), 0);
    let complete = format!("{prefix}tion\n:::");
    doc.show(&complete, true);
    let note = "Keep the current region";
    semantic(
        &mut doc.driver,
        doc.window,
        "agent-composer-input",
        SemanticAction::SetText("Preserve this draft".into()),
    );
    doc.activate("directive-choice-option-0");
    semantic(
        &mut doc.driver,
        doc.window,
        "directive-choice-note",
        SemanticAction::SetText(note.into()),
    );
    for result in [Err("rejected by host".into()), Ok(())] {
        doc.activate("directive-choice-send");
        assert_eq!(
            doc.take_intent(),
            Some(Intent::Send {
                instance: doc.instance,
                text: format!("Choice deploy: [dev]\n\n{note}"),
                attachments: vec![],
            })
        );
        assert_eq!(doc.count("directive-choice-selected"), 0);
        chrome::complete_send(
            &doc.mount,
            doc.driver.app_mut(),
            doc.window,
            doc.instance,
            result,
        )
        .unwrap();
    }
    assert_eq!(doc.count("directive-choice-selected"), 1);
    assert_eq!(doc.count("directive-choice-send"), 0);
    let tree = doc.tree();
    let [composer] = tree.test_ids("agent-composer-input") else {
        panic!("missing Composer");
    };
    assert_eq!(
        tree.editor(*composer).unwrap().value(),
        "Preserve this draft"
    );
    doc.update(ProcEntries {
        instance: doc.instance,
        entries: vec![
            (1, entry("primary", &complete)),
            (2, entry("second", &complete)),
        ],
        provisional: Vec::new(),
        cold_gap: None,
        has_older_items: false,
    });
    assert_eq!(doc.count("directive-choice-selected"), 1);
    assert_eq!(doc.count("directive-choice-send"), 1);
}
