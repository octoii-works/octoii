use std::{
    fs::{self, File, FileTimes},
    os::unix::fs::symlink,
    time::UNIX_EPOCH,
};

use octoii_core::{
    ProcId, ProcInstance, SessionId, SessionRecord, WorkspaceId, WorkspaceRegistration,
};
use octoii_storage::{AgentContext, MAX_SYNCED_FILE_BYTES, StoreError, grant::PROFILE_DIR};

use super::*;

fn node() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join(HOME)).unwrap();
    crate::store::files::private_directory(&root.path().join(PROFILE_DIR)).unwrap();
    root
}

fn edited(path: &Path, text: &str, time: u64) {
    fs::write(path, text).unwrap();
    File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(time)))
        .unwrap();
}

#[tokio::test]
async fn two_nodes_resolve_conflicts_and_tombstones_through_catalog() {
    let a = node();
    let b = node();
    let profile = crate::test_profile::init(a.path()).await.unwrap();
    let store = StoreActor::open(&profile).await.unwrap();
    let a_id = HostId([0xa1; 32]);
    let b_id = HostId([0xb2; 32]);
    let (a_home, b_home) = (a.path().join(HOME), b.path().join(HOME));
    let (a_note, b_note) = (a_home.join("note.md"), b_home.join("note.md"));
    edited(&a_note, "common", 10);
    reconcile(a.path(), a_id, 12, &store).await.unwrap();
    let (stale_base, stale_rows) = store.synced_home_snapshot().await.unwrap();
    reconcile(b.path(), b_id, 14, &store).await.unwrap();
    assert_eq!(fs::read_to_string(&b_note).unwrap(), "common");

    edited(&a_note, "older offline edit", 21);
    edited(&b_note, "newer offline edit", 31);
    reconcile(a.path(), a_id, 40, &store).await.unwrap();
    assert!(matches!(
        store.commit_synced_home(stale_base, stale_rows).await,
        Err(crate::error::DaemonError::Store(
            StoreError::HeadConflict { .. }
        ))
    ));
    reconcile(b.path(), b_id, 42, &store).await.unwrap();
    reconcile(a.path(), a_id, 44, &store).await.unwrap();
    for home in [&a_home, &b_home] {
        assert_eq!(
            fs::read_to_string(home.join("note.md")).unwrap(),
            "newer offline edit"
        );
        assert_eq!(
            fs::read_to_string(home.join("note.conflict-a1a1a1a1.md")).unwrap(),
            "older offline edit"
        );
    }
    let (_, rows) = store.synced_home_snapshot().await.unwrap();
    assert_eq!(rows.len(), 2 + STARTER_FILES.len());
    assert_eq!(rows["note.md"].rev, 3);
    assert_eq!(rows["note.md"].updated_by, b_id);
    assert_eq!(&rows["note.md"].encode().unwrap()[..6], b"O1\0#\0\x01");

    fs::remove_file(&a_note).unwrap();
    reconcile(a.path(), a_id, 52, &store).await.unwrap();
    assert!(b_note.is_file());
    reconcile(b.path(), b_id, 54, &store).await.unwrap();
    assert!(!b_note.exists());
    let (_, rows) = store.synced_home_snapshot().await.unwrap();
    assert_eq!(rows.len(), 2 + STARTER_FILES.len());
    assert!(rows["note.md"].deleted);
    assert_eq!(rows["note.md"].rev, 4);

    edited(&b_note, "explicit recreation after seeing deletion", 60);
    reconcile(b.path(), b_id, 61, &store).await.unwrap();
    reconcile(a.path(), a_id, 62, &store).await.unwrap();
    assert_eq!(
        fs::read_to_string(&a_note).unwrap(),
        "explicit recreation after seeing deletion"
    );

    edited(&b_note, "offline edit before observing deletion", 70);
    fs::remove_file(&a_note).unwrap();
    reconcile(a.path(), a_id, 71, &store).await.unwrap();
    reconcile(b.path(), b_id, 72, &store).await.unwrap();
    assert!(!b_note.exists());
    assert_eq!(
        fs::read_to_string(b_home.join("note.conflict-b2b2b2b2.md")).unwrap(),
        "offline edit before observing deletion"
    );
    assert!(b.path().join(PROFILE_DIR).join("synced-home.v1").exists());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn scan_excludes_unsafe_files_and_refuses_totals_over_quota() {
    let root = node();
    let profile = crate::test_profile::init(root.path()).await.unwrap();
    let store = StoreActor::open(&profile).await.unwrap();
    let home = root.path().join(HOME);
    let host = HostId([7; 32]);
    fs::create_dir(home.join("nested")).unwrap();
    for name in [
        ".env",
        ".env.prod",
        "nested/private.key",
        "nested/private.pem",
        "draft.tmp",
        "draft.swp",
        "draft~",
        ".DS_Store",
    ] {
        fs::write(home.join(name), "ignored").unwrap();
    }
    fs::write(home.join("data.bin"), b"invalid\0UTF-8\xff").unwrap();
    let full = vec![b'x'; MAX_SYNCED_FILE_BYTES];
    let mut too_large = full.clone();
    too_large.push(b'x');
    fs::write(home.join("too-large.md"), too_large).unwrap();
    fs::write(home.join("at-limit.md"), &full).unwrap();
    fs::write(home.join("valid.md"), "allowed").unwrap();
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("data.md"), "outside").unwrap();
    symlink(outside.join("data.md"), home.join("file-link.md")).unwrap();
    symlink(&outside, home.join("directory-link")).unwrap();
    fs::hard_link(outside.join("data.md"), home.join("hard-link.md")).unwrap();
    reconcile(root.path(), host, 100, &store).await.unwrap();
    assert_eq!(
        store
            .synced_home_snapshot()
            .await
            .unwrap()
            .1
            .into_keys()
            .filter(|path| !STARTER_FILES.iter().any(|(default, _)| path == default))
            .collect::<Vec<_>>(),
        ["at-limit.md", "valid.md"]
    );
    for i in 0..127 {
        fs::write(home.join(format!("large-{i}.md")), &full).unwrap();
    }
    let error = reconcile(root.path(), host, 110, &store).await.unwrap_err();
    assert!(error.to_string().contains("32 MiB quota"));
    assert_eq!(
        store.synced_home_snapshot().await.unwrap().1.len(),
        2 + STARTER_FILES.len()
    );
    store.shutdown().await.unwrap();
    for path in [
        "/absolute",
        "../parent",
        "a/../b",
        "a//b",
        "a/./b",
        "a/",
        "a\0b",
        "",
    ] {
        assert!(octoii_storage::keys::user_file_key(path).is_none());
    }
}

#[test]
fn skills_choose_workspace_then_local_then_synced_markdown() {
    let profile = node();
    let work = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRegistration {
        id: WorkspaceId([6; 16]),
        root: work.path().to_owned(),
        identity: crate::platform::workspace::workspace_identity(work.path()).unwrap(),
        generation: 1,
    };
    let shared = profile.path().join("home/skills");
    let local = profile.path().join("skills");
    let repo = work.path().join(".octoii/skills");
    for root in [&shared, &local, &repo] {
        fs::create_dir_all(root).unwrap();
    }
    fs::write(shared.join("one.md"), "shared").unwrap();
    fs::write(shared.join("two.md"), "shared shadowed").unwrap();
    fs::write(local.join("two.md"), "local").unwrap();
    fs::write(local.join("three.md"), "local shadowed").unwrap();
    fs::write(repo.join("three.md"), "workspace").unwrap();
    symlink(shared.join("one.md"), repo.join("link.md")).unwrap();
    assert_eq!(
        skill_prompt(profile.path(), &workspace).unwrap(),
        "shared\n\nworkspace\n\nlocal"
    );
    fs::remove_file(shared.join("one.md")).unwrap();
    fs::write(shared.join("one.md"), "shared").unwrap();
    assert_eq!(
        skill_prompt(profile.path(), &workspace).unwrap(),
        "shared\n\nworkspace\n\nlocal"
    );
}

#[tokio::test]
async fn agent_context_keeps_original_bytes_after_edit_and_daemon_restart() {
    let directory = node();
    let profile = crate::test_profile::init(directory.path()).await.unwrap();
    let store = StoreActor::open(&profile).await.unwrap();
    let workspace = WorkspaceRegistration {
        id: WorkspaceId([33; 16]),
        root: directory.path().canonicalize().unwrap(),
        identity: crate::platform::workspace::workspace_identity(directory.path()).unwrap(),
        generation: 1,
    };
    let session = SessionId([34; 16]);
    store
        .write_session(&SessionRecord {
            id: session,
            workspace: workspace.id,
            title: "Frozen prompt".into(),
            created_ms: 1,
        })
        .await
        .unwrap();
    let instance = ProcInstance {
        proc_id: ProcId([35; 16]),
        instance_gen: 1,
    };
    let skills = directory.path().join("home/skills");
    fs::create_dir(&skills).unwrap();
    fs::write(skills.join("z-last.md"), "last").unwrap();
    fs::write(skills.join("a-first.md"), "first").unwrap();
    fs::create_dir(directory.path().join("home/memory")).unwrap();
    let index = directory.path().join("home/memory/MEMORY.md");
    fs::write(&index, "original index").unwrap();
    let original = AgentContext {
        instructions: skill_prompt(directory.path(), &workspace).unwrap(),
        startup_context: load_startup_context(directory.path()).unwrap(),
    };
    assert_eq!(original.prompt(), "first\n\nlast\n\noriginal index");
    store
        .freeze_agent_context(session, instance, original.clone())
        .await
        .unwrap();
    store.shutdown().await.unwrap();

    fs::write(skills.join("a-first.md"), "changed while daemon was down").unwrap();
    fs::write(&index, "updated index").unwrap();
    let reopened = StoreActor::open(&profile).await.unwrap();
    let edited = AgentContext {
        instructions: skill_prompt(directory.path(), &workspace).unwrap(),
        startup_context: load_startup_context(directory.path()).unwrap(),
    };
    assert_ne!(edited.prompt(), original.prompt());
    assert_eq!(
        reopened
            .agent_context(session, instance)
            .await
            .unwrap()
            .prompt(),
        original.prompt()
    );
    assert_eq!(
        reopened
            .freeze_agent_context(session, instance, edited.clone())
            .await
            .unwrap(),
        original
    );
    let next = ProcInstance {
        instance_gen: 2,
        ..instance
    };
    assert_eq!(
        reopened
            .freeze_agent_context(session, next, edited.clone())
            .await
            .unwrap(),
        edited
    );
    assert_eq!(
        reopened
            .refresh_agent_context(session, instance, edited.clone())
            .await
            .unwrap(),
        edited
    );
    assert_eq!(
        reopened.agent_context(session, instance).await.unwrap(),
        edited
    );
    reopened.shutdown().await.unwrap();
}

#[test]
fn startup_index_respects_line_byte_and_file_boundaries() {
    let profile = node();
    let folder = profile.path().join("home/memory");
    fs::create_dir(&folder).unwrap();
    let index = folder.join("MEMORY.md");
    let first_lines = "- 指针\n".repeat(150);
    fs::write(&index, format!("{first_lines}extra line\n")).unwrap();
    assert_eq!(load_startup_context(profile.path()).unwrap(), first_lines);
    let first_bytes = "x".repeat(8191);
    fs::write(&index, format!("{first_bytes}界after")).unwrap();
    assert_eq!(load_startup_context(profile.path()).unwrap(), first_bytes);
    fs::write(&index, b"plain\0binary").unwrap();
    assert_eq!(load_startup_context(profile.path()).unwrap(), "");
    fs::remove_file(&index).unwrap();
    let outside = profile.path().join("outside.md");
    fs::write(&outside, "outside").unwrap();
    symlink(&outside, &index).unwrap();
    assert_eq!(load_startup_context(profile.path()).unwrap(), "");
}

#[tokio::test]
async fn starter_files_preserve_user_edits_and_tombstones() {
    let root = node();
    let peer = node();
    let profile = crate::test_profile::init(root.path()).await.unwrap();
    let store = StoreActor::open(&profile).await.unwrap();
    let home = root.path().join(HOME);
    let host = HostId([5; 32]);
    let skill = home.join("skills/memory.md");
    fs::create_dir(home.join("skills")).unwrap();
    fs::write(&skill, "custom skill").unwrap();
    fs::write(home.join("octoii.jsonc"), "{\"version\": 1}").unwrap();
    reconcile(root.path(), host, 100, &store).await.unwrap();
    assert_eq!(fs::read_to_string(&skill).unwrap(), "custom skill");
    assert_eq!(
        fs::read_to_string(home.join("octoii.jsonc")).unwrap(),
        "{\"version\": 1}"
    );
    let template = home.join("templates/auto-dream.jsonc");
    let parsed = octoii_protocol::jsonc::parse_jsonc(fs::read(&template).unwrap()).unwrap();
    assert_eq!(parsed.triggers[0].id, "auto-dream");
    assert_eq!(
        parsed.triggers[0].overlap,
        octoii_protocol::config::TriggerOverlap::SkipIfRunning
    );
    let role = fs::read_to_string(home.join("agents/auto-dream.md")).unwrap();
    assert_eq!(
        octoii_core::AgentProfile::parse("auto-dream", &role)
            .unwrap()
            .driver,
        octoii_core::DriverKind::Builtin
    );
    fs::remove_file(skill).unwrap();
    fs::remove_file(&template).unwrap();
    reconcile(root.path(), host, 101, &store).await.unwrap();
    reconcile(root.path(), host, 102, &store).await.unwrap();
    reconcile(peer.path(), HostId([6; 32]), 103, &store)
        .await
        .unwrap();
    let (_, rows) = store.synced_home_snapshot().await.unwrap();
    assert!(!peer.path().join(HOME).join("skills/memory.md").exists());
    assert!(rows["skills/memory.md"].deleted);
    assert!(
        !peer
            .path()
            .join(HOME)
            .join("templates/auto-dream.jsonc")
            .exists()
    );
    assert!(rows["templates/auto-dream.jsonc"].deleted);
    store.shutdown().await.unwrap();
}
