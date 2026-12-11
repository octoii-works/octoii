#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use octoii_core::KernelEvent;
use octoii_daemon::Daemon;
use octoii_runtime::{Clock, LocalNode};
use serde_json::{Value, json};

async fn run_cli(home: &Path, args: &[&str]) -> Output {
    let mut full_args = vec!["--home".to_string(), home.display().to_string()];
    full_args.extend(args.iter().map(|s| (*s).to_string()));
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_octoii"))
            .env_remove("OCTOII_HOME")
            .args(&full_args)
            .output()
            .expect("failed to invoke octoii binary")
    })
    .await
    .expect("spawn_blocking failed")
}

fn parse_stdout_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "expected CLI success, status={:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "failed to parse CLI stdout as JSON: {err}\nstdout={}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[tokio::test]
async fn cli_e2e_exercises_all_daemon_rpcs_and_ndjson_events() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let home_dir = root.join("node");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        workspace.join("notes.txt"),
        "alpha\nbeta\ngamma\ndelta\nepsilon\n",
    )
    .unwrap();

    let node = LocalNode::open(&home_dir).unwrap();
    let expected_node_id = node.node_id().to_string();
    let daemon = Daemon::start_with_clock(node, Clock::fixed(1_700_000_000_000))
        .await
        .unwrap();

    // 1. node info & node metrics
    let node_info = parse_stdout_json(&run_cli(&home_dir, &["node", "info"]).await);
    assert_eq!(node_info["node_id"], json!(expected_node_id));

    let node_metrics = parse_stdout_json(&run_cli(&home_dir, &["node", "metrics"]).await);
    assert!(node_metrics["uptime_ms"].is_u64());

    // 2. session create -> session list -> session get -> session fs-read -> archive -> reopen
    let ws_str = workspace.to_str().unwrap();
    let created = parse_stdout_json(
        &run_cli(
            &home_dir,
            &["session", "create", "--title", "cli-e2e", "--root", ws_str],
        )
        .await,
    );
    let sid = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["status"], json!("active"));
    assert_eq!(created["rev"], json!(1));

    let sessions = parse_stdout_json(&run_cli(&home_dir, &["session", "list"]).await);
    assert!(
        sessions
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == json!(sid))
    );

    let fetched = parse_stdout_json(&run_cli(&home_dir, &["session", "get", &sid]).await);
    assert_eq!(fetched["id"], json!(sid));

    let slice = parse_stdout_json(
        &run_cli(
            &home_dir,
            &[
                "session",
                "fs-read",
                &sid,
                "notes.txt",
                "--start-line",
                "2",
                "--max-lines",
                "2",
            ],
        )
        .await,
    );
    assert_eq!(slice["start_line"], json!(2));
    assert_eq!(slice["total_lines"], json!(5));
    assert_eq!(slice["truncated"], json!(true));
    assert_eq!(slice["content"], json!("beta\ngamma\n"));

    let archived = parse_stdout_json(
        &run_cli(
            &home_dir,
            &["session", "archive", &sid, "--expected-rev", "1"],
        )
        .await,
    );
    assert_eq!(archived["status"], json!("archived"));
    assert_eq!(archived["rev"], json!(2));

    let reopened = parse_stdout_json(
        &run_cli(
            &home_dir,
            &["session", "reopen", &sid, "--expected-rev", "2"],
        )
        .await,
    );
    assert_eq!(reopened["status"], json!("active"));
    assert_eq!(reopened["rev"], json!(3));

    // 3. artifact put -> artifact stat -> artifact list -> artifact get (--out and raw stdout)
    let payload_path = root.join("artifact.bin");
    let raw_bytes: Vec<u8> = vec![0x00, 0x01, 0x7f, 0x80, 0xfe, 0xff, b'o', b'k', b'\n', 0x00];
    fs::write(&payload_path, &raw_bytes).unwrap();
    let payload_str = payload_path.to_str().unwrap();

    let put_meta = parse_stdout_json(
        &run_cli(
            &home_dir,
            &[
                "artifact",
                "put",
                &sid,
                payload_str,
                "--mime",
                "application/octet-stream",
                "--name",
                "artifact.bin",
                "--idempotency-key",
                "art-e2e-1",
            ],
        )
        .await,
    );
    let hash_hex = put_meta["hash_hex"].as_str().unwrap().to_string();
    assert_eq!(put_meta["size_bytes"], json!(raw_bytes.len()));
    assert_eq!(put_meta["name"], json!("artifact.bin"));

    let stat_meta =
        parse_stdout_json(&run_cli(&home_dir, &["artifact", "stat", &sid, &hash_hex]).await);
    assert_eq!(stat_meta, put_meta);

    let art_list = parse_stdout_json(&run_cli(&home_dir, &["artifact", "list", &sid]).await);
    assert_eq!(art_list.as_array().unwrap().len(), 1);
    assert_eq!(art_list[0]["hash_hex"], json!(hash_hex));

    let downloaded_path = root.join("downloaded.bin");
    let downloaded_str = downloaded_path.to_str().unwrap();
    let get_out_meta = parse_stdout_json(
        &run_cli(
            &home_dir,
            &["artifact", "get", &sid, &hash_hex, "--out", downloaded_str],
        )
        .await,
    );
    assert_eq!(get_out_meta["hash_hex"], json!(hash_hex));
    assert_eq!(fs::read(&downloaded_path).unwrap(), raw_bytes);

    let get_raw = run_cli(&home_dir, &["artifact", "get", &sid, &hash_hex]).await;
    assert!(get_raw.status.success());
    assert_eq!(get_raw.stdout, raw_bytes);

    // 4. ask open -> ask list -> ask reply
    let digest_hex = "42".repeat(32);
    let opened_ask = parse_stdout_json(
        &run_cli(
            &home_dir,
            &[
                "ask",
                "open",
                "--session",
                &sid,
                "--kind",
                "confirm",
                "--summary",
                "Approve deployment?",
                "--digest",
                &digest_hex,
                "--choice",
                "allow",
                "--choice",
                "deny",
                "--idempotency-key",
                "ask-e2e-1",
            ],
        )
        .await,
    );
    let ask_id = opened_ask["request"]["id"].as_str().unwrap().to_string();
    assert_eq!(opened_ask["status"], json!("pending"));

    let pending_asks =
        parse_stdout_json(&run_cli(&home_dir, &["ask", "list", "--session", &sid]).await);
    assert_eq!(pending_asks.as_array().unwrap().len(), 1);
    assert_eq!(pending_asks[0]["request"]["id"], json!(ask_id));

    let replied_ask = parse_stdout_json(
        &run_cli(
            &home_dir,
            &[
                "ask",
                "reply",
                &ask_id,
                "--digest",
                &digest_hex,
                "--answer",
                "allow",
                "--idempotency-key",
                "reply-e2e-1",
            ],
        )
        .await,
    );
    assert_eq!(replied_ask["status"], json!("replied"));
    assert_eq!(replied_ask["resolution"]["answer"], json!("allow"));

    let pending_after =
        parse_stdout_json(&run_cli(&home_dir, &["ask", "list", "--session", &sid]).await);
    assert!(pending_after.as_array().unwrap().is_empty());

    let all_asks = parse_stdout_json(
        &run_cli(&home_dir, &["ask", "list", "--session", &sid, "--all"]).await,
    );
    assert_eq!(all_asks.as_array().unwrap().len(), 1);

    // 5. proc list & proc send -> queue list -> queue cancel -> queue clear
    let procs =
        parse_stdout_json(&run_cli(&home_dir, &["proc", "list", "--session", &sid]).await);
    assert!(procs.as_array().unwrap().is_empty());

    let queued = parse_stdout_json(
        &run_cli(
            &home_dir,
            &[
                "proc",
                "send",
                "--session",
                &sid,
                "--mode",
                "steer",
                "--idempotency-key",
                "send-e2e-1",
                "first queued task",
            ],
        )
        .await,
    );
    let item_id = queued["id"].as_str().unwrap().to_string();
    assert_eq!(queued["status"], json!("queued"));
    assert_eq!(queued["mode"], json!("steer"));

    let queue_items =
        parse_stdout_json(&run_cli(&home_dir, &["queue", "list", &sid]).await);
    assert_eq!(queue_items.as_array().unwrap().len(), 1);
    assert_eq!(queue_items[0]["id"], json!(item_id));

    let cancelled =
        parse_stdout_json(&run_cli(&home_dir, &["queue", "cancel", &sid, &item_id]).await);
    assert_eq!(cancelled["status"], json!("cancelled"));

    let queue_pending_after =
        parse_stdout_json(&run_cli(&home_dir, &["queue", "list", &sid]).await);
    assert!(queue_pending_after.as_array().unwrap().is_empty());

    let _queued_second = parse_stdout_json(
        &run_cli(
            &home_dir,
            &["proc", "send", "--session", &sid, "second queued task"],
        )
        .await,
    );
    let cleared = parse_stdout_json(&run_cli(&home_dir, &["queue", "clear", &sid]).await);
    assert_eq!(cleared["cleared"], json!(1));

    // 6. events watch --after-seq 0 --limit 3 outputs 3 valid NDJSON lines and exits cleanly
    let watch_out = run_cli(
        &home_dir,
        &[
            "events",
            "watch",
            "--after-seq",
            "0",
            "--session",
            &sid,
            "--limit",
            "3",
        ],
    )
    .await;
    assert!(
        watch_out.status.success(),
        "events watch failed: {}",
        String::from_utf8_lossy(&watch_out.stderr)
    );
    let watch_text = String::from_utf8(watch_out.stdout).unwrap();
    let lines: Vec<&str> = watch_text.lines().collect();
    assert_eq!(lines.len(), 3, "expected 3 NDJSON lines, got: {watch_text:?}");
    let mut seqs = Vec::new();
    for line in lines {
        let ev: KernelEvent = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("invalid NDJSON KernelEvent line `{line}`: {err}"));
        assert_eq!(ev.session_id.map(|id| id.to_string()).as_deref(), Some(sid.as_str()));
        seqs.push(ev.seq);
    }
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));

    let deleted = parse_stdout_json(
        &run_cli(
            &home_dir,
            &["session", "delete", &sid, "--expected-rev", "3"],
        )
        .await,
    );
    assert_eq!(deleted["status"], json!("deleted"));

    daemon.shutdown().await;
}

#[tokio::test]
async fn cli_e2e_offline_home_config_and_check_blocks_and_redacts_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let profile_root = fs::canonicalize(tmp.path()).unwrap();
    let home_dir = profile_root.join("home");
    fs::create_dir_all(home_dir.join("skills/alpha")).unwrap();
    fs::create_dir_all(home_dir.join("memory/work")).unwrap();

    fs::write(
        home_dir.join("octoii.jsonc"),
        r#"{
            // Synced configuration
            "proxy": { "url": "https://sync.example.com", "timeout_ms": 5000 },
            "tags": ["base"],
        }"#,
    )
    .unwrap();
    fs::write(
        profile_root.join("local.jsonc"),
        r#"{
            // Local override
            "proxy": { "url": "http://127.0.0.1:7890" },
            "tags": ["local"],
        }"#,
    )
    .unwrap();
    fs::write(home_dir.join("skills/alpha/SKILL.md"), "# Alpha\n").unwrap();
    fs::write(home_dir.join("memory/work/deploy.md"), "# Deploy\n").unwrap();
    fs::write(home_dir.join("MEMORY.md"), "# Index\n- rust\n").unwrap();

    // 7a. Offline home config (no daemon running)
    let cfg = parse_stdout_json(&run_cli(&profile_root, &["home", "config"]).await);
    assert_eq!(
        cfg,
        json!({
            "proxy": { "url": "http://127.0.0.1:7890", "timeout_ms": 5000 },
            "tags": ["local"]
        })
    );
    assert!(!profile_root.join("octoii.sock").exists());
    assert!(!profile_root.join("identity.key").exists());

    // 7b. Offline home check (clean)
    let check_ok = parse_stdout_json(&run_cli(&profile_root, &["home", "check"]).await);
    assert_eq!(check_ok["ok"], json!(true));
    assert_eq!(check_ok["secret_findings"], json!([]));
    assert_eq!(check_ok["skills"], json!(["skills/alpha/SKILL.md"]));
    assert_eq!(
        check_ok["memory_topics"],
        json!(["memory/work/deploy.md"])
    );
    assert_eq!(
        check_ok["memory_index"],
        json!({
            "present": true,
            "lines": 2,
            "bytes": "# Index\n- rust\n".len(),
            "truncated": false
        })
    );

    // 7c. Write a plaintext secret and verify non-zero exit + structured findings + ZERO secret echo
    let leaked_secret = "sk-proj-abcdefghijklmnopqrstuvwxyz012345";
    fs::write(
        profile_root.join("local.jsonc"),
        format!("{{\n  \"openai_key\": \"{leaked_secret}\"\n}}\n"),
    )
    .unwrap();

    let check_fail = run_cli(&profile_root, &["home", "check"]).await;
    assert!(
        !check_fail.status.success(),
        "home check must exit non-zero when plaintext secrets exist"
    );
    let fail_stdout = String::from_utf8_lossy(&check_fail.stdout);
    let fail_stderr = String::from_utf8_lossy(&check_fail.stderr);
    assert!(!fail_stdout.contains(leaked_secret));
    assert!(!fail_stderr.contains(leaked_secret));

    let fail_json: Value = serde_json::from_str(&fail_stdout).unwrap();
    assert_eq!(fail_json["ok"], json!(false));
    assert_eq!(
        fail_json["secret_findings"],
        json!([
            {
                "file": "local.jsonc",
                "line": 2,
                "kind": "sk_api_key"
            }
        ])
    );

    let cfg_fail = run_cli(&profile_root, &["home", "config"]).await;
    assert!(!cfg_fail.status.success());
    assert!(!String::from_utf8_lossy(&cfg_fail.stdout).contains(leaked_secret));
    assert!(!String::from_utf8_lossy(&cfg_fail.stderr).contains(leaked_secret));
}
