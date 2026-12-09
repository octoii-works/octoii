# Octoii UI Design

Octoii delivers a unified, calm, native experience across **iOS, iPadOS, and macOS** (with an Android path) on **`octara 0.8.0`** (`Surface`, `Scene`, `NativeView`, `HostEffect`, `octara-native`, `octara-markdown`, `octara-tui`, `octara-modules`, and `octara-bridge-build`).

- [Architecture](ARCHITECTURE.md) owns rendering and host boundaries (`crates/octoii-host` headless controller vs. `crates/octoii-ui` UI layer).
- [RFC-0013](rfcs/0013-multi-agent-orchestration-and-mailbox.md) owns multi-agent `Proc` trees, `Mailbox`, and `WorktreeDelivery`.
- [RFC-0014](rfcs/0014-synced-home-and-userland-memory.md) owns `Synced Home`, `session.search`, and userland memory.
- [RFC-0016](rfcs/0016-mobile-ui-and-octara-08-architecture.md) is the authoritative `octara 0.8.0` & Quiet Instrument v1 UI specification (superseding archived `octara 0.7.0` RFCs in [`rfcs/archive/`](rfcs/archive/README.md)).
- [RFC-0017](rfcs/0017-headless-ui-host-model-and-protocol-deltas.md) is the authoritative headless `octoii-host::app` application model, minimal protocol delta, and cross-platform handle contract.

---

## 1. Visual Language: Quiet Instrument v1

Octoii is neither a noisy chat messenger nor a retro terminal skin—it is a **quiet precision instrument**: editorial clarity for reading, tactile restraint for action, and zero decorative chrome.

### 1.1 Zero-Line Glass Bleed & True Hardware Air
- **Zero structural `1 px` divider bars** on top headers or bottom docks. Scrollable content bleeds seamlessly beneath soft edge-fade masks and native Liquid Glass overlays.
- **True hardware safe areas**: Mobile layouts strictly honor `59 pt` top Dynamic Island and `34 pt` bottom Home Indicator clearances on every screen.
- **Even-pixel spatial grid & concentric radii**: Structural gaps, radii, and slots follow even steps (`2, 4, 6, 8, 12, 14, 16, 20, 24, 28, 32, 36, 40`). Outer radius equals inner radius plus padding (`R_outer = R_inner + pad`).
- **Delicate visual scale, generous hit-slop**: Compact floating micro-controls stay `24 pt` visually while exposing `≥ 36–40 pt` invisible touch targets.

### 1.2 Strict Three-Tier Surface Ladder & Cool-Slate Palette (`~215°` Hue Axis)
Both Light (**Ice Merino**) and Dark (**Abyssal Ink**) share one subtle ocean-graphite undertone—eliminating harsh `#FFFFFF` glare and pitch `#000000` OLED halation. Never invent a fourth surface tier.

| Surface / Token | Light (`Ice Merino`) | Dark (`Abyssal Ink`) | Usage |
| :--- | :--- | :--- | :--- |
| **S0 · Grouped Canvas** | `#ECEEF2` | `#080E15` (2×2 Overview `#000000`) | Home grouped backdrop, Settings backdrop, desktop L0 sidebar |
| **S0 · Reading Canvas** | `#FAFBFC` | `#0B1117` | Full-bleed Thread prose canvas, desktop L1 content pane |
| **S1 · Recessed Well / Card** | `#F2F4F8` (Card `#FAFBFC`) | `#12171D` (Code `#0F141A`) | User prompt bubble, code blocks, inline diffs, grouped cards, search wells (**zero drop shadow, zero heavy border**) |
| **S2 · Floating Liquid Glass** | `#F1F3F7` @ `88%` (Active chip `#FAFBFC`) | `#2C3139` @ `82%` (Active chip `#44494F`) | Nav circles, Composer, bottom micro rail, Home 3-piece dock, `[ Cite \| Copy ]`, `Action Dock` (`0.5 px` rim + soft ambient shadow) |
| **Ink Ramp (Primary / Secondary / Muted / Subtle)** | `#22252A` / `#6C7074` / `#898C8F` / `#A2A3A4` | `#CDD3DA` / `#757B82` / `#636B74` / `#525962` | Titles & prose, section heads, subtitles, timestamps |
| **Monochrome Ink CTA** | BG `#22252A` · FG `#FAFBFC` | BG `#CDD3DA` · FG `#0B1117` | Idle Composer voice/primary button (calm monochrome until active) |
| **Hairline Divider** | `rgba(34, 37, 42, 0.085)` | `rgba(205, 211, 218, 0.085)` | Intra-card row dividers, `RunFold` baseline, `Checkpoint` rules only |

### 1.3 95% Achromatic Ink + 5% Earned Semantic Signal & Single-Dot List Law
Color never decorates; it speaks **only** when state or human decision demands attention.

- **Home Session List — Single Corner Dot Law (Zero Rainbow)**:
  - **Unread / Needs-Attention Corner Dot (sole list dot color)**: Cobalt **`#086BEC`** (Dark **`#2F81F7`**) with a card-colored cutout ring, used for `Blocked` and unread `Done` rows.
  - **Running state**: Zero colored icon dot—communicated quietly via muted `···` (`#898C8F` / `#757B82`) above the timestamp.
  - **`Blocked` pill**: Calm neutral slate (`BG #DCDDDE · FG #49494A` Light; `BG #232A33 · FG #CDD3DA` Dark)—never shouts in orange on the Home list.
- **In-Thread, Diff & Live Activity Semantic Signals**:
  - **Focus Blue** (`#015EF1` Light / `#2F81F7` Dark): Active Home `[👁]` Focus filter, active voice dictation, `Working` pulse, Face ID Approve CTA, and text selection highlight.
  - **Healthy / Tool Done Green** (`#1A7F37` Light / `#00C020` Dark): In-thread tool completion dot, settled `Proc` indicator, test pass.
  - **Attention Amber** (`#B45D09` Light / `#FFAB01` Dark): Strictly reserved for active in-thread `Action Dock` approvals, child-proc approval strips, and Live Activity blocked state.
  - **Diff Washes**: Dark Add `#193020` (text `#00C020` / `#3FB950`), Dark Del `#3E2326` (text `#F85149`); Light low-saturation green/red washes (`#1A7F37` / `#CF222E`).

### 1.4 Typography, Iconography & Tactile Rhythm
- **Four Typographic Scales**:
  1. **Title** (`15–17 pt Semibold`, `-0.018 em`): Navigation titles, host headers, modal headings.
  2. **Editorial Prose** (`15 pt Regular`, `1.55` line height): Full-bleed Assistant markdown.
  3. **Operational Micro** (`11.5 pt Medium`, `tabular-nums`): `RunFold`, timeline steps, subtitles, micro pills.
  4. **Code / Diff Mono** (`11–12 pt Mono`, `tabular-nums`): File pills, line numbers, command output, `+N −M` deltas.
- **Zero-Emoji Iconography**: Uniform `1.75 px` stroke SF Symbols / monochrome vector icons everywhere; active states fill or illuminate semantically.
- **Motion & Haptics**: Critically-damped short springs (`~220 ms`, no cartoon bounce); haptics bind strictly to physical state changes (`Proc` switch selection tick, hold-to-talk start, Face ID approval confirmation).

---

## 2. Adaptive Architecture (`octara 0.8.0` Hybrid Native + GPU)

One shared UI crate (`crates/octoii-ui`) over headless `crates/octoii-host` serves every form factor:

- **Native Chrome (`octara-native`)**: `UINavigationBar` + `BackNavigation`, `NativeList(InsetGrouped)` (swipe actions, expandable trees, pull-to-refresh), detented `UISheetPresentationController` (`FitContent` / `Medium` / `Large` + `BackgroundInteraction::UpThrough`), `TextArea`, `SearchField`, `MenuButton`, `ContextMenu`, `Alert`, `Segmented`, `Switch`, `PickerView`, and `on_open_url` deep linking.
- **GPU Content Canvas**: `octara-markdown` (`StreamingDocumentStore`, `StreamingPacer`, `DocumentCache`, `ContextMenuHandler`), virtualized Unified Diff, live voice waveform, and on-demand `octara-tui` PTY viewports.
- **Breakpoints**:
  - **`Compact` (iPhone / Android portrait)**: Single-home grouped list (flat `hosts/workspaces/sessions/procs` projected `By Host` or `By Workspace`) → native push into Thread Detail → detented sheets (`Proc` tree, light `PatchView` Diff, Settings).
  - **`Regular` (iPad / foldables / macOS)**: Sidebar sharing the exact same `OverviewStore` + **unrestricted Ghostty/Rex-style client-side splits, pane zoom, tabs, and optional multi-window** (`PaneContent::{Thread, Terminal, Diff, ProcTree}`), backed by ref-counted handles in `octoii-host::app`.

---

## 3. Mobile (`Compact`) Experience Specification

### 3.1 Home — Grouped Session List & Bottom Three-Piece Glass Dock
- **Zero top banner & zero Tab Bar**: Content starts cleanly below the top safe area as a `Host → Workspace` two-level `NativeList(InsetGrouped)`. Each Workspace header includes `⊕` (zero-form quick create) and `⌄` (collapse).
- **Safe row interactions**: Max 3 visual elements per row (icon with optional stack outline + Cobalt unread dot, 2-line title/summary, trailing status + chevron). Swipe actions support `Pin / Stop / Archive` only—**never swipe-to-approve**.
- **Bottom thumb zone (3 floating Liquid Glass pieces above the `34 pt` safe area)**:
  1. Left circular **`[ ⚙ ]`**: Native `Large` Settings Sheet (with thumb-reachable bottom `Search Settings`) housing `General`, `Remote Hosts` (QR pairing + 6-digit SAS + 3-tier default routing), `Synced Home` (RFC-0014 `MEMORY.md` / `topics/` / `daily/` / `skills/` / `agents/` / `triggers`), `Interface & Themes`, `Voice & Live Activity`, and `Security & Approvals`.
  2. Right-center dual pill **`[ 🔍 | ≡ ]`**: Instant 0 ms in-memory local filtering across Host / Workspace / Session titles (offline-capable, zero network fan-out; `session.search` stays an Agent tool & CLI command), plus native `UIMenu` grouping (`By Host` / `By Workspace`) and status/host filters.
  3. Far-right circular **`[ 👁 ]`**: 1-tap `All ↔ Focused` toggle (active solid Focus Blue `#015EF1` / `#2F81F7`), filtering strictly to `Blocked`, running, pending diff, unread, or pinned sessions while **preserving `Host → Workspace` grouping**.

### 3.2 Thread Detail — Timeline Typography, Action Dock & Plan A Micro Rail
- **Centered 3-piece floating header** (zero bottom border, edge-fade bleed):
  - Left floating glass `[ ‹ ]` (plus native edge-swipe back);
  - Center strictly horizontally aligned `Title` + single-line `Host · Workspace · N Procs` subtitle (tapping opens `Proc` Tree Sheet);
  - Right floating glass `[ ··· ]` `UIMenu` — **`Review Changes (+N −M)` sits as the first menu item** (never cluttering the top title bar), alongside `Procs & Mailbox`, `Search in Thread`, `Refresh Context`, `Open PTY`, and `Worktree Delivery`.
- **Timeline Typography (full English UI copy)**:
  - **User Prompt (`Right Bubble`)**: Right-aligned `S1` recessed bubble (`pl: 56 pt / pr: 16 pt`, `18–20 pt` radius, zero border, fade-collapse > 6 lines); images/videos stand above the bubble; file-only sends render directly as compact file rows; quiet `time · Copy` meta beneath.
  - **Settled Turn (`1-Line RunFold`)**: Intermediate work (`Reasoning`, `Explore`, `Command`, `FileEdit`, `ToolCall`, `SubProc`) folds into one `40 pt` touch-target row (`Worked 18s · 6 steps · +48 −12 ›`, `0.5 px` bottom hairline). Tapping expands flat chronological `32 pt` rows (`Thought`, `Explored`, `Edited <file> +N −M` → borderless `StepInlineDiff` + `Open Diff`, `Ran <cmd>` → strict tail-40-line monospace output + red non-zero exit badge, `Subagent` transparent row); deferred historical steps show a 3-bar skeleton.
  - **Live Turn**: `● Working · Ns` timer + `WorkingShimmerLine` (1–2 active lines) + full-bleed `octara-markdown` streaming prose (`StreamingPacer`, optional `320 ms` throttled stream tick).
  - **Manual Selection Cite**: Drag-selecting any exact span in prose, code, or inline diff pops the native floating **`Cite | Copy`** callout bar (`ContextMenuHandler` + iOS `text_actions.rs`), adding a neutral excerpt pill into the Composer tray. Assistant footer stays strictly **`Copy · Fork · time`** (no whole-paragraph Quote sheet).
  - **Checkpoint & Smart Autoscroll**: Context compaction / epoch rollover renders as centered `── Context compacted · New cache epoch ──`; scrolling up `≥ 16 pt` detaches autoscroll and floats `Jump to latest`.
  - **On-Demand PTY**: Switching to a PTY `Proc` mounts `octara-tui` with a thin keyboard accessory bar (`Esc / Tab / Ctrl / ↑↓←→ / ^C`, hidden when a hardware keyboard is attached).
- **Bottom Unified Dock Stack (Rule of Two Layers)**:
  - **Floating `Plan` pill** (under top title when active) + **Child `Proc` approval strip** + **`.sensitive()` `Action Dock`** (CodeMode tool approvals, `octoii.jsonc` review, `peer.request`, `Question`, `SecretRequest` — expandable `Details` with Review Digest, multi-item pager, `Deny` / `Approve with Face ID`); autonomous read-only child `Proc` views swap Composer for a compact **`SubProcBar`** (`status · [Stop] [Open parent]`).
  - **P0 Text + Voice Composer (`S2` Glass)**: Left `[ + ]` (camera / picker / target), center native `TextArea` (frame-locked `8 pt` above soft keyboard via `viewport.unobscured_size()`), right **Monochrome Ink mic button** (tap to dictate in-place with live waveform & Focus Blue highlight; hold for walkie-talkie instant send with haptics & `1.5 s` undo toast; swaps to `[ ■ Stop ]` while streaming).
  - **Plan A Centered Procs-Only Micro Thumb Rail**: Floating `24 pt` `S2` glass cluster directly below Composer (`[ ● Main  •  ›_ ]  [ ⊞ ]` — active proc shows short label, sibling procs collapse to micro dots/symbols; `[ ⊞ ]` opens `UpThrough` `Proc` Tree Sheet / `2×2` live card grid). **Auto-collapses smoothly** whenever the soft keyboard opens or `Action Dock` is active.

### 3.3 P1 Live Activity, P2 Diff Review Sheet & Phase 2 Browser Handoff
- **P1 Dynamic Island & Lock Screen Live Activity**: Activates for runs `> 10 s` or `[Blocked]` approvals (auto-dismisses `5 min` after completion). Zero-plaintext `LiveActivitySnapshot` routes taps via `on_open_url` directly into the target Session/Approval.
- **P2 Light Diff Sheet (`Medium` / `Large`, Read-Only `PatchView`)**: On-demand one-shot fetch via existing `ReadWorktreeDiff` / `WorktreeDelivery.patch_artifact` + pure `parse_unified_patch` (no persistent Diff subscription, no full-file context fetch, no built-in merge RPC). Entry from Thread `···` `View Changes`, expanded `Edited` rows, or Home delta badges. Includes file switcher `MenuButton`, `Scroll | Wrap` `Segmented` control, tinted Unified Patch rows, manual selection **`Cite | Copy`** back to Composer, and a lightweight read-only `branch` copy strip when backed by a `WorktreeDelivery`.
- **Phase 2 Browser Handoff (`octoii-browser v0.0.4+`)**: Surfaces as `[Blocked]` in existing Home/Live Activity flows; opens a `Large` Sheet for `HandoffScreencast` or Face ID `InspectForms` → `SecretFill` / `PasskeyAssert(External)` with zero new Home tabs.

---

## 4. Desktop & iPad (`Regular`) Shell

`Regular` viewports inherit the exact same **Quiet Instrument v1** tokens, typography, and `OverviewStore` (`By Host` / `By Workspace` + `[ 👁 ]` Focus + 0 ms local filter) without artificially boxing in power users:
- **Unrestricted Client-Side Multi-Pane Workspace (Ghostty / Rex Ergonomics)**: Arbitrary horizontal/vertical binary splits (`⌘D` / `⌘⇧D`), directional focus, single-pane zoom (`⌘⇧⏎`), tabs (`⌘T`), and optional multi-window (`⌘N`)—purely in `octoii-ui`, with zero window/pane concepts leaking into `octoii-daemon`. Each leaf pane holds a lightweight `PaneContent::{Thread, Terminal, Diff, ProcTree}` backed by deduplicated ref-counted handles in `octoii-host::app`.
- **Frosted Collapsible Sidebar (`⌘\`) & Centered Reading Column**: Sidebar (`~260 pt`) aligns cleanly with peer-equal `S0` content panes; Thread panes center prose and Composer on a calm `min(780–820 pt, pane_width - 32 pt)` reading column, with quiet `Model · Effort · AccessMode` controls integrated into the desktop Composer (no mobile bottom thumb rail).
- **Keyboard-First Overlays & Native Settings Window**: `⌘K` instant in-memory switcher & command palette (Focus Blue active row) and dedicated borderless macOS Settings window (`⌘,`) mirroring the mobile Settings taxonomy (`General`, `Remote Hosts` + iOS QR pairing, `Synced Home` with `MEMORY.md` 150-line / 8 KiB budget bar, `Providers & Models`, `Interface & Themes`, `Voice & Live Activity`, `Security & Approvals`).
- **Native Desktop Cursor Grammar**: `.select_none()` on chrome; `Arrow` on controls/canvas, `IBeam` on prose/code/inputs, `PointingHand` on links/interactive rows, `ResizeColumn`/`ResizeRow` on split gaps.

---

## 5. Security & Native Host Invariants (Non-Negotiable)

- Mobile devices act strictly as lightweight authenticated `Client` + E2EE Siphon nodes; heavy execution stays on paired hosts.
- Kernel and protocol stay 100% de-windowed (RFC-0011.1): panes, splits, tabs, and window state live strictly in `octoii-ui`.
- Terminal input requires focus and an active controller lease (`TerminalControlSession`); closing a pane detaches without killing the PTY.
- Citations carry exact Session, Proc instance, committed source, and text span, revalidated by the daemon before send.
- The native host exclusively owns `SecuritySurface` (`.sensitive()` in the semantic tree) and explicit button / `⌘⇧↩` confirmation (never bare `Space`/`Enter` or swipe gestures; optional Face ID / Touch ID via `octara-modules::biometrics`).
- APNs and Live Activity payloads strictly carry zero plaintext code, prompts, paths, or secrets; large `Artifact` blobs fetch lazily by BLAKE3 under a local LRU cap.

---

## 6. Verification & Visual Review Discipline

- **Layer & Target Gates**:
  - `python3 tools/check_layers.py --slice3-exit` (enforces zero OS/PTY/private-key deps in `octoii-ui`, zero `octoii-browser-*` Cargo deps, zero kernel `memory` CRUD);
  - `cargo check -p octoii-ui -p octoii-host --target aarch64-apple-ios`.
- **Visual & Accessibility Audits**:
  - `octara audit --json` (zero missing accessibility labels, zero focus traps, zero clipped bounds);
  - Dual-mode (**Ice Merino Light** & **Abyssal Ink Dark**) verification across Component Gallery, macOS Retina capture, and iOS Simulator / device captures.
