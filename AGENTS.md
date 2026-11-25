# AGENTS.md

- **Clean Code**: clear names, small functions, explicit error handling. No flag parameters: a boolean that chooses between two behaviors makes two functions; a boolean that is pure data belongs in a typed enum or config field.
- **KISS & YAGNI**: the simplest architecture that satisfies the design cleanly. No compatibility shims, no legacy aliases, no dead abstractions.
- **Design, not patches**: fix root causes in the architecture; never bolt on special cases, override flags, or silent fallbacks. One concept, one place.
- **Clean Layer Boundaries & Dependency Policy**:
  - **Siphon `0.0.1`** (`devxiyang/siphon`, private repo) owns storage, E2EE, multi-machine sync, durable execution (`Signal`/`Alarm`/`Effect`/Lease), and stateless OS sandboxing (`siphon-sandbox`). Consume Siphon as a standard Cargo dependency pinned to git tag `v0.0.1` (use local `[patch]` during co-development); **do NOT vendor `siphon` into this repository**. Never bypass Siphon invariants or duplicate storage/sync mechanisms in Octoii.
  - **Octara `0.0.1`** (`crates.io` / `devxiyang/octara`) owns 120Hz native GPU rendering, Signals, layout, IME, `octara-kit`, `octara-host-native`, `octara-inspect`, and platform UI shells (macOS/iOS). Consume Octara as a standard public `crates.io` dependency (`"0.0.1"`), using local `[patch.crates-io]` only during active co-development.
  - **Octoii** owns strictly product rules: `AgentMachine`, Thread/Catalog/Memory Scope schemas, LLM providers, Tools, Unified `View`/`ViewRef`, and Multi-Device Capability Routing.
- **Local-First, Direct-In-Process**: Desktop and mobile apps embed `octoii-core` + Siphon directly in-process and bind Octara Signals to `siphon-db` reactive diffs. Do not re-introduce an Electron/Web shell or a mandatory local HTTP daemon between native UI and core.
- **Zero Backwards Compatibility**: This is a 0→1 greenfield architecture. Change APIs cleanly and migrate all callers and tests directly.
- **Testing**: Keep inline Rust unit tests in a `#[cfg(test)] mod tests` block at the end of each source file, and verify multi-device agent flows with deterministic simulation (`SimCluster`).
