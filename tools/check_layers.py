#!/usr/bin/env python3
"""Lightweight architectural guardrails aligned with Octoii RFC-0000..0005."""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

PURE_PACKAGES = {"octoii-core", "octoii-protocol", "octoii-osc", "octoii-stream", "octoii-layout"}
CLIENT_PACKAGES = {"octoii-client", "octoii-ffi", "octoii-cli"}
DAEMON_PACKAGES = {"octoii-daemon", "terminal-holder"}

UI_FRAMEWORKS = {
    "appkit", "cocoa", "egui", "gtk", "gtk4", "iced", "objc2-app-kit",
    "objc2-ui-kit", "octara", "slint", "uikit", "wgpu", "winit", "naga",
}
OS_INTERFACES = {
    "appkit", "cocoa", "core-foundation", "dispatch", "dispatch2", "gtk", "gtk4",
    "libc", "metal", "nix", "objc", "objc2", "portable-pty", "rustix",
    "security-framework", "uikit", "wayland-client", "winapi", "windows", "x11", "xcb",
}

RFC_FORBIDDEN = re.compile(
    r"\b(?:libghostty(?:-vt)?|ghostty|alacritty|wezterm|xterm\.js|octara|"
    r"tree-sitter|zstd|lz4(?:_flex)?|TerminalSurface|octoii-host|OctoiiMac|OctoiiIOS)\b",
    re.IGNORECASE,
)

AMBIENT_TIME = re.compile(
    r"\b(?:Date|Instant|Local|SystemTime|Timestamp|Utc|Zoned)\s*::\s*(?:now|today)\b"
    r"|\bOffsetDateTime\s*::\s*now_(?:utc|local)\b"
    r"|\b(?:Instant|SystemTime)\s*::\s*elapsed\b|\.\s*elapsed\s*\("
    r"|\b(?:clock_gettime|gettimeofday|GetSystemTime(?:AsFileTime)?)\s*\("
)

RUST_NON_CODE = re.compile(
    r"/\*|//[^\n]*|\b(?:br|cr|r)(?P<hashes>\#*)\".*?\"(?P=hashes)"
    r'|"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\\n])\'',
    re.DOTALL,
)
RAW_POSTCARD = re.compile(
    r"\b(?:postcard\s*::\s*(?:to_stdvec|from_bytes|take_from_bytes)|ciborium\s*::\s*(?:into_writer|from_reader))\b"
)


def run(*cmd):
    res = subprocess.run(cmd, cwd=ROOT, text=True, capture_output=True)
    if res.returncode:
        raise RuntimeError(f"{' '.join(cmd)} failed:\n{res.stderr.strip() or res.stdout.strip()}")
    return res.stdout


def in_family(name, families):
    return any(name == f or name.startswith(f"{f}-") for f in families)


def strip_rust_non_code(source):
    end = 0
    out = []
    while m := RUST_NON_CODE.search(source, end):
        out.append(source[end:m.start()])
        end = m.end()
        if m.group() == "/*":
            depth = 1
            for d in re.finditer(r"/\*|\*/", source[end:]):
                depth += 1 if d.group() == "/*" else -1
                if depth == 0:
                    end += d.end()
                    break
            else:
                end = len(source)
        out.append(re.sub(r"[^\n]", " ", source[m.start():end]))
    out.append(source[end:])
    return "".join(out)


def check_workspace_layers(errors):
    meta = json.loads(run("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"))
    ws = {p["name"]: p for p in meta["packages"]}

    def prod_deps(name):
        return {d["name"] for d in ws[name]["dependencies"] if d["kind"] != "dev"}

    # 1. Pure protocol/core crates: no UI, no daemon/client/storage, no tokio, no OS syscalls.
    for name in sorted(PURE_PACKAGES & ws.keys()):
        bad = {
            d for d in prod_deps(name)
            if in_family(d, UI_FRAMEWORKS | OS_INTERFACES | {"siphon"})
            or d in {"tokio", "octoii-daemon", "octoii-client", "octoii-storage", "libloading"}
        }
        if bad:
            errors.append(f"{name} has forbidden pure-layer deps: {', '.join(sorted(bad))}")

    # 2. Storage encapsulation: only octoii-storage may directly depend on siphon-sdk;
    #    no private git siphon source; iOS build of siphon-sdk must not pull libloading.
    for name, pkg in ws.items():
        for dep in pkg["dependencies"]:
            src = dep.get("source") or ""
            if src.startswith("git+") and re.search(r"/devxiyang/siphon(?:\.git)?(?:[/?#]|$)", src, re.I):
                errors.append(f"{name} depends on private git siphon source ({dep['name']})")
            if dep["name"] == "siphon-sdk" and name != "octoii-storage" and dep["kind"] != "dev":
                errors.append(f"{name} must consume storage via octoii-storage, not siphon-sdk directly")
    if "siphon-sdk" in ws:
        ios_tree = run(
            "cargo", "tree", "--locked", "--quiet", "--target", "aarch64-apple-ios",
            "--package", "siphon-sdk", "--all-features", "--prefix", "none", "--format", "{p}",
        )
        if any(line.split()[0] == "libloading" for line in ios_tree.splitlines() if line.strip()):
            errors.append("siphon-sdk pulls libloading on aarch64-apple-ios")

    # 3. Client / CLI must never link daemon or script engine.
    for name in sorted(CLIENT_PACKAGES & ws.keys()):
        bad = prod_deps(name) & {"octoii-daemon", "octoii-script"}
        if bad:
            errors.append(f"{name} must not depend on {', '.join(sorted(bad))}")

    # 4. Daemon / holder must never depend on client, FFI, or UI frameworks.
    for name in sorted(DAEMON_PACKAGES & ws.keys()):
        bad = {
            d for d in prod_deps(name)
            if in_family(d, UI_FRAMEWORKS) or d in {"octoii-client", "octoii-ffi", "octoii-ui"}
        }
        if bad:
            errors.append(f"{name} must not depend on {', '.join(sorted(bad))}")


def check_rfc_neutrality(errors):
    rfc_dir = ROOT / "docs/rfcs"
    if not rfc_dir.exists():
        return
    for path in sorted(rfc_dir.glob("*.md")):
        for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            for m in RFC_FORBIDDEN.finditer(line):
                errors.append(
                    f"{path.relative_to(ROOT)}:{lineno} contains forbidden third-party/legacy name '{m.group()}' "
                    "(keep concrete library choices in docs/adr/)"
                )


def check_pure_ambient_clock(errors):
    for pkg in sorted(PURE_PACKAGES):
        src_dir = ROOT / "crates" / pkg / "src"
        if not src_dir.exists():
            continue
        for path in sorted(src_dir.rglob("*.rs")):
            code = strip_rust_non_code(path.read_text(encoding="utf-8"))
            for m in AMBIENT_TIME.finditer(code):
                line = code.count("\n", 0, m.start()) + 1
                errors.append(
                    f"{path.relative_to(ROOT)}:{line} uses ambient clock ({m.group().strip()}) in pure crate {pkg}"
                )


def check_versioned_persistence(errors):
    targets = []
    store_dir = ROOT / "crates/octoii-daemon/src/store"
    if store_dir.exists():
        targets.extend(sorted(store_dir.rglob("*.rs")))
    proj = ROOT / "crates/octoii-client/src/projection.rs"
    if proj.exists():
        targets.append(proj)
    for path in targets:
        code = strip_rust_non_code(path.read_text(encoding="utf-8"))
        for m in RAW_POSTCARD.finditer(code):
            line = code.count("\n", 0, m.start()) + 1
            errors.append(
                f"{path.relative_to(ROOT)}:{line} uses unversioned postcard persistence; use octoii_storage::codec"
            )


def main():
    errors = []
    try:
        check_workspace_layers(errors)
        check_rfc_neutrality(errors)
        check_pure_ambient_clock(errors)
        check_versioned_persistence(errors)
    except Exception as exc:
        errors.append(str(exc))

    if errors:
        for err in errors:
            print(err, file=sys.stderr)
        return 1
    print("Architecture layer, RFC neutrality, pure-clock, and persistence checks passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
