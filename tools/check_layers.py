#!/usr/bin/env python3
"""Check Octoii's architecture, native build boundaries, and source conventions."""

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
IOS_LIBRARIES = (
    "octoii-core", "octoii-protocol", "octoii-storage", "octoii-client",
    "octoii-runtime", "octoii-host", "octoii-ui", "octoii-ios",
)
CORE_PACKAGES = {"octoii-core"}
HOST_PACKAGES = {"octoii-cli", "octoii-daemon", "octoii-host"}
ARCHIVED_PACKAGES = {"octoii-shell", "octoii-wire"}
WORKSPACE_EDGES = {
    "siphon-sdk": set(),
    "octoii-core": set(),
    "octoii-sandbox": set(),
    "octoii-script": set(),
    "octoii-protocol": {"octoii-core"},
    "octoii-storage": {"siphon-sdk"},
    "octoii-exec-proto": {"octoii-sandbox"},
    "octoii-client": {"octoii-core", "octoii-protocol", "octoii-storage"},
    "octoii-runtime": {"octoii-core", "octoii-protocol", "octoii-storage"},
    "octoii-host": {"octoii-core", "octoii-protocol", "octoii-client", "octoii-runtime"},
    "octoii-daemon": {
        "octoii-core", "octoii-protocol", "octoii-storage", "octoii-runtime",
        "octoii-sandbox", "octoii-exec-proto", "octoii-script",
    },
    "octoii-cli": {"octoii-core", "octoii-protocol", "octoii-client", "octoii-runtime"},
    "octoii-ui": {"octoii-core", "octoii-protocol", "octoii-host"},
    "octoii-desktop": {"octoii-host", "octoii-ui"},
    "octoii-ios": {"octoii-host", "octoii-ui"},
}
NATIVE_LAUNCHERS = ("octoii-desktop", "octoii-ios")
UI_PACKAGES = ("octoii-ui", *NATIVE_LAUNCHERS)
HEADLESS_PACKAGES = tuple(name for name in WORKSPACE_EDGES if name not in UI_PACKAGES)
PORTABLE_UI_DEPS = WORKSPACE_EDGES["octoii-ui"] | {
    "octara", "octara-ui", "octara-headless", "octara-native", "octara-markdown",
    "octara-tui", "octara-modules",
}
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
MACOS = "aarch64-apple-darwin"
IOS = "aarch64-apple-ios"
LINUX = "aarch64-unknown-linux-gnu"
GPU_FALLBACKS = {"wgpu", "naga", "winit"}
HARNESS_PACKAGES = {"octoii-harness", "agent-client-protocol"}
HARNESS_CRATES = {f"octoii-harness-{suffix}" for suffix in ("core", "codex", "claude")}
EDGE = "wasm32-unknown-unknown"
HARNESS_SYMBOL = re.compile(r"octoii_harness|agent_client_protocol")

# OS interfaces used directly belong at host boundaries. Their platform support
# inside portable dependencies, such as libc behind getrandom, is allowed.
OS_INTERFACES = {
    "appkit", "block2", "cocoa", "core-foundation", "dispatch", "dispatch2", "gtk",
    "gtk4", "libc", "metal", "nix", "objc", "objc2", "portable-pty", "rustix",
    "security-framework", "uikit", "wayland-client", "winapi", "windows", "x11", "xcb",
}
UI_FRAMEWORKS = {
    "appkit", "cocoa", "egui", "gtk", "gtk4", "iced", "objc2-app-kit", "objc2-ui-kit",
    "octara", "slint", "uikit", *GPU_FALLBACKS,
}
BROWSER_ENGINES = {
    "chrome-devtools", "chromium", "chromiumoxide", "fantoccini", "headless-chrome",
    "octoii-browser",
}

# Recognize calls and function references to ambient clocks and local timezone
# discovery. Explicit timestamps, bundled zones and injected Clock are valid.
AMBIENT_TIME = re.compile(
    r"\b(?:Date|Instant|Local|SystemTime|Timestamp|Utc|Zoned)\s*::\s*(?:now|today)\b"
    r"|\bOffsetDateTime\s*::\s*now_(?:utc|local)\b"
    r"|\b(?:Instant|SystemTime)\s*::\s*elapsed\b|\.\s*elapsed\s*\("
    r"|\b(?:TimeZone\s*::\s*(?:get|system|try_system)|tz\s*::\s*db)\b"
    r"|\bTimeZoneDatabase\s*::\s*from_env\b"
    r"|\b(?:clock_gettime|gettimeofday|GetSystemTime(?:AsFileTime)?)\s*\("
)

# Remove comments and Rust string/character literals before checking source.
RUST_NON_CODE = re.compile(
    r"/\*|//[^\n]*|\b(?:br|cr|r)(?P<hashes>\#*)\".*?\"(?P=hashes)"
    r'|"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\\n])\'',
    re.DOTALL,
)


def run(*command):
    result = subprocess.run(command, cwd=ROOT, text=True, capture_output=True)
    if result.returncode:
        detail = result.stderr.strip() or result.stdout.strip()
        raise RuntimeError(f"{' '.join(command)} failed\n{detail}")
    return result.stdout


def in_family(name, families):
    return any(name == family or name.startswith(f"{family}-") for family in families)


def tree(target, packages=(), *, edges="normal,build", features=()):
    selection = [arg for name in packages for arg in ("--package", name)] or ["--workspace"]
    output = run(
        "cargo", "tree", "--locked", "--quiet", "--target", target, "--edges", edges,
        "--prefix", "none", "--format", "{p}", *selection, *features,
    )
    return {line.split()[0] for line in output.splitlines() if line.strip()}


def reject(errors, context, packages):
    if packages:
        errors.append(f"{context} contains forbidden packages: {', '.join(sorted(packages))}")


def locked_packages():
    lockfile = (ROOT / "Cargo.lock").read_text(encoding="utf-8")
    # Cargo writes each name/source as a single-line quoted field. Inspect all
    # lock entries, including optional packages omitted from the default graphs.
    entries = re.findall(r"^\[\[package\]\]\n(.*?)(?=^\[|\Z)", lockfile, re.MULTILINE | re.DOTALL)
    return [
        dict(re.findall(r'^(name|source|version) = "([^"\n]+)"$', entry, re.MULTILINE))
        for entry in entries
    ]


def private_siphon(source):
    return bool(source and source.startswith("git+") and
                re.search(r"/devxiyang/siphon(?:\.git)?(?:[/?#]|$)", source, re.IGNORECASE))


def check_engine_pins(errors, packages, *, check_private):
    architecture_path = ROOT / "docs/ARCHITECTURE.md"
    architecture = architecture_path.read_text(encoding="utf-8") if architecture_path.exists() else ""
    for engine in ("siphon",):
        if not check_private:
            continue
        if not architecture:
            continue
        url = f"ssh://git@github.com/devxiyang/{engine}.git"
        coordinate = re.search(
            rf"`{engine}` at `([0-9a-f]{{40}})` from `{re.escape(url)}`",
            architecture,
        )
        if coordinate is None:
            errors.append(f"docs/ARCHITECTURE.md is missing the canonical {engine} Git coordinate")
            continue
        revision, = coordinate.groups()
        expected = f"git+{url}?rev={revision}#{revision}"
        entries = [
            entry for entry in packages
            if (in_family(entry["name"], {engine}) and entry["name"] != "siphon-sdk")
            or f"/devxiyang/{engine}.git" in entry.get("source", "")
        ]
        if not any(entry["name"] == engine for entry in entries):
            errors.append(f"Cargo.lock is missing the {engine} package")
        mismatches = [
            f"{entry['name']} ({entry.get('source', 'local path')})"
            for entry in entries if entry.get("source") != expected
        ]
        if mismatches:
            errors.append(
                f"Cargo.lock must resolve all {engine} packages from {expected}\n"
                f"  Found {', '.join(sorted(mismatches))}"
            )
    for entry in packages:
        if entry["name"].startswith("octara") and (
            entry.get("source") != CRATES_IO or entry.get("version") != "0.8.1"
        ):
            errors.append(f"Cargo.lock must resolve {entry['name']} 0.8.1 from crates.io")
    reject(errors, "embedded browser dependencies", {
        entry["name"] for entry in packages
        if in_family(entry["name"].replace("_", "-"), BROWSER_ENGINES)
    })
    for adapter in sorted(HARNESS_CRATES):
        matches = [package for package in packages if package["name"] == adapter]
        if len(matches) != 1 or matches[0].get("version") != "0.0.2" or matches[0].get("source") != CRATES_IO:
            errors.append(f"Cargo.lock must resolve {adapter} 0.0.2 from crates.io")


def check_workspace(errors, require_public_storage):
    metadata = json.loads(run("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"))
    workspace = {package["name"]: package for package in metadata["packages"]}
    reject(errors, "unclassified workspace packages", workspace.keys() - WORKSPACE_EDGES.keys())
    for name, allowed in WORKSPACE_EDGES.items():
        if name not in workspace:
            errors.append(f"workspace is missing {name}")
            continue
        direct = {
            dep["name"] for dep in workspace[name]["dependencies"]
            if dep["kind"] != "dev" and dep["name"] in workspace
        }
        reject(errors, f"{name} workspace production edges", direct - allowed)
    sdk_path = str(Path(workspace["siphon-sdk"]["manifest_path"]).parent)
    if not any(
        dep["name"] == "siphon-sdk" and dep.get("path") == sdk_path
        and dep["kind"] is None and not dep["optional"] and dep["target"] is None
        for dep in workspace["octoii-storage"]["dependencies"]
    ):
        errors.append("octoii-storage must use the workspace siphon-sdk volume contract")
    if require_public_storage:
        remaining = {
            f"{package['name']} -> {dep['name']}"
            for package in workspace.values()
            for dep in package["dependencies"]
            if private_siphon(dep.get("source"))
            or (in_family(dep["name"], {"siphon"}) and
                (package["name"], dep["name"]) != ("octoii-storage", "siphon-sdk"))
        }
        reject(errors, "Slice 3 workspace manifests", remaining)
    reject(errors, "archived workspace packages", workspace.keys() & ARCHIVED_PACKAGES)
    reject(errors, "headless workspace manifests", {
        f"{name} -> {dep['name']}"
        for name in HEADLESS_PACKAGES
        for dep in workspace[name]["dependencies"]
        if dep["name"].startswith("octara") or in_family(dep["name"], UI_FRAMEWORKS)
    })
    ui = workspace["octoii-ui"]["dependencies"]
    reject(errors, "portable UI manifest", {
        dep["name"] for dep in ui
        if (dep["name"], dep["kind"]) != ("octara-inspect", "dev")
        and (dep["kind"] is not None or dep["name"] not in PORTABLE_UI_DEPS)
    })
    for dep in ui:
        if dep["name"] == "octara-modules" and (
            dep["uses_default_features"] or "platform" in dep["features"]
        ):
            errors.append("octoii-ui must use portable octara-modules")
    for directory in ("crates/octoii-shell", "crates/octoii-wire"):
        if (ROOT / directory).exists():
            errors.append(f"{directory} is outside the active workspace")
    for name in ("octoii-core", "octoii-protocol", "octoii-runtime"):
        direct = workspace[name]["dependencies"]
        reject(errors, f"{name} manifest", {
            dep["name"] for dep in direct
            if in_family(dep["name"], OS_INTERFACES)
            and not (
                name == "octoii-runtime"
                and dep["name"] in {"core-foundation", "security-framework"}
                and dep["optional"]
                and dep["target"] == 'cfg(target_os = "macos")'
            )
        })

    runtime_features = workspace["octoii-runtime"]["features"]
    keychain_dependencies = {"dep:core-foundation", "dep:security-framework"}
    if (
        set(runtime_features.get("os-keychain", [])) != keychain_dependencies
        or "os-keychain" in runtime_features.get("default", [])
        or any(
            keychain_dependencies.intersection(dependencies)
            for feature, dependencies in runtime_features.items()
            if feature != "os-keychain"
        )
    ):
        errors.append("Runtime Keychain APIs must require the explicit macOS os-keychain feature.")

    removed_sandbox_features = workspace["octoii-sandbox"]["features"].keys() & {
        "remote", "signed-approval",
    }
    if removed_sandbox_features:
        errors.append(f"Sandbox still advertises removed features: {sorted(removed_sandbox_features)}")

    daemon = workspace["octoii-daemon"]
    optional = {
        dep["name"] for dep in daemon["dependencies"]
        if dep["name"] in HARNESS_CRATES and dep["optional"] and dep["kind"] is None
        and dep.get("path") is None and dep.get("source") == "registry+https://github.com/rust-lang/crates.io-index"
    }
    if optional != HARNESS_CRATES:
        errors.append("the daemon must declare all external Harness crates as optional crates.io dependencies")
    harness_feature = {f"dep:{crate}" for crate in HARNESS_CRATES | {"agent-client-protocol", "tokio-util"}}
    if set(daemon["features"].get("harnesses", [])) != harness_feature:
        errors.append("the daemon harnesses feature must explicitly enable its adapters and ACP SDK")


def rust_code(source):
    """Blank literals and comments while preserving offsets for diagnostics."""
    end = 0
    pieces = []
    while match := RUST_NON_CODE.search(source, end):
        pieces.append(source[end:match.start()])
        end = match.end()
        if match.group() == "/*":
            depth = 1
            for delimiter in re.finditer(r"/\*|\*/", source[end:]):
                depth += 1 if delimiter.group() == "/*" else -1
                if depth == 0:
                    end += delimiter.end()
                    break
            else:
                end = len(source)
        pieces.append(re.sub(r"[^\n]", " ", source[match.start():end]))
    pieces.append(source[end:])
    return "".join(pieces)


def check_harness_syscalls(errors):
    tools_path = ROOT / "docs/TOOLS.md"
    harness_path = ROOT / "docs/HARNESS.md"
    if not (tools_path.exists() and harness_path.exists()):
        return
    tools = tools_path.read_text(encoding="utf-8")
    families = {
        family: set(re.findall(r"`([a-z_]+)`", verbs))
        for family, verbs in re.findall(r"^\| `([a-z]+)` \| ([^|]+) \|", tools, re.MULTILINE)
    }
    harness = harness_path.read_text(encoding="utf-8")
    for family, verb in re.findall(r"`([a-z]+)\.([a-z_]+)", harness):
        if family in families and verb not in families[family]:
            errors.append(f"HARNESS.md references an unknown syscall: {family}.{verb}")


def check_ambient_clock(errors):
    portable = [
        *(ROOT / "crates/octoii-core/src").rglob("*.rs"),
        *(ROOT / "crates/octoii-protocol/src").rglob("*.rs"),
    ]
    sources = [(path, rust_code(path.read_text(encoding="utf-8"))) for path in portable]
    sources.extend(production_sources(ROOT / "crates/octoii-daemon/src"))
    for path, source in sorted(sources):
        for call in AMBIENT_TIME.finditer(source):
            line = source.count("\n", 0, call.start()) + 1
            errors.append(
                f"{path.relative_to(ROOT)}:{line} uses ambient time ({call.group().strip()}). "
                "Pass an explicit timestamp or clock from the host boundary."
            )


TEST_MODULE = re.compile(
    r"#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\s*,[^\n]*\))\s*\)\s*\]\s*"
    r"(?:pub\s*(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*([;{])"
)


def workspace_source_roots():
    return sorted(ROOT.glob("crates/*/src")) + sorted(ROOT.glob("apps/*/src"))


def production_sources(root):
    sources = {path: rust_code(path.read_text(encoding="utf-8")) for path in root.rglob("*.rs")}
    test_paths = set()
    for path, source in sources.items():
        base = path.parent if path.name in {"lib.rs", "main.rs", "mod.rs"} else path.with_suffix("")
        for test in TEST_MODULE.finditer(source):
            if test.group(2) == ";":
                module = base / test.group(1)
                test_paths.add(module)
                test_paths.add(module.with_suffix(".rs"))

    for path, source in sources.items():
        if path in test_paths or any(parent in test_paths for parent in path.parents):
            continue
        chunks = []
        start = 0
        for test in TEST_MODULE.finditer(source):
            if test.start() < start or test.group(2) != "{":
                continue
            depth = 1
            for brace in re.finditer(r"[{}]", source[test.end():]):
                depth += 1 if brace.group() == "{" else -1
                if depth == 0:
                    end = test.end() + brace.end()
                    break
            else:
                end = len(source)
            chunks.append(source[start:test.start()])
            chunks.append(re.sub(r"[^\n]", " ", source[test.start():end]))
            start = end
        chunks.append(source[start:])
        yield path, "".join(chunks)


def check_file_lengths(errors):
    commands = ROOT / "apps/octoii-cli/src/commands"
    for root in workspace_source_roots():
        for path, source in production_sources(root):
            limit = 500 if commands in path.parents else 1200
            if sum(bool(line.strip()) for line in source.splitlines()) > limit:
                errors.append(f"{path.relative_to(ROOT)} exceeds {limit} production source lines.")


def check_host_hygiene(errors):
    host = ROOT / "crates/octoii-host/src"
    forbidden = re.compile(r"\b(?:new_current_thread|Command\s*::\s*new)\b")
    for path, source in production_sources(host):
        for match in forbidden.finditer(source):
            line = source.count("\n", 0, match.start()) + 1
            errors.append(
                f"{path.relative_to(ROOT)}:{line} must use the shared HostRuntime and direct RPC."
            )


def check_headless_boundaries(errors):
    retired_paths = (
        "crates/octoii-core/src/block.rs", "crates/octoii-core/src/browser.rs",
        "crates/octoii-core/src/memory.rs", "crates/octoii-protocol/src/browser.rs",
        "crates/octoii-protocol/src/scene.rs", "crates/octoii-protocol/src/window.rs",
        "crates/octoii-daemon/src/browser", "crates/octoii-daemon/src/display.rs",
        "crates/octoii-daemon/src/exec/memory.rs", "crates/octoii-daemon/src/rpc/window",
        "crates/octoii-daemon/src/store/memory.rs", "crates/octoii-daemon/src/store/window_scenes.rs",
        "crates/octoii-daemon/src/worktree/repo_fingerprint.rs", "crates/octoii-host/src/browser",
        "apps/octoii-cli/src/commands/browser.rs", "apps/octoii-cli/src/commands/memory.rs",
        "apps/octoii-cli/src/commands/window.rs",
    )
    for relative in retired_paths:
        if (ROOT / relative).exists():
            errors.append(f"{relative} restores a retired subsystem.")

    retired_symbols = re.compile(
        r"\b(?:Window(?:Service|Mount|Snapshot|Action|Actions|Command|Credential|Channel|"
        r"Request|Response|Result|Ticket|Error)|DisplayPort|MountedBlock|PaneRef|"
        r"Block(?:Id|Kind|Placement|Ref|Target)|PaintedCapture|HostScene|ScenePacket|SceneRouter|"
        r"OpenView|CaptureView|CapturePreview|"
        r"ViewerId|ViewerRole|HostBrowser\w*|HostChrome\w*|Chrome\w*|Chromium\w*|"
        r"Browser(?:Service|Port|Request|Reply|Command|Handle|Evidence|Owner|Read|Open|Act)|PortLeasePool|"
        r"Memory(?:Scope|Request|Reply|Draft|Summary|Note|Maintenance)|RepoFingerprint|"
        r"(?:Read|Write|Create|Get|List|Search|Update|Delete|ArchiveExpired)Memory|"
        r"Memory(?:Create|Read|List|Search|Update|Delete|Archive))\b"
        r"|\b(?:Scoped)?Volume\s*::\s*Memory\b"
        r"|\b(?:Capability|Operation|Syscall(?:Request|Reply)?|Settings(?:Request|Query|Reply))\s*::\s*Memory\b"
        r"|\b(?:mod|struct|enum|type)\s+Memory\b"
    )
    terminal_adapter = ROOT / "crates/octoii-daemon/src/exec/drivers/terminal.rs"
    native_terminal_types = re.compile(r"\boctoii_term\s*::\s*Viewer(?:Id|Role)\b")
    headless_packages = {
        "octoii-core", "octoii-protocol", "octoii-storage", "octoii-runtime",
        "octoii-client", "octoii-daemon", "octoii-host", "octoii-cli",
    }
    for root in workspace_source_roots():
        if root.parent.name not in headless_packages:
            continue
        for path, source in production_sources(root):
            if path == terminal_adapter:
                source = native_terminal_types.sub(
                    lambda match: re.sub(r"[^\n]", " ", match.group()), source,
                )
            for match in retired_symbols.finditer(source):
                line = source.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{path.relative_to(ROOT)}:{line} restores retired symbol {match.group()}."
                )


def check_daemon_ownership(errors):
    resident_root_lock = re.compile(
        r"(?:Rc|Arc)\s*<\s*(?:\w+::)*(?:Mutex|RwLock)\s*<\s*"
        r"(?:State|ExecContext|ExecFields|ProcManager)\b"
        r"|\bWeak\s*<\s*(?:\w+::)*ProcManager\b"
    )
    for path, source in production_sources(ROOT / "crates/octoii-daemon/src"):
        for match in resident_root_lock.finditer(source):
            line = source.count("\n", 0, match.start()) + 1
            errors.append(f"{path.relative_to(ROOT)}:{line} retains a coarse resident lock or service back-edge.")


def check_versioned_persistence(errors):
    protocol = ROOT / "crates/octoii-protocol/src/rpc.rs"
    if not re.search(r"^const FRAME_REVISION: u8 = 1;$", rust_code(protocol.read_text(encoding="utf-8")), re.MULTILINE):
        errors.append("Octoii RPC must preserve FRAME_REVISION = 1")
    paths = [
        ROOT / "crates/octoii-client/src/projection.rs",
        *(ROOT / "crates/octoii-runtime/src").rglob("*.rs"),
        *(ROOT / "crates/octoii-daemon/src/store").rglob("*.rs"),
    ]
    raw_postcard = re.compile(r"\bpostcard\s*::\s*(?:to_stdvec|from_bytes|take_from_bytes)\b")
    for path in sorted(paths):
        source = path.read_text(encoding="utf-8")
        for call in raw_postcard.finditer(rust_code(source)):
            line = source.count("\n", 0, call.start()) + 1
            errors.append(
                f"{path.relative_to(ROOT)}:{line} uses unversioned postcard persistence. "
                "Use octoii_storage::codec."
            )


def check_no_path_attrs(errors):
    path_attribute = re.compile(r"#\s*\[\s*path\s*=")
    for root in workspace_source_roots():
        for path in sorted(root.rglob("*.rs")):
            source = path.read_text(encoding="utf-8")
            for attr in path_attribute.finditer(rust_code(source)):
                line = source.count("\n", 0, attr.start()) + 1
                errors.append(f"{path.relative_to(ROOT)}:{line} must use standard Rust modules.")


def check_no_raw_link_ffi(errors, packages):
    raw_link = re.compile(r"#\s*\[\s*link\s*\(\s*name\s*=")
    for package in packages:
        for path in sorted((ROOT / "crates" / package / "src").rglob("*.rs")):
            source = path.read_text(encoding="utf-8")
            for attr in raw_link.finditer(rust_code(source)):
                line = source.count("\n", 0, attr.start()) + 1
                errors.append(f"{path.relative_to(ROOT)}:{line} links a native framework directly.")


def check_graphs(errors):
    headless = tree("all", HEADLESS_PACKAGES, edges="normal,build,dev", features=("--all-features",))
    reject(errors, "headless dependency graphs", {
        name for name in headless if name.startswith("octara") or in_family(name, UI_FRAMEWORKS)
    })
    ui = tree("all", ("octoii-ui",), features=("--all-features",))
    reject(errors, "portable UI production graph", {
        name for name in ui
        if in_family(name, {"octara-host-native", "octara-render", "wgpu", "winit"})
        or name.startswith("octara-host-") or name in {"octoii-daemon", "octoii-cli"}
    })
    ui_tests = tree("all", ("octoii-ui",), edges="normal,build,dev", features=("--all-features",))
    reject(errors, "portable UI test graph", {
        name for name in ui_tests
        if name.startswith(("octara-host-", "octara-render-")) or in_family(name, {"wgpu", "winit"})
    })
    native = tree("all", UI_PACKAGES, edges="normal,build,dev", features=("--all-features",))
    reject(errors, "native UI dependency graphs", {
        name for name in native if in_family(name, {"wgpu", "winit", "octoii-daemon", "octoii-cli"})
    })
    # Inspect can use the renderer facade in tests. Shader compilers are only
    # permitted on build paths, and the headless graph forbids them entirely.
    running = tree("all", UI_PACKAGES, edges="normal,dev", features=("--all-features",))
    reject(errors, "native UI runtime and test dependency paths", {
        name for name in running if in_family(name, {"naga"})
    })

    sdk = tree("all", ("siphon-sdk",))
    reject(errors, "portable SDK graph", sdk & {"libloading"})
    ios_sdk = tree(IOS, ("siphon-sdk",), features=("--all-features",))
    reject(errors, "iOS SDK graph", ios_sdk & {"libloading"})
    reject(errors, "siphon-sdk production graph", {
        package for package in sdk if in_family(package, {"siphon"}) and package != "siphon-sdk"
    })
    storage = tree("all", ("octoii-storage",))
    reject(errors, "octoii-storage production graph", {
        package for package in storage
        if in_family(package, {"octara"})
        or (in_family(package, {"siphon"}) and package not in {
            "siphon-sdk",
        })
        or (package.startswith("octoii-") and package not in {"octoii-storage", "octoii-e2ee"})
    })
    forbidden_layers = UI_FRAMEWORKS | ARCHIVED_PACKAGES | HOST_PACKAGES | HARNESS_PACKAGES
    for name in ("octoii-core", "octoii-runtime"):
        graph = tree("all", (name,), features=("--all-features",))
        reject(errors, f"{name} production graph", {
            package for package in graph
            if in_family(package, forbidden_layers)
            or (name == "octoii-core" and package.startswith("octoii-") and package not in CORE_PACKAGES)
        })
    runtime = tree("all", ("octoii-runtime",), features=("--all-features",))
    reject(errors, "runtime production graph", runtime & {"octoii-client", "ureq"})
    client = tree("all", ("octoii-client",), features=("--all-features",))
    reject(errors, "client production graph", client & {
        "octoii-daemon", "octoii-runtime", "octoii-ui", "octoii-script",
    })
    daemon = tree("all", ("octoii-daemon",), features=("--all-features",))
    reject(errors, "daemon production graph", daemon & {"octoii-client", "octoii-host", "octoii-ui"})
    host = tree("all", ("octoii-host",), features=("--all-features",))
    reject(errors, "host production graph", {
        name for name in host
        if in_family(name, UI_FRAMEWORKS | {
            "objc2", "metal", "octoii-daemon", "octoii-script", "octoii-cli",
        })
    })
    for target, features in ((MACOS, ()), (IOS, ("--all-features",))):
        # The AI provider's TLS library uses system certificate verification.
        # Application credential custody can only enter through os-keychain.
        runtime_target = tree(
            target, ("octoii-runtime",), features=(*features, "--prune", "rustls-platform-verifier"),
        )
        reject(errors, f"runtime Keychain APIs on {target}", {
            name for name in runtime_target if in_family(name, {"core-foundation", "security-framework"})
        })

    for target, packages in ((MACOS, HEADLESS_PACKAGES), (IOS, IOS_LIBRARIES)):
        default = tree(target, packages, edges="normal,build,dev")
        gpu = GPU_FALLBACKS - {"naga"} if target == IOS else GPU_FALLBACKS
        reject(errors, f"{target} default graph", {
            package for package in default if in_family(package, gpu)
        })
        reject(errors, f"{target} default graph", {
            package for package in default if in_family(package, HARNESS_PACKAGES)
        })

    core = tree("all", ("octoii-core",), edges="normal", features=("--no-default-features",))
    reject(errors, "core production dependencies", core & {"http", "bytes", "tokio", "octoii-protocol"})
    storage_runtime = tree("all", ("octoii-storage",), edges="normal", features=("--no-default-features",))
    reject(errors, "storage production dependencies", storage_runtime & {"tempfile", "tokio"})
    protocol = tree("all", ("octoii-protocol",), edges="normal,build")
    reject(errors, "protocol dependency graph", {
        name for name in protocol
        if in_family(name, UI_FRAMEWORKS | {"octara", "siphon-sdk", "tokio", "libloading"}
                     | {"octoii-storage", "octoii-client", "octoii-runtime"})
    })
    script = tree("all", ("octoii-script",))
    reject(errors, "script VM dependencies", script & {"octoii-core", "octoii-protocol", "rustix", "tokio"})
    sandbox = tree("all", ("octoii-sandbox",), features=("--all-features",))
    reject(errors, "sandbox production graph", {
        name for name in sandbox
        if name in {"postcard", "blake3", "bytes", "hex", "serde", "tokio"}
        or (name.startswith("octoii-") and name != "octoii-sandbox")
    })
    exec_proto = tree("all", ("octoii-exec-proto",), features=("--all-features",))
    reject(errors, "execution protocol production graph", {
        name for name in exec_proto
        if in_family(name, UI_FRAMEWORKS | {"octara", "siphon-sdk", "tokio"})
        or (name.startswith("octoii-")
            and name not in {"octoii-exec-proto", "octoii-sandbox", "octoii-e2ee"})
    })
    cli = tree("all", ("octoii-cli",), features=("--all-features",))
    reject(errors, "CLI production graph", {
        name for name in cli
        if in_family(name, ARCHIVED_PACKAGES | {
            "octoii-daemon", "octoii-script", "portable-pty", "vt100",
            "swc", "libloading",
        })
        or name.startswith("swc_")
    })

    linux_default = tree(LINUX, ("octoii-daemon",))
    reject(errors, f"{LINUX} default graph", {
        package for package in linux_default if in_family(package, HARNESS_PACKAGES)
    })
    for target, packages in ((MACOS, ("octoii-daemon",)), (IOS, IOS_LIBRARIES), (LINUX, ("octoii-daemon",)), (EDGE, ("octoii-daemon",))):
        graph = tree(target, packages, features=("--no-default-features",))
        reject(errors, f"{target} feature-off graph", {
            package for package in graph if in_family(package, HARNESS_PACKAGES)
        })


def check_feature_off_symbols(errors, artifacts):
    for artifact in artifacts:
        symbols = run("nm", "-a", str(artifact.resolve()))
        if not any(re.search(r"\s[A-Za-z?]\s+\S", line) for line in symbols.splitlines()):
            errors.append(f"{artifact} has no symbol table to verify")
        elif HARNESS_SYMBOL.search(symbols):
            errors.append(f"{artifact} contains external Harness symbols")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--feature-off-artifact", action="append", type=Path, default=[],
        help="also inspect symbols in an unstripped feature-off binary or library (repeatable)",
    )
    parser.add_argument(
        "--slice3-exit", action="store_true",
        help="require the public VolumeStore boundary across the lockfile and every manifest",
    )
    args = parser.parse_args()
    errors = []
    try:
        packages = locked_packages()
        private_packages = {
            package["name"] for package in packages if private_siphon(package.get("source"))
        }
        if args.slice3_exit:
            reject(errors, "Slice 3 lockfile", private_packages)
        check_engine_pins(errors, packages, check_private=bool(private_packages) and not args.slice3_exit)
        check_workspace(errors, require_public_storage=args.slice3_exit or not private_packages)
        check_ambient_clock(errors)
        check_file_lengths(errors)
        check_daemon_ownership(errors)
        check_host_hygiene(errors)
        check_headless_boundaries(errors)
        check_versioned_persistence(errors)
        check_no_path_attrs(errors)
        check_no_raw_link_ffi(errors, (
            "octoii-core", "octoii-protocol", "octoii-storage", "octoii-runtime", "octoii-host", "octoii-ui",
        ))
        check_harness_syscalls(errors)
        check_graphs(errors)
        check_feature_off_symbols(errors, args.feature_off_artifact)
    except (KeyError, OSError, RuntimeError, ValueError) as error:
        errors.append(str(error))
    if errors:
        for error in errors:
            print(error, file=sys.stderr)
        return 1
    print("Layer, native target, clock, and engine pin checks passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
