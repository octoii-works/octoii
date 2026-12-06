# Octoii UI Design

Octoii delivers a unified, calm, native Apple-ecosystem experience across macOS, iPadOS, and iOS on `octara 0.7.0` (`octara-kit`, Phosphor Icons, Continuous Squircle geometry, OKLCH themes, Liquid Glass, and native vibrancy). [Architecture](ARCHITECTURE.md) owns rendering and host boundaries; [Display Server RFC](rfcs/0004-octara-display-server.md) owns authenticated Blocks; [Unified Shell RFC](rfcs/0006-unified-shell-and-directives.md) owns actions and directives; [RFC-0007](rfcs/0007-browser-and-headless-operations.md) and [RFC-0008](rfcs/0008-memory-mesh-mobile-and-extensibility.md) own browser, memory, mesh, mobile, and schedules; [RFC-0009](rfcs/0009-apple-native-glass-ui-and-settings.md) specifies the Phase 5C Apple-native Glass UI, dedicated Settings window, and macOS/iOS parity plan.

---

## 1. Visual Language: Zero-Line Glass Calm

1. **Zero structural divider lines and zero decorative borders.** Never draw heavy `1 px` vertical or horizontal divider bars between the sidebar, panes, headers, or Settings navigation columns. Never box inline prose, code blocks, or disclosure expansions in heavy outlines. Establish hierarchy through calibrated tonal steps, continuous-curvature rounded panes (`14 px`), `6 px` breathing gaps, and ultra-subtle glass edge highlights.
2. **Pure `octara 0.7.0` semantic tokens & OKLCH themes.** Define palettes centrally in the design system theme layer using Octara's semantic color, radius, spacing, and typography tokens—never scatter raw `rgb()` literals across feature views.

| Layer / Role | Dark Mode (`Glass` / `Classic`) | Light Mode (`Glass` / `Classic`) | Usage |
| :--- | :--- | :--- | :--- |
| **L0 Window Backdrop & Sidebar** | `#242426` @ vibrancy / `100%` | `#F0F1F3` @ vibrancy / `100%` | Outer window canvas, frosted sidebar, inter-pane `6 px` gaps, Settings nav column (Dark intentionally keeps L0 slightly lighter than L1 so content panes sit calmly recessed) |
| **L1 Content Pane & Grouped Card** | `#18181A` @ `98%` (`88%` glass panes) | `#FFFFFF` @ `98%` (`88%` glass panes) | Pure rounded content panes (`Agent`, `Terminal`, `Browser`, `Peek`), Settings grouped cards, iOS Inset Grouped cards, Light floating pills |
| **L2 Soft Elevation** | `#1E1E21` (`+6` tight sRGB step) | `#F5F5F7` inside L1 (`#FFFFFF` + soft shadow on L0) | Floating multi-line Composer, user message bubble, seamless code blocks, inline diffs, directive cards |
| **Interactive Ramp** | Hover `#27272B` · Selected `#313135` · Pressed `#3C3C40` | Hover `#E8E9EC` · Selected `#E0E2E6` · Pressed `#D6D8DD` | Row hover, active sidebar capsule, pill tracks, off-state switches |
| **Typography Ramp** | Text `#F2F2F4` · Muted `#98989D` · Subtle `#68686E` | Text `#161618` · Muted `#6C6C72` · Subtle `#96969C` | Primary prose & titles, metadata & group headers, timestamps & placeholders |
| **Accent & Semantic Status** | Accent `#007AFF` · Success `#30D158` · Warning `#FF9F0A` · Danger `#FF453A` | Accent `#0061F6` · Success `#1F8238` · Warning `#B86B00` · Danger `#D70015` | System blue primary CTAs, active Command Palette highlight, toggles, visual picker selection rings, and status dots |

3. **Three-tier depth law**:
   - **Z0 · Window & L1 Panes**: macOS `Glass` style enables native `WindowMaterial::Vibrancy` on L0; L1 panes sit inside `6 px` outer/inter-pane gaps with continuous-curvature `rounded_xl` (`14 px`) corners and a whisper-subtle edge sheen.
   - **Z1 · Inline Reading Content**: Everything inside the Agent stream (`UserBubble`, `CodeBlock`, `InlineDiff`, directives, `Composer`) stays visually flush with zero drop shadows and tight tonal contrast—reading like crisp ink on paper.
   - **Z2 · Floating Overlays**: `CommandPalette`, `Activity` popover, `ChoiceMenu`, `ActionMenu`, `[ Cite  Copy ]`, and `Jump to latest` float with Liquid Glass translucency and crisp elevation shadows.

---

## 2. Iconography, Even-Pixel Grid & Native Cursor Grammar

1. **Full Phosphor Icon system (`octara_kit::icons`)**: Replace every text-only toolbar/chrome button with crisp Phosphor vector icons (`Regular` for chrome/idle, `Fill` for active/selected states). Keep every shortcut keycap in the system sans-serif font with tabular digits so zero missing-glyph boxes (`▯`) ever appear.
2. **Even-pixel spatial grid**: All layout paddings, gaps, radii, control heights, and icon slots use even pixel values (`2, 4, 6, 8, 12, 14, 16, 20, 24, 28, 36, 42, 44`). Only typographic font sizes and line heights follow optical text scales.
3. **Native macOS cursor grammar**: Apply `.select_none()` to all non-prose chrome. Use `Arrow` on blank canvas, drag regions, icon buttons, sidebar rows, segmented controls, and disabled controls (communicated via opacity); `IBeam` on selectable prose, code, terminal, and text inputs; `PointingHand` on inline links, statusline triggers, and clickable transcript rows; `ResizeColumn` / `ResizeRow` on inter-pane drag gaps.

---

## 3. Window Shell: Four-Edge Toolbar Layouts (`Left` Default · `Above` · `Right` · `Below`) + `Focus`

One open Session owns one tab entry and remembers its own peer-equal `SplitTree` (`Agent`, `Terminal`, `Browser`, `Peek`). Users switch between `Above`, `Left`, `Right`, and `Below` in **Settings → Interface → Toolbar layout** (or via Command Palette / shortcut):

### 3.1 `Left` / `Right` Sidebar Modes (`Left` Default on macOS & iPadOS)
- **Zero top bar above content**: Every L1 content pane starts directly at `y = 6 px` and runs full height to `bottom = 6 px`—giving ~98% of the workspace pixels to actual work. `Right` mirrors the exact same frosted sidebar to the trailing edge while keeping macOS traffic lights cleanly seated at the top-left.
- **Frosted L0 Sidebar (228 pt by default, resizable from 160 to 280 pt)**:
  - **Top row (42 pt)**. The macOS traffic lights and sidebar toggle share a center 21 pt from the top. The drag region expands between the leading controls and the trailing actions.
  - At 226 pt and wider, Activity, Command Palette, and New Session are visible. At 196–225 pt, the first two actions move to the More menu. At 160–195 pt, More also contains New Session. The bottom tools and Session title alignment remain available at every width.
  - **Grouped Session list**: Quiet workspace/host headings (`16 px` single plumb line shared with rows—no horizontal shift on selection). Active rows use full-capsule `PillRow` (`rounded_full` / `rounded_xl`) with a subtle glass rim. Leading `20 × 20` `CardDeckIcon` visualizes the tab's split panes and carries any status indicator (`Blocked` amber, `Working` blue, `Error` red) as a `6 px` top-right corner dot—never pushing titles out of alignment.
  - **Bottom utility strip (`36 px`)**: Subtle, low-contrast icons only—left `[Filter]`, right `[Settings / Local Daemon]` `[Remote Hosts]`.
  - **Conditional Schedules anchor**: Appears quietly above the bottom strip only when at least one schedule exists.

### 3.2 `Above` / `Below` Horizontal Strip Modes
- Single `42 px` L0 floating bar across the top (`Above`) or bottom (`Below`): left `[● ● ●] [All Sessions card-stack icon] [Active Session capsule]` — drag space — right `[Activity / Radar] [Command Palette] [New Session +]`.
- All L1 panes align cleanly on one unbroken horizontal baseline, so scrolled content never collides with chrome.

### 3.3 Pure L1 Panes & Quiet Pane Headers
- All panes are equal peers (no pane is hard-wired left or right). Inter-pane `6 px` gaps act as invisible resize handles (`HoverGapHandle`).
- Pane headers remain ultra-quiet: leading `[icon + title]`, trailing 5 subtle micro-icons (`Split Right`, `Split Down`, `Pop Out / Handoff`, `Zoom`, `Close`) **visible only on the focused or hovered pane**. Inactive panes dim their header gently and hide trailing chrome; tool panes (`Terminal`, `Browser`, `Changes`) support `Show on hover`.

---

## 4. Agent Reading Stream & Multi-Line Floating Composer

1. **Centered dual-axis reading column**: `min(720 px, pane_width - 32 px)` aligns transcript prose, Composer, and status metadata to the exact same left and right edges, with `12 px` top/bottom scrollport breathing room.
2. **Multi-line floating Composer (`octara_kit::text_area`)**:
   - L2 soft-elevated continuous-curvature rounded capsule (zero harsh outline).
   - Auto-growing multi-line text input (`Enter` submits, `Shift+Enter` inserts newline, `/` opens slash completion).
   - Top inline tray renders `Cite` anchored drafts and attached files/images as removable pills.
   - The bottom row groups `Model`, `Run Mode`, and `Profile / Isolation` on the left, with attachment and `Send` controls on the right.
   - During a cancellable local Builtin or Direct turn in the focused pane, `Stop turn` replaces `Send`. The Composer retains its draft and the agent keeps its session. A Builtin tool call already in progress can finish before the turn settles.
3. **Calm structured entries**: All seven `ProcEntry` kinds, thinking disclosures, tool calls, inline diffs (no heavy outer box, noisy `@@` headers omitted), and the six streaming directives (`:::metrics`, `:::chart`, `:::diff`, `:::choice`, `:::ref`, `:::scene`) share one flat, scannable typographic rhythm.

---

## 5. Floating Overlays: Command Palette & Activity Popover

- **Command Palette (`⌘K` / `⇧⌘P`)**: Centered Liquid Glass rounded card with embedded search field, **solid system-blue active row highlight**, right-aligned sans-serif shortcuts, and a quiet footer action hint bar (`Return` execute · `Esc` dismiss).
- **Activity / Radar Popover**: Anchored beneath the top/sidebar Activity icon; surfaces `Blocked`, `Error`, `Working`, and recent `Done` processes across all hosts with an embedded capsule `Filter` field at the bottom.

---

## 6. Dedicated Native Settings Window (Grouped Cards)

Settings opens as a clean, borderless macOS native window (not cramped inside a pane):

- **Left navigation column (`~210 px`, L0 backdrop)**:
  - Traffic lights + full-capsule `Search Settings` input.
  - **Top featured status card**: **`Octoii Daemon`** showing live running/locked status and uptime at a glance.
  - Colored rounded-square icon navigation items with quiet active capsule fill:
    1. `General` (app version/updates, client label, startup & default workspace behavior)
    2. `Remote Hosts` (live `HostProfile` list with `24x7 / gpu / chromium` tags, LAN/Tailscale/Relay status, `Add Remote Host…` SSH Bootstrap / Invite code, plus a two-column **"Use Octoii on Other Devices"** card: left **Use on iOS & iPadOS** QR pairing, right **Set up a new host** guide, and one-click upgrade/revoke)
    3. `Providers & Models` (Direct Codex/Claude accounts, ACP agents, Builtin API keys, default model & `ProcBudget`)
    4. `Interface` (**visual thumbnail cards** for `Color scheme: Auto | Light | Dark` and `Interface style: Classic | Glass` with system-blue active selection ring, `Glass panes` toggle, icon-backed four-edge segmented `Toolbar layout: Above | Left | Right | Below`, `Pane style: Comfortable | Compact`, and font size steppers)
    5. `Themes` (visual `Light Mode` and `Dark Mode` preview cards showing `Aa`, `~/`, and 8-color palette dots backed by `octara 0.7.0` OKLCH themes)
    6. `Terminal` (font family/size, line height, cursor style, scrollback limits)
    7. `Shortcuts & Scripts` (shortcut bindings, reviewed `init.ts` check/reload diagnostics, and `agents/*.md` profiles)
    8. `Memory & Schedules` (scoped `Volume::Memory` browser/cleanup and `Schedule` overview)
    9. `Security & Approvals` (default `Confirm` vs optional `Touch ID / Biometrics`, per-host ceilings, and approval policy)
- **Right content column**: `< | >` history navigation capsule + bold section heading, followed by **L1 Grouped Cards** (`rounded_xl`) with hairline intra-card row dividers and strictly right-aligned controls (`ToggleSwitch`, `SegmentedPill`, `InlineStepper`, `ChoiceMenu`).

---

## 7. iOS & iPadOS Responsive Parity

Built from the exact same `octoii-ui` component catalog and palette:
- **iPhone (`Compact`)**: Workspace/Session lists inside **iOS Inset Grouped cards** (`Surface`, `rounded_xl`, `>= 48 pt` rows with disclosure chevrons), anchored above a `44 pt` borderless icon-only bottom capsule bar (`Radar / Sessions / Hosts`) and a `rounded_full` floating quick-ask Composer. Detail views project the Session's `SplitTree` into full-screen horizontal swipeable panes with a thumb-zone mini pane switcher, on-demand thin PTY accessory bar, native `WKWebView` tunneled preview, photo/camera `Artifact` upload, QR pairing against Mac Settings, and zero-plaintext APNs.
- **iPad (`Regular`)**: Automatically restores the frosted `Left` sidebar, multi-pane splits, and full hardware keyboard shortcuts.

---

## 8. Security & Native Host Invariants (Non-Negotiable)

- Authorized Blocks open through `octoii/v1` and preserve identity across splits and moves; Agent opens stay passive (`focus = false`).
- Terminal input requires focus and an active controller lease; closing a pane detaches without killing the PTY.
- Citations carry exact Session, Proc instance, committed source, and range, revalidated by the daemon before send.
- The native host exclusively owns `SecuritySurface` (`.sensitive()` in the semantic tree), explicit click / `⌘↩` confirmation (bare `Space`/`Enter` never approves; optional Touch ID via `--require-biometrics` or Settings), and `PaintedCapture` per-block authorization. Native WebView pixels and sensitive subtrees remain excluded from unauthorized capture.
- Shortcut bindings and scripts carry zero approval authority; agent edits to `scripts/*.ts` and `peer` mutations always require explicit human approval.

---

## 9. Verification & Component Gallery Discipline

All visual primitives live once under `crates/octoii-ui/src/design/` and are verified visually in both **Dark** and **Light** modes via a native Metal **Component Gallery** capture before shell assembly (5C-0), followed by full-window macOS visual inspection (5C-1) and iOS Simulator inspection (5C-2).

## macOS visual review

Run the standalone review entry from a Retina desktop session. It mounts the
production window shell or Settings view with deterministic display data.
The review process has no profile, Keychain, provider, or daemon integration.
The Pairing scene contains a scannable plain-text sample and cannot enroll a device.

```sh
cargo run --locked -p octoii-desktop --bin octoii-desktop-review -- \
  --scene narrow --theme dark --output /tmp/octoii-5c1-screens/narrow-dark.png
```

Scenes include `left`, `narrow`, `above`, `right`, `below`, `agent`, `palette`,
`activity`, `interface`, `themes`, `remote-hosts`, `daemon`, and `pairing`.
The exporter waits for the window's Metal scanout. Keep the review window
focused so capture includes its native traffic lights at the display's 2× scale.
