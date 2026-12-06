#![cfg(target_os = "macos")]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use objc2_app_kit::NSWorkspace;
use serde_json::Value;
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(20);
const DESKTOP: &str = env!("CARGO_BIN_EXE_octoii-desktop");
static GUI: Mutex<()> = Mutex::new(());

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct ProbeTerminal<'a>(&'a Fixture, &'a str);

impl Drop for ProbeTerminal<'_> {
    fn drop(&mut self) {
        let _ = self.0.output(&["proc", "stop", self.1]);
    }
}

struct Fixture {
    scratch: TempDir,
    cli: PathBuf,
    profile: PathBuf,
    workspace: PathBuf,
    keychain: PathBuf,
}

impl Fixture {
    fn initialize() -> Self {
        let cli = PathBuf::from(
            std::env::var_os("OCTOII_NATIVE_SMOKE_CLI")
                .expect("set OCTOII_NATIVE_SMOKE_CLI to the built Octoii CLI"),
        );
        let cli = cli.canonicalize().unwrap();
        let scratch = tempfile::Builder::new()
            .prefix("ost-")
            .tempdir_in("/tmp")
            .unwrap();
        let profile = scratch.path().join("profile");
        let workspace = scratch.path().join("work with spaces");
        let keychain = scratch.path().join("Library/Keychains/fixture.keychain");
        let fixture = Self {
            scratch,
            cli,
            profile,
            workspace,
            keychain,
        };
        fs::create_dir(&fixture.workspace).unwrap();
        fs::create_dir_all(fixture.scratch.path().join("Library/Preferences")).unwrap();
        fs::create_dir_all(fixture.keychain.parent().unwrap()).unwrap();
        let password = fixture.process("/usr/bin/uuidgen").output().unwrap();
        assert!(password.status.success());
        let password = std::str::from_utf8(&password.stdout).unwrap().trim();
        for verb in ["create-keychain", "unlock-keychain"] {
            let status = fixture
                .process("/usr/bin/security")
                .args([verb, "-p", password])
                .arg(&fixture.keychain)
                .status()
                .unwrap();
            assert!(status.success(), "scratch Keychain operation failed");
        }
        fixture.run(&["init"]);
        fixture
    }

    fn process(&self, executable: impl AsRef<Path>) -> Command {
        let mut command = Command::new(executable.as_ref());
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", self.scratch.path())
            .env("CFFIXED_USER_HOME", self.scratch.path())
            .env("OCTOII_PROFILE_KEYCHAIN", &self.keychain)
            .stdin(Stdio::null());
        if let Some(lock) = std::env::var_os("OCTOII_SIPHON_LOCK") {
            command.env("OCTOII_SIPHON_LOCK", lock);
        }
        command
    }

    fn cli(&self) -> Command {
        let mut command = self.process(&self.cli);
        command.arg("--data-dir").arg(&self.profile);
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cli().args(args).output().unwrap()
    }

    fn run(&self, args: &[&str]) -> String {
        let output = self.output(args);
        assert!(
            output.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn wait_success(&self, args: &[&str]) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let output = self.output(args);
            if output.status.success() {
                return String::from_utf8(output.stdout).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            thread::sleep(Duration::from_millis(30));
        }
    }
}

#[test]
#[ignore = "launches a native Octara window and requires a GUI session"]
fn window_exports_a_real_native_artifact_and_closing_display_keeps_the_pty() {
    let _gui = GUI.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::initialize();
    let _daemon = Process(
        fixture
            .cli()
            .arg("daemon")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait_success(&["proc", "list"]);
    let session = fixture.run(&[
        "session",
        "create",
        "--workspace",
        fixture.workspace.to_str().unwrap(),
        "--title",
        "Native Stage fixture",
    ]);
    let session = session.trim();
    let proc = fixture.run(&[
        "proc",
        "spawn",
        "--session",
        session,
        "--name",
        "native-stage",
        "--",
        "/bin/sh",
        "-c",
        "printf 'live Stage fixture\\n'; IFS= read -r line",
    ]);
    let proc = proc.trim();
    let _terminal = ProbeTerminal(&fixture, "native-stage");
    let mut desktop = Process(
        fixture
            .process(DESKTOP)
            .arg("--data-dir")
            .arg(&fixture.profile)
            .arg("--daemon")
            .arg(&fixture.cli)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait_success(&["ui", "status"]);
    fixture.run(&[
        "ui",
        "open",
        "artifact",
        "--session",
        session,
        "--target",
        proc,
        "--focus",
        "false",
    ]);
    let foreground = frontmost_pid();
    fixture.run(&[
        "proc",
        "spawn",
        "--session",
        session,
        "--kind",
        "agent",
        "--name",
        "focus-probe",
        "--",
        "/bin/sh",
        "-c",
        r#""$1" --data-dir "$2" ui open artifact --session "$3" --target "$4" --focus true"#,
        "focus-probe",
        fixture.cli.to_str().unwrap(),
        fixture.profile.to_str().unwrap(),
        session,
        proc,
    ]);
    let focus_probe = fixture.run(&["proc", "wait", "focus-probe"]);
    assert!(focus_probe.contains("\"code\":0"));
    assert_eq!(
        frontmost_pid(),
        foreground,
        "an Agent open changed the foreground application"
    );
    let status = fixture.run(&["ui", "status"]);
    assert!(status.contains("\"mode\":\"standard\"") && status.contains(proc));
    let result = fixture.wait_success(&["ui", "shot", "artifact.png"]);
    let result: Value = serde_json::from_str(&result).unwrap();
    let shot = &result["Shot"];
    let image_path = PathBuf::from(shot["path"].as_str().unwrap());
    let image = image::open(image_path).unwrap().to_rgba8();
    assert_eq!(image.width(), shot["width"].as_u64().unwrap() as u32);
    assert_eq!(image.height(), shot["height"].as_u64().unwrap() as u32);
    assert!(
        image.pixels().any(|pixel| pixel != image.get_pixel(0, 0)),
        "the Artifact export must contain its rendered report"
    );
    let denied = fixture.output(&["ui", "shot", "../escape.png"]);
    assert!(!denied.status.success());
    assert!(!fixture.profile.join("escape.png").exists());
    desktop.0.kill().unwrap();
    desktop.0.wait().unwrap();
    let rows: Vec<octoii_core::ProcRecord> =
        serde_json::from_str(&fixture.run(&["proc", "list", "--session", session, "--json"]))
            .unwrap();
    assert!(
        rows.iter()
            .any(|row| row.id.to_string() == proc && row.state == octoii_core::ProcState::Running)
    );
}

#[test]
#[ignore = "launches a native WKWebView and requires a GUI session"]
fn window_browser_inspects_acts_and_closes_a_real_webkit_page() {
    use octoii_core::browser::{BrowserDiagnosticKind, BrowserHandle, BrowserReply, PageView};

    let _gui = GUI.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::initialize();
    let server = BrowserFixture::serve();
    let _daemon = Process(
        fixture
            .cli()
            .arg("daemon")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait_success(&["proc", "list"]);
    let session = fixture.run(&[
        "session",
        "create",
        "--workspace",
        fixture.workspace.to_str().unwrap(),
        "--title",
        "Browser fixture",
    ]);
    let _desktop = Process(
        fixture
            .process(DESKTOP)
            .arg("--data-dir")
            .arg(&fixture.profile)
            .arg("--daemon")
            .arg(&fixture.cli)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait_success(&["ui", "status"]);

    let handle: BrowserHandle = fixture
        .run(&[
            "browser",
            "open",
            "--client",
            "--session",
            session.trim(),
            &server.url,
        ])
        .trim()
        .parse()
        .unwrap();
    let id = handle.to_string();
    let observe = |predicate: &dyn Fn(&PageView) -> bool| {
        let deadline = Instant::now() + WAIT;
        loop {
            let output = fixture.output(&["browser", "observe", &id, "--json"]);
            if let Ok(BrowserReply::Observed(view)) = serde_json::from_slice(&output.stdout)
                && predicate(&view)
            {
                return view;
            }
            assert!(
                Instant::now() < deadline,
                "WKWebView did not produce the expected projection: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            thread::sleep(Duration::from_millis(30));
        }
    };
    let original = observe(&|view| {
        !view.state.loading && view.elements.iter().any(|row| row.name == "Run fixture")
    });
    assert_eq!(original.state.title, "Native browser fixture");
    let reference = original
        .elements
        .iter()
        .find(|row| row.name == "Run fixture")
        .unwrap()
        .reference
        .clone();
    fixture.run(&["browser", "act", &id, "click", &reference]);
    let updated = observe(&|view| {
        view.elements
            .iter()
            .any(|row| row.name == "Fixture completed")
            && view
                .diagnostics
                .iter()
                .any(|row| row.kind == BrowserDiagnosticKind::RequestFailed)
    });
    let wire = serde_json::to_string(&updated).unwrap();
    assert!(!wire.contains("fixture-cookie-secret"));
    assert!(
        updated
            .diagnostics
            .iter()
            .any(|row| row.kind == BrowserDiagnosticKind::Console)
    );
    assert!(
        updated
            .diagnostics
            .iter()
            .any(|row| row.kind == BrowserDiagnosticKind::PageError)
    );

    fs::write(fixture.workspace.join("fixture.txt"), "Uploaded fixture").unwrap();
    let input = updated
        .elements
        .iter()
        .find(|item| item.role == "file-input")
        .unwrap();
    fixture.run(&[
        "browser",
        "act",
        &id,
        "upload",
        &input.reference,
        "fixture.txt",
    ]);
    observe(&|view| {
        view.elements
            .iter()
            .any(|item| item.name == "Uploaded fixture")
    });
    assert!(
        !fixture
            .output(&[
                "browser",
                "act",
                &id,
                "upload",
                &input.reference,
                "../fixture.txt"
            ])
            .status
            .success()
    );

    let blocked = fixture.output(&["browser", "act", &id, "eval", "page.state.title", "--json"]);
    assert_eq!(blocked.status.code(), Some(2));
    let response: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    let digest = response["digest"].as_str().unwrap();
    fixture.run(&["browser", "approve-eval", &id, digest]);
    let evaluated = fixture.run(&["browser", "act", &id, "eval", "page.state.title", "--json"]);
    let BrowserReply::Acted(page) = serde_json::from_str(&evaluated).unwrap() else {
        panic!("missing Eval result")
    };
    assert_eq!(
        page.evaluation.as_deref(),
        Some("\"Native browser fixture\"")
    );
    assert_eq!(
        fixture
            .output(&["browser", "act", &id, "eval", "page.state.title"])
            .status
            .code(),
        Some(2)
    );
    assert!(
        !fixture
            .output(&["browser", "observe", &id, "--screenshot"])
            .status
            .success()
    );
    fixture.run(&["browser", "close", &id]);
    assert!(
        !fixture
            .output(&["browser", "observe", &id])
            .status
            .success()
    );
    let BrowserReply::Listed(rows) =
        serde_json::from_str(&fixture.run(&["browser", "list", "--json"])).unwrap()
    else {
        panic!("missing browser list")
    };
    assert!(rows.is_empty());

    browser_agent_lease(&fixture, session.trim(), &server.url);
}

fn browser_agent_lease(fixture: &Fixture, session: &str, url: &str) {
    let workspace = fixture.workspace.to_str().unwrap();
    let foreground = frontmost_pid();
    fixture.run(&[
        "proc",
        "spawn",
        "--session",
        session,
        "--kind",
        "agent",
        "--name",
        "browser-agent",
        "--grant-browser-open",
        "--grant-browser-read",
        "--grant-browser-act",
        "--",
        "/bin/sh",
        "-c",
        r#"
cli=$1 profile=$2 url=$3 root=$4
browser() { "$cli" --data-dir "$profile" browser "$@"; }
handle=$(browser open --client "$url") || exit 10
printf '%s\n' "$handle" > "$root/browser-handle"
while [ ! -f "$root/allow-eval-attempt" ]; do sleep 0.03; done
browser act "$handle" eval 'page.state.title' --json > "$root/agent-eval-output" 2>&1
printf '%s\n' "$?" > "$root/eval-status"
while [ ! -f "$root/allow-takeover-attempt" ]; do sleep 0.03; done
browser observe "$handle" --json > "$root/agent-observation" || exit 11
browser act "$handle" reload --json > "$root/agent-act-output" 2>&1
test "$?" = 1
"#,
        "browser-agent",
        fixture.cli.to_str().unwrap(),
        fixture.profile.to_str().unwrap(),
        url,
        workspace,
    ]);
    let _probe = ProbeTerminal(fixture, "browser-agent");
    let read = |name: &str| {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok(text) = fs::read_to_string(fixture.workspace.join(name))
                && !text.trim().is_empty()
            {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "managed Browser fixture did not produce {name}"
            );
            thread::sleep(Duration::from_millis(30));
        }
    };
    let handle = read("browser-handle");
    let handle = handle.trim();
    assert_eq!(
        frontmost_pid(),
        foreground,
        "Agent Browser open activated the desktop"
    );
    let expression = "page.state.title";
    let blocked = fixture.output(&["browser", "act", handle, "eval", expression, "--json"]);
    assert_eq!(blocked.status.code(), Some(2));
    let response: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    fixture.run(&[
        "browser",
        "approve-eval",
        handle,
        response["digest"].as_str().unwrap(),
    ]);
    fs::write(fixture.workspace.join("allow-eval-attempt"), "").unwrap();
    assert_eq!(read("eval-status").trim(), "1");
    fixture.run(&["browser", "take-control", handle]);
    fs::write(fixture.workspace.join("allow-takeover-attempt"), "").unwrap();
    let result = fixture.run(&["proc", "wait", "browser-agent"]);
    assert!(result.contains("\"code\":0"), "{result}");
    assert!(read("agent-act-output").contains("human_controlled"));
    assert!(read("agent-observation").contains("observed"));
    fixture.run(&["browser", "close", handle]);
}

struct BrowserFixture {
    url: String,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl BrowserFixture {
    fn serve() -> Self {
        const PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>Native browser fixture</title>
<button id="run">Run fixture</button><button id="state">Waiting</button>
<input id="upload" type="file" aria-label="Fixture upload"><button id="upload-result">No upload</button>
<script>
    document.cookie = 'fixture=fixture-cookie-secret';
    console.error('Cookie: fixture-cookie-secret');
    document.getElementById('run').onclick = () => {
        document.getElementById('state').textContent = 'Fixture completed';
        fetch('/missing');
        setTimeout(() => { throw new Error('fixture page error'); }, 0);
    };
    document.getElementById('upload').onchange = async event => {
        document.getElementById('upload-result').textContent = await event.target.files[0].text();
    };
</script>"#;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/fixture", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
                let mut bytes = [0; 4096];
                let Ok(count) = stream.read(&mut bytes) else {
                    continue;
                };
                let (status, body) = if bytes[..count].starts_with(b"GET /fixture ") {
                    ("200 OK", PAGE)
                } else {
                    ("404 Not Found", "missing")
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            url,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for BrowserFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn frontmost_pid() -> i32 {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .expect("a native smoke test requires a foreground application")
        .processIdentifier()
}

#[test]
#[ignore = "runs system Chrome and hands its signed evidence to a native Window"]
fn host_browser_evidence_hands_off_to_human_controlled_webkit() {
    use octoii_core::browser::{BrowserHandle, BrowserLocation, BrowserOwner, BrowserReply};

    let _gui = GUI.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::initialize();
    let server = BrowserFixture::serve();
    let _daemon = Process(
        fixture
            .cli()
            .args(["daemon", "--no-relay"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait_success(&["proc", "list"]);
    let session = fixture.run(&[
        "session",
        "create",
        "--workspace",
        fixture.workspace.to_str().unwrap(),
        "--title",
        "Browser handoff",
    ]);
    let session = session.trim();
    let source: BrowserHandle = fixture
        .run(&[
            "browser",
            "open",
            "--session",
            session,
            "--width",
            "640",
            "--height",
            "480",
            &server.url,
        ])
        .trim()
        .parse()
        .unwrap();
    let source = source.to_string();
    let deadline = Instant::now() + WAIT;
    let file_input = loop {
        let output = fixture.output(&["browser", "observe", &source, "--json"]);
        if let Ok(BrowserReply::Observed(view)) = serde_json::from_slice(&output.stdout)
            && !view.state.loading
            && view.elements.iter().any(|node| node.name == "Run fixture")
            && let Some(input) = view.elements.iter().find(|node| node.role == "file-input")
        {
            break input.reference.clone();
        }
        assert!(
            Instant::now() < deadline,
            "Host Browser did not render fixture: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        thread::sleep(Duration::from_millis(30));
    };
    fs::write(
        fixture.workspace.join("host-upload.txt"),
        "Host upload verified",
    )
    .unwrap();
    fixture.run(&[
        "browser",
        "act",
        &source,
        "upload",
        &file_input,
        "host-upload.txt",
    ]);
    let deadline = Instant::now() + WAIT;
    loop {
        let reply = fixture.run(&["browser", "observe", &source, "--json"]);
        if let BrowserReply::Observed(view) = serde_json::from_str(&reply).unwrap()
            && view
                .elements
                .iter()
                .any(|node| node.name == "Host upload verified")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Host upload did not reach the exact file input"
        );
        thread::sleep(Duration::from_millis(30));
    }
    let raw = fixture.run(&["browser", "observe", &source, "--screenshot", "--json"]);
    let BrowserReply::Observed(view) = serde_json::from_str(&raw).unwrap() else {
        panic!("missing Host Browser capture")
    };
    let shot = view
        .screenshot
        .expect("missing signed screenshot reference");
    let pointer = shot.evidence.artifact.content;
    let digest: String = pointer
        .digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let output = fixture.output(&[
        "proc",
        "read",
        &format!("{}/artifact:{digest}", pointer.origin),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let image = image::load_from_memory(&output.stdout).unwrap();
    assert_eq!((image.width(), image.height()), (shot.width, shot.height));
    // The captured evidence outlives its headless Browser lease.
    fixture.run(&["browser", "close", &source]);

    let _desktop = Process(
        fixture
            .process(DESKTOP)
            .arg("--data-dir")
            .arg(&fixture.profile)
            .arg("--daemon")
            .arg(&fixture.cli)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait_success(&["ui", "status"]);
    let target: BrowserHandle = fixture
        .run(&[
            "browser",
            "handoff",
            &shot.evidence.artifact.block.to_string(),
        ])
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let response = fixture.output(&["browser", "observe", &target.to_string(), "--json"]);
        if let Ok(BrowserReply::Observed(view)) = serde_json::from_slice(&response.stdout)
            && !view.state.loading
            && view.elements.iter().any(|node| node.name == "Run fixture")
        {
            assert_eq!(view.state.url, server.url);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Client Browser did not load the verified evidence target"
        );
        thread::sleep(Duration::from_millis(30));
    }
    let BrowserReply::Listed(rows) =
        serde_json::from_str(&fixture.run(&["browser", "list", "--json"])).unwrap()
    else {
        panic!("missing Browser list")
    };
    assert!(rows.iter().any(|row| row.handle == target
        && row.location == BrowserLocation::Client
        && row.controlled_by == BrowserOwner::Human));
    fixture.run(&["browser", "close", &target.to_string()]);
}

#[test]
#[ignore = "dispatches a trusted AppKit pointer to a real WKWebView"]
fn webkit_cite_picks_an_element_with_a_native_pointer() {
    let _gui = GUI.lock().unwrap_or_else(|error| error.into_inner());
    let temp = tempfile::tempdir().unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let program = temp.path().join("cite-smoke");
    let build = Command::new("/usr/bin/xcrun")
        .arg("swiftc")
        .arg(root.join("tests/fixtures/browser_cite.swift"))
        .arg("-o")
        .arg(&program)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let result = Command::new(program)
        .arg(root.join("src/macos/octoii-browser-bridge.js"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
