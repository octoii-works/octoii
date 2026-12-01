# Octoii UI design

Rex (Superlogical) and Ghostty are the visual and interaction references for Octoii. The workbench brings Rex's zero-line macOS Glass calm, pure single-view split panes, and Lua-scriptable ergonomics together with Ghostty's typographic precision on native Octara `0.1.9`. [Architecture](ARCHITECTURE.md#6-native-presentation-and-design-system) owns rendering and host boundaries. [Tools](TOOLS.md) owns action authority.

---

## 1. Core philosophy: Zero lines, minimal tokens, native Glass

1. **Zero dividers and zero decorative borders.** Never draw `1 px` vertical or horizontal divider lines between the sidebar, panes, headers, footers, sidebar groups, or Settings columns. Never outline inputs, user messages, code blocks, disclosure expansions, or list containers. Establish hierarchy solely through three calm surface steps, rounded floating panes (`12 px`), and clean breathing gaps (`6 px`).
2. **Zero custom color tokens (pure Octara built-in `@theme`).** Rely strictly on Octara's native `Theme` tokens (`ColorToken`, `RadiusToken`, `FontSizeToken`, `TextScale`, `Density`, `sp()`, `ContainerWidthToken`). Never scatter raw `rgb()` values, ad-hoc alpha hacks, or `ColorToken::Custom` across view crates.

| Role | Octara Token | Dark Mode (`Glass` / `Classic`) | Light Mode (`Glass` / `Classic`) | Usage |
| :--- | :--- | :--- | :--- | :--- |
| **L0 Window Backdrop** | `ColorToken::Background` | `#0E0E10` @ `72%` / `100%` | `#F2F2F5` @ `74%` / `100%` | Window shell, sidebar canvas, inter-pane `6 px` gaps, Settings nav column |
| **L1 Floating Pane** | `ColorToken::Surface` | `#17171A` @ `98%` (`84%` glass panes) | `#FFFFFF` @ `98%` (`86%` glass panes) | Every tiled pane (`Thread`, `Changes`, `Files`, `Terminal`, `Browser`, `Artifact`), Settings sheet (`rounded_xl`) |
| **L2 Soft Elevation** | `ColorToken::SurfaceElevated` | `#202024` (`8%` white lift in `Glass`) | `#F4F4F5` (`72%` white lift in `Glass`) | Composer, user message, code blocks, segmented tracks, popovers, header session pill, bottom floating pills, compact Browser URL pills |
| **Interactive States** | `SurfaceHover` / `SurfaceSelected` | `5%` white / `#26262B` | `4%` black / `7%` black | Row hover tint / active sidebar pill & active segment |
| **Typography Ramp** | `Text` / `TextMuted` / `TextSubtle` | `#E6E6EA` / `#8E8E96` / `#5C5C64` | `#18181B` / `#6E6E77` / `#A1A1AA` | Prose & titles / metadata, group headers & statusline / timestamps & placeholders |
| **Semantic Accents** | `Accent`, `Success`, `Warning`, `Danger` | Built-in + `.alpha(0.12)` | Built-in + `.alpha(0.12)` | Status dots, diff tints, active pane focus |

3. **Native macOS Glass by default (zero blur-shader overhead).** Controlled in **Settings > Interface > Appearance**:
   - **`Interface style`: `Glass` (default on macOS) / `Classic` (opaque matte).** `Glass` enables OS hardware-composited `WindowMaterial::Vibrancy(UnderWindowBackground)` (handled by macOS WindowServer with zero per-node `glass_chrome` or `glass_regular` shader passes), letting desktop vibrancy breathe softly through the L0 sidebar and `6 px` inter-pane gaps while keeping L1 panes crisp (`98%`). `Classic` switches to `WindowMaterial::Opaque`.
   - **`Glass panes` (optional, available in `Glass` mode, off by default):** lowers L1 `Surface` to `84–86%` translucency so tiled panes also breathe with WindowServer vibrancy at zero shader cost.
4. **Strict vertical plumb lines.** Every text column aligns along one unbroken vertical axis. Selected sidebar pills expand *outward* around text (`mx: 8 px`, `px: 8 px` matching `16 px` group headers) so selection never shifts text horizontally by even `1 px`.
5. **Single level of tabs, zero pane tab bars.** Workspace tabs live in one place only—the left sidebar. Every L1 pane renders one pure view with zero generic tab strip (only `Browser` supports Safari-compact inline web pages inside its single `36 px` address bar).
6. **Progressive chrome, cursor grammar & guaranteed glyphs.** Hide tool pane headers until pointer hover (`Show on hover` by default) or **⌥⇧⌘T**. Keep ~95% of the viewport neutral; settled threads stay quiet. Every badge, shortcut keycap, and workspace marker uses guaranteed renderable glyphs or `octara-icons` symbols so neither headless nor native rendering produces missing-glyph boxes (`▯`).
   - **Native macOS Cursor Grammar (`CursorStyle`):** Apply `.select_none()` across all non-prose UI chrome so labels never flash `IBeam`. Use **`Arrow`** on blank canvas, drag regions, standard icon buttons, sidebar rows, popover items, segmented controls, and disabled controls (communicated via reduced opacity, never `OperationNotAllowed`); **`IBeam`** on selectable prose, code, terminal, and text inputs; **`PointingHand`** on inline links (`file://`, `view://`, `thread://`), borderless ghost-text statusline triggers (`branch`, `+A −D`, `model`, `effort`, `5%`, `default`), clickable transcript entries (`● Update`, `● subagent`, `📄 Page` chip), `Jump to latest`, and `[ Cite  Copy ]`; **`ResizeColumn` / `ResizeRow`** on `HoverGapHandle`; and **`OpenHand` / `ClosedHand`** during pane-rearrange or row-reorder drags.

Start with Octara Kit primitives composed with typed Octara styles. Each scroll region has one native scroll owner and applies `.contain_content()` on scrollport rows/containers.

---

## 2. Object model, window shell, and traffic-light geometry

Octoii adopts Rex's pure hierarchy: **`Workspace (Session) → Tab (Sidebar Row) → Split Pane Tree`**:

- **Zero-Titlebar Top Geometry:**
  - **Sidebar docked (default):** macOS traffic lights live in the top-left of the frosted L0 sidebar (`38 px` top row, holding only sidebar collapse and `+` new thread on its right). All L1 floating panes start directly at `y = 6 px`—flush with traffic-light height, with zero wasted full-width titlebar—and share exact top/bottom alignment with `6 px` outer margins and `6 px` inter-pane gaps.
  - **Sidebar collapsed:** The leftmost L1 pane automatically reserves `leading_inset` for macOS traffic lights and the expand-sidebar button; empty header regions act as `window_drag_region(true)` (drag to move, double-click to zoom).
  - Dock the sidebar when the workspace retains at least `420 pt`; switch to a compact drawer at narrower widths while preserving scroll position.
- **Per-Tab Split Layout Memory & Full Pane Peer Equality:** Every sidebar row—whether a `Thread` or a standalone keep-alive workspace tool tab (e.g., `Git Changes`, `Terminal`, or `Browser`)—remembers its own `SplitNode` layout tree (`Horizontal | Vertical | Leaf(Pane)`).
  - **All panes are equal peers.** `Thread` is never hard-wired to the left: you can place `Artifact`, `Changes`, `Files`, or `Browser` wide in the center (`65%`) with `Thread` docked cleanly on the right (`35%`), or stack panes in any combination (`Thread | (Changes / Terminal)`).
  - Switching between sidebar tabs immediately restores each task's exact pane arrangement (keeping background WebViews and PTYs alive), reflected directly by the tab's stacked leading icons.
  - Each window retains one active transcript viewport for scroll/copy stability regardless of which leaf hosts `Thread`; multiple threads side-by-side open in native macOS windows (**⇧⌘N** via `WriteCx::open_window`).
- **Split Controls, Drag Rearrange & Zero-Line Mouse Micro-Interactions:**
  - **Keyboard:** `⌘D` split right, `⌘⇧D` split down, `⌘Return` split best-fit (aspect-ratio aware), `⇧⌘Return` **Zoom Pane** (toggle 100% focus), `⌥⌘←/→/↑/↓` focus direction, `⌘[` / `⌘]` focus previous/next pane, `⌥⇧⌘←/→/↑/↓` move/swap pane (e.g. `⌥⇧⌘→` swaps `Thread` to the right of `Artifact`), `pane.balance` equalize splits, `⌘W` close focused pane (or tab when last pane closes), `⇧⌘T` **Undo Close**.
  - **Drag-to-Rearrange Panes:** Dragging any pane header/pill (including `Thread`) over another pane via `El::draggable` + `drop_target` + `on_drop_hover` previews the target edge (`Left`, `Right`, `Top`, `Bottom`) or center (`Swap`) with a soft translucent `Accent.alpha(0.14)` rounded fill (`rounded_xl`, zero wireframe box). Dropping updates the `SplitNode` tree cleanly.
  - **Invisible Gap Resize:** Hovering any `6 px` inter-pane gap reveals a short (`32 px × 3 px`) centered rounded drag pill (`TextSubtle`). Dragging resizes panes smoothly via Octara `SplitPane` / `Resizable`; double-clicking resets to `50/50`; moving the pointer away hides the handle completely.
- **Workspace Overview Grid:** Clicking the Overview button (`⊞`) at the bottom-right of the left sidebar replaces the workspace area with a live card grid for the active workspace, showing each tab's miniature split layout and live status (`Working`, `Needs You`, `Done`). Clicking any card enters that tab immediately.
- **Active Pane Focus & Pane Density:** When multiple panes are visible, express focus with an optional ultra-subtle accent ring on the active pane and/or gentle fade on inactive panes. **Pane density** (`Comfortable` / `Compact`) scales pane padding, gap (`6 px` vs `4 px`), and transcript spacing together via `Theme::with_density`.

---

## 3. Left sidebar and activity flow

- **Canvas & Axis:** Docked left directly on frosted L0 `Background` (`244 px`, zero right border). All group headers and row text share the exact `16 px` left plumb line (`mx: 8 px` + `px: 8 px` on rows; `px: 16 px` on headers).
- **Clean Top Row (`38 px`, Zero Search Box):** Aligns with macOS traffic lights and holds only `Collapse Sidebar` (`⌘/`) and `New Thread` (`+`) on the right. The list starts immediately beneath with maximum breathing room.
- **Dual Sidebar Mode (`⌘.` toggle):**
  - **Sessions mode (default):** Dynamic **Needs You** section at top (hidden when empty; covers approvals, questions, failures, and waiting subagents labeled `↳ parent`), optional **Pinned** section (**⌘⇧P**, drag-reorderable via `El::draggable` + `reorder_keys`), followed by **Workspace groups** (`octoii`, `siphon`, `samples`) with `11.5 px` `TextMuted` headers, hover-only `+` / collapse chevron, and `14 px` vertical breathing gaps (**zero horizontal lines**). Standalone keep-alive tool tabs (`Git Changes`, `Terminal`, `Browser`) live cleanly alongside threads under their workspace.
  - **Activity mode:** Aggregates active tabs by **Priority** (`Blocked → Error → Done → Working`) or by **Session**. Supports **Mark as Unread** (**⌥⌘U**) and **Mute Tab**.
- **Row Anatomy & Tab Icon Stacking:**
  - Full-width rounded pill (`rounded_lg`, `mx: 8 px`, `px: 8 px`, `py: 6 px`). Active row uses `SurfaceSelected`; inactive rows are transparent with `SurfaceHover`.
  - **Vertical Card-Deck Stacked Pane Icons:** When a tab holds multiple split panes, the leading `16 × 16` icon slot renders up to **2 subtle `2–3 px` rounded card edges peeking vertically above** the front icon (Apple Wallet / Rex card-deck style). Because the icon slot keeps a strictly fixed width, single-pane and multi-pane titles share the exact same vertical plumb line with zero horizontal shift.
  - Primary line: stacked icon(s) + `8 px` gap + single-line `13 px` title + right-aligned tabular mono time (`now`) or amber `wait`.
  - Optional secondary line (`11.5 px` `TextMuted`, aligned under title) for concise status (`Allow pnpm db:migrate?`, `Done`, `+3 −1`, or Harness/host tag).
  - Status indicators: `●` Needs You, `◐` Running, `×` Failed, faint `•` unread, silence for settled read threads.
- **Bottom Floating Strip (`40 px`, Zero Top Line):** Sits directly on L0 `Background` at the bottom of the left sidebar:
  - **Bottom-left:** Circular `⚙` Settings button + quiet host health indicator.
  - **Bottom-right:** A compact Rex-style floating `SurfaceElevated` pill combining `🔍` (inline sidebar filter—clicking or pressing **⌥⌘F** slides open a transient borderless filter input at the top of the sidebar, dismissed with `Esc`; **⌘K** / **⌘P** opens global *Go to Anything*) and `≡` (Activity mode, **⌘.**), beside a circular `⊞` Overview Grid toggle.

---

## 4. Thread pane, composer, and statusline

- **Frameless Top Header (`40 px`, Zero Bottom Line):** Sits inside the L1 `Surface` pane (`px: 16 px`). Static at scroll top (`scroll_y == 0`), it blends seamlessly into `Surface`; once scrolled (`scroll_y > 0`), a soft top fade mask prevents scrolled text from colliding with the header—never a hard line.
  - Left: Sidebar expand button (only when this pane is leftmost and the sidebar is collapsed) + draggable translucent `SurfaceElevated` session pill (`[icon] Title · workspace`, or lineage path `Parent / Child`); clicking or pressing **⌘⇧L** opens the family-tree popover.
  - Right: Split/add-pane trigger and `···` overflow menu.
- **Pane-Width Responsive Reading Column (`min(720 px, pane_width - 32 px)`):**
  - **Right-aligned User Messages:** `max-w: 72%` at wide widths (`85%` when `pane_width < 480 px`, e.g. when `Thread` is docked on the right beside `Artifact`), shrinking to content width, borderless `SurfaceElevated` fill, `rounded_lg` (`8 px`), `10 px 14 px` padding.
  - **Reserved Hover-Only Message Actions (Zero Layout Shift):** Reserve a fixed `22 px` icon slot folded directly into the inter-turn spacing (`opacity: 0`, `pointer_events: false` at rest; `120 ms` GPU fade-in on message hover or keyboard focus, omitted on touch hosts). Assistant replies align two `13 px` `TextMuted` icons flush to the reading left plumb line (`Copy` with `1 s` `✓` confirmation, and `Fork`); user messages align two icons flush to the bubble's right edge (`Copy` and `Rewind / Edit`). Code blocks remain free of inline `Copy` buttons.
  - **macOS Floating Selection Bar (`[ Cite  Copy ]`), Optional Copy-on-Select & Context Menu:** Selecting text in `Thread`, `Thread Page`, or `Files` anchors a borderless `28 px` `FloatingPill` (`SurfaceElevated` + `ShadowToken::Md`, zero inner divider) centered above the selection (flipping below near the header and dismissing on scroll or blur). With **Copy on select** defaulting to **Off** (protecting the clipboard), the bar offers strictly **`Cite`** (stages a sourced quote pill into the composer and focuses it) and **`Copy`** (copies directive-stripped text and flashes `1 s` `Copied` in the statusline), alongside **⌘C** and native `ContextMenu` (`Copy`, `Copy as Markdown`, `Copy code`, `Rewind`, `Fork`). When **Copy on select** is enabled in **Settings > General**, selection auto-copies immediately with a subtle sheen and the floating bar simplifies to **`Cite`**.
  - **Typography & Code Blocks:** **Comfortable** (`14 px / 1.65` prose, `12.5 px / 1.55` code, `28 px` turn gap) and **Compact** (`13 px / 1.55` prose, `12 px / 1.50` code, `22 px` turn gap), plus **⌘=**, **⌘-**, **⌘0** zoom. Render inline code and full code blocks as borderless `SurfaceElevated` surfaces with zero artificial line-truncation buttons; enable `TextRecognizer::file_paths` clickable workspace links (`src/ipc.rs:42` opens directly in `Files`).
  - **Claude Code TUI Linear Stream (`●` / `└`, Zero Cards & Zero Vertical Rails):**
    - Render `1–3` consecutive tool calls directly as crisp 2-line mono entries (`● Read(src/ipc.rs)` / `  └ Read 214 lines`; `● Update(src/ipc.rs)` / `  └ Updated +3 −1`, clickable to open `Changes`; `● Bash(cargo test)` / `  └ ✓ 19 passed (1.2s)`). Collapse longer `4+` read/search bursts into one quiet summary line (`● Explored 6 files, 2 searches`, expandable inline via click or **⌃O**). Failed tool calls surface in `Danger` (`× Bash(...)` / `  └ 2 failed`).
    - **Thinking & Live Working Tail:** Show a single calm live status line at the stream tail while active (`✳ Verifying peer UID check… (8s · esc to interrupt)`—zero skeleton cards or jumping progress boxes). Once prose begins, Thinking settles quietly into a single dimmed `Thought for 4s` line (expandable on click / **⌃O**).
    - **Zero Duplicate Diff Cards:** Do not stack redundant `IPC review` and `N changed files` summary cards in the transcript; edits appear cleanly via `● Update(...)` (clickable to `Changes`) plus the bottom statusline's `+A −D`.
    - **Subagent Live Rows:** Render delegated/child threads as flat mono rows (`● subagent · IPC audit · ◐ 12s ↗` / `✓ done (+42 −18)` / `● needs you`)—clicking drills in (header pill becomes `Parent / Child`, **⌥⌘[** returns); clicking `↗` opens in a split or new window. Deep thread metadata lives in **⌘K**.
  - **Tail Detachment & Inline Approvals:** `↓ Jump to latest` floats as a borderless `SurfaceElevated` pill centered above the composer. Routine approvals render inline directly above the composer as a borderless `SurfaceElevated` strip (`Warning` dot + command + `Allow`/`Deny`); protected approvals and credentials use the left-aligned `SecuritySurface` grid (`Octoii Security`). Queued follow-up messages float cleanly above the composer with one-click `Steer` or dismiss; attachments appear as compact pills inside the composer only when present.
- **Pure Single-Row Composer & Pure-Text Statusline (Aligned to the Pane's Reading Column):**
  - **Composer:** Compact single-row (`38 px` min-height, auto-grows to 6 lines), borderless `SurfaceElevated` fill, `rounded_lg`, containing **only** `+` (attach) on the left, vertically centered `Ask anything...` editor in the center, and send/stop (`↑`) on the right. Preserves Steer, Queue, Stop, and Rewind draft restoration.
  - **Bottom Statusline (`22 px`, `11 px` tabular mono, `TextMuted`, `6 px` below composer):**
    - Left: `branch · +A −D` (plus transient `1 s` `Copied`).
    - Right: `model · effort · 5% · default` — `model` and `effort` are pure-text ghost triggers opening borderless `SurfaceElevated` popovers (`<= 6` items checkmarked `Listbox`; `> 6` items with frameless auto-focused filter); context `%` is hidden at `0%` and opens the token/cost popover; permission mode cycles/opens modes. Thresholds follow the `Thread` pane's own width (`< 420 px` renders at most two readable items: `+A −D` and `model`).

---

## 5. Generative UI, Thread Pages, and Markdown directives

Octoii keeps Markdown directives minimal, orthogonal, and strictly bound to the L0/L1/L2 Octara token system (zero arbitrary inline styles or extension scripts; `strip_internal_directives` strips internal markers on clipboard copy):

- **`:::view{id="..."}` (Inline Generative UI — `octara.scene/2` `ScenePacket`):** Charts, KPI metrics, checklists, tables, and declarative interactive views render **directly inline** inside a borderless `SurfaceElevated` surface (`rounded_lg`, `p: 16 px`) with **zero accordion header and zero vertical guide rail**. Hovering reveals a quiet top-right `⤢` button to pop the view into a sibling `Artifact` pane.
- **`:::page{id="..."}` (Thread Page — Long-Form Live Document):** Specifications, research reports, RFCs, and deep walkthroughs never create nested scroll boxes inside the chat stream. Inline in the transcript they render as a **single quiet document chip** (`📄 Title · N sections  ↗`, borderless `SurfaceElevated`). Clicking opens/focuses the full-height **Page Pane** in the golden co-creation split **`[Page (65%) | Thread (35%)]`** with shared Ghostty typography, hover TOC jump (`Title · Sections ▾`), live Siphon incremental updates (`v3` revision diff), and highlight-to-quote (`Quote in composer`).
- **`:::callout{tone="note|tip|warning"}`:** Borderless `SurfaceElevated` block with a leading `14 px` semantic icon (**zero thick vertical side bar**).
- **`:::details{title="..."}`:** Explicit collapsible appendix rendered as a Claude Code-style `▸ title` line expanding via `16 px` indentation (**zero vertical rail, zero box**).
- **Calm Inline Link Pills (`view://`, `file://`, `thread://`):** Neutral `SurfaceElevated` pills (`rounded_sm = 4 px`, `px: 5 px`, `Text` + `12 px` `TextMuted` glyph) that transition softly to `Accent.alpha(0.12)` + `Accent` text only on hover—never loud neon blue across neutral prose.

---

## 6. Tool panes (Changes, Files, Terminal, Browser, Artifact / Page)

- **Zero Pane Tab Strip & Hover-Reveal Header (`36 px`, Zero Bottom Line):** Every tool pane hosts one pure view. By default (`Pane Header = Show on hover`), its header stays hidden until the pointer enters the top `36 px` zone (`on_hover_change`) or **⌥⇧⌘T** is pressed, fading in cleanly with an in-place view switcher pill on the left (`Changes ▾` / `Files ▾` / `Terminal ▾` / `Browser ▾` / `Artifact ▾`, draggable to swap/rearrange) and compact split right (`◫`), split down (`⬓`), zoom (`⤢`), and close (`×`) icons on the right.
- **Changes:** Quiet single-line header (`Last turn · N files +A −D · path`, optional `Send N comments ↵`, `⋯` popover for Unified/Split, Refresh, Commit, Revert) with zero interior lines. Hide `@@` hunk headers, use `Success.alpha(0.12)` / `Danger.alpha(0.12)` line fills, and support click-gutter / context-menu line comments.
- **Files:** Renders the workspace file tree immediately by default (no empty search-first screen, no duplicate `Files` label). Compact path breadcrumb, inline filter trigger, **⌘[** back to tree, and right-click `Quote in composer`.
- **Terminal:** Full-bleed monochrome PTY canvas (`12.5 px` / `19.5 px` rows) with zero toolbar; Lock/Unlock, Clear, and Quote live in the right-click context menu.
- **Browser (Safari-Compact Single-Row Multi-Page):** One `36 px` top bar above the full-bleed WebView (`← → ↻`, borderless `SurfaceElevated` URL capsule, external open, `+`). Opening a second page (**⌘T** while focused in Browser) places 2–3 compact inline URL pills on that **exact same `36 px` row**—never adding a second bar—keeping background pages alive. **⌘L** focuses the active URL, `Esc` cancels, **⌘[** / **⌘]** navigate browser history, **⌘R** reloads/stops.
- **Artifact / Thread Page:** Match thread typography, zoom, and L1 `Surface` canvas; Thread Pages support hover TOC jump, live incremental revisions, and right-click `Quote in composer`. Large Diff, Terminal, and File views adapt via `ExternalTextSource` and `ExternalExtentSource`.

---

## 7. Keyboard-first navigation and `octoii-lua`

- **Clean Two-Axis Navigation:**
  - **Sidebar Tabs:** `⌘1`–`⌘9` jump to tab, `⇧⌘[` / `⇧⌘]` or `⌃Tab` / `⌃⇧Tab` previous/next tab, `⌘T` new tab, `⌥⌘W` close sidebar tab.
  - **Panes & History:** `⌘D` / `⌘⇧D` / `⌘Return` split, `⇧⌘Return` zoom, `⌘[` / `⌘]` & `⌥⌘←/→/↑/↓` focus pane, `⌥⇧⌘←/→/↑/↓` swap/move pane, `⌘W` close pane, `⇧⌘T` undo close, **⌥⌘[** / **⌥⌘]** cross-pane back/forward history.
  - **Global:** **⌘K** / **⌘P** (*Go to Anything*: sessions, tabs, panes, agents, actions), **⌘.** (*Toggle Activity*), **⌘/** (*Toggle Sidebar*), **⌥⌘F** (*Sidebar Filter*).
- **Workbench Scripting via `octoii-lua` (Desktop & CLI host boundary):**
  - Clean separation of concerns (to be reflected in `AGENTS.md` and `ARCHITECTURE.md` when Phase 3 is authorized):
    - **`octoii-script` (QuickJS-NG):** Durable agent workflows, CodeMode, and sandboxed Extensions (deterministic replay, checkpoints, `SecretRef`).
    - **`octoii-lua` (`init.lua` + `octoii do`):** User workbench configuration and interactive automation—never enters the durable agent microkernel.
  - **Lua API surface (Rex-aligned):**
    - `octoii.bind(key, action[, args])`, `octoii.unbind(...)`
    - `octoii.action { name, title, category, args, run }` (registered directly in **⌘K**)
    - `octoii.layout.{horizontal(ratio, a, b), vertical(ratio, a, b), block { flavor, options }}` (flavors: `thread`, `changes`, `files`, `terminal`, `browser`, `artifact`)
    - `octoii.session.*` / `octoii.pane.*` (split, zoom, focus, swap, close, label) + `octoii.on(event, fn)`
    - **Controlled Palette UI Primitives:** `octoii.ui.input { title, placeholder, value, confirm }` and `octoii.ui.pick { title, placeholder, items }`—rendered natively inside the **⌘K** command palette so user scripts never break visual minimalism.

---

## 8. New Thread and iOS / compact mobile

### New Thread (Desktop empty state)

- Zero mascot, zero marketing greeting, and zero suggested-prompt cards.
- Inside the L1 `Surface` pane, vertically center a quiet three-part stack at ~`42%` height (`max-w: 720 px`):
  1. One `FloatingPill` context picker (`● octoii · ui ▾` or `Personal ▾`) to switch workspace or remote host before sending; clicking `+` on a workspace group pre-selects that workspace, while **⌘N** inherits the active workspace.
  2. The auto-focused single-row **Pure Composer** (`+  Ask anything...  ↑`).
  3. The `22 px` **Mono Statusline** directly beneath (`6 px` gap; context `%` stays hidden at `0%`).
- On first submit (`Enter`), the user bubble lands right-aligned and the composer transitions cleanly to the bottom dock (respecting `ReduceMotion`).

### iOS and compact mobile (`Breakpoint::Compact`, `< 600 pt`)

- **Native Two-Level Navigation Stack (`octara::Router`):** Never squish a desktop split view onto a phone screen.
  - **Root screen:** Sits on L0 `Background` below `Safe Area`, with floating circular `FloatingCircle` top-left drawer/filter and top-right `···` actions around the centered title, followed by a borderless horizontal host/environment chip bar (`All` | `Cloud` | `● Mac-Studio.local`, active chip in `SurfaceElevated` pill).
  - **Content list:** Dynamic **Needs You** section at top for immediate remote approval, followed by iOS Inset Grouped rounded workspace cards (`Surface`, `rounded_xl`, `>= 48 pt` tap rows, stacked pane icons, right `>` chevron) with native `PullToRefresh`.
  - **Codex-Style Compact Bottom Dock (Root screen):** Directly above the bottom bar floats a `rounded_full` quick-ask pill composer (`+  Ask anything...  ↑`) for 1-tap task launch; flush at the bottom sits an ultra-compact (`~44 pt`), **zero-top-line, icon-only bottom navigation bar** (3–4 icons: `Sessions`, `Activity`, `Workspaces/Hosts`, `Settings`) with the active icon highlighted inside a soft rounded pill (`SurfaceSelected`)—zero text labels underneath.
  - **Detail screen (active Thread / Tool view):** Pushes with native iOS swipe-back and hides the root bottom icon bar. The `44 pt` header holds circular `<` back (with waiting badge), centered title/lineage pill, and circular `···`. When the software keyboard is closed, a compact Rex-style **thumb-zone mini Pane-switcher pill + `+`** floats centered at the bottom so one thumb switches between the tab's keep-alive views (`Thread` / `Changes` / `Terminal` / `Files` / `Browser`) without reaching the top edge.
  - **Overview & Settings on iOS:** The 2×2 live Overview card grid places a compact `Host ↕` switcher pill and swipeable workspace page dots (`• ·`) at the bottom; iOS Settings uses Inset Grouped cards with a clean centered title, top-right circular `×`, and a thumb-zone `Search Settings` pill anchored at the bottom above the safe area.
- **Touch & Keyboard Ergonomics:** Enable `El::scroll_dismisses_keyboard`, clamp the bottom statusline to two items (`+A −D` | `model`), present pickers via native **Bottom Sheets** instead of desktop popovers, surface thumb-sized `Allow`/`Deny` approval bars with `HapticToken` feedback and Face ID for high-sensitivity approvals, omit desktop reserved hover-action rows (using long-press native `ContextMenu` and `[ Cite  Copy ]` on text selection), and follow `WindowDefinition::status_bar_with` + unified `CADisplayLink` ProMotion.

---

## 9. Settings

- Borderless floating L1 `Surface` sheet (`rounded_xl` + soft `ShadowToken::Lg`, zero outline stroke).
- Left navigation column sits on `Background` (`208 px`, single-line labels, pill selection, zero vertical divider line); right content column sits on `Surface` with zero row-divider lines (`20–24 px` vertical spacing), borderless `SurfaceElevated` inputs and `Segmented` controls, and `24 px` bottom scroll padding.
- **General**, **Interface** (`Interface style: Glass / Classic`, `Glass panes`, `Pane density`, `Pane header behavior`, `Active pane focus`, `Tab icon stacking`), **Models & Harnesses**, **Accounts**, **Workspaces**, **Extensions**, and **Secrets** share one typed registry for navigation, weighted search, and rendering.
- Secrets require host authentication and stay outside search, semantics, logs, snapshots, and extension rendering.

---

## 10. Terminal parity

1. Represent hierarchy with semantic `Border::{None, Hairline, LeadingRail}` (defaulting to `None` in GUI while mapping cleanly to TUI box/gutter rules).
2. Use typed `StatusGlyph` and `ActionGlyph`. GUI renders vectors; a terminal backend maps these to single-cell symbols.
3. Give every hover action a keyboard or explicit command path. Use declarative regions and borrowed text sources for geometry.
4. Use semantic `ScenePacket` primitives so tables and progress keep their meaning and order in a terminal renderer.

---

## 11. Component tree, default-layout scaffolds, and Octara motion

Every visual concept is owned once in `octoii-ui-core/src/design/` and composed across the four-crate UI DAG (`octoii-ui-core` → `octoii-ui-views` & `octoii-ui-settings` → `octoii-ui`). Pages assemble **slot-based layout scaffolds** and **24 orthogonal components** wrapped directly over `octara-kit` (never reinventing focus, keyboard nav, or a11y), with `#[ui]` provenance, `CompiledStyle`, `.contain_content()`, `.select_none()`, `CursorStyle`, `octara_kit::theme::parts::concentric(...)`, and Octara's native `MotionToken` / `HapticToken` built in by default.

### Component tree and five default-layout scaffolds

- **`SidebarShell` (`top` | `filter` | `list` | `bottom`):** Locks `244 px` width, `38 px` traffic-light-aligned top row, smooth `TransientFilterBar` reveal, `16 px` single plumb line (`PillRow` `mx: 8 px` + `px: 8 px`), `14 px` group gaps (zero lines), and `40 px` floating bottom strip.
- **`PaneScaffold` (`header` | `body` | `footer`):** Wraps `PaneFrame` (`rounded_xl`, concentric inner radius scope, `.contain_content()`), binds `ScrollFadeHeader` directly to `body`'s scroll offset signal, and docks `footer` cleanly below.
- **`ToolPaneScaffold` (`kind` | `actions` | `body`):** Owns `Show on hover` `36 px` header fade, draggable `ChoiceMenu` view switcher (`Changes ▾`), split/zoom/close `IconAction`s, and full-bleed `body`.
- **`ReadingColumn` (`content`):** Centers `min(720 px, pane_width - 32 px)` and broadcasts reactive `PaneWidthClass` (`Wide | Narrow`) through Octara context so `UserBubble` (`72%` vs `85%`) and `MonoStatusline` (full vs 2-item) adapt automatically with zero prop drilling.
- **`SettingsScaffold` (`nav` | `header` | `sections`) & `FormSection` / `FormRow`:** Locks zero-line L0 nav (`208 px`) + L1 content (`20 px` row spacing, `24 px` bottom scroll padding). On `Breakpoint::Compact`, `MobileRouterShell` (`octara::Router`) switches to `RootScaffold` (Codex-style `44 pt` zero-line icon bar + quick-ask pill) and `DetailScaffold` (thumb-zone bottom Pane switcher).

### Six-domain orthogonal component catalog (24 components, zero custom tokens)

1. **Spatial & Shells (4):** `PaneFrame`, `FloatingSurface` (`Block` / `Overlay` / `Sheet`), `HoverGapHandle` (replaces `hairline_divider`), `ScrollFadeHeader`.
2. **Interactive Primitives (5):** `Pill` (`Chrome` / `InlineLink`), `IconAction` (`Ghost` / `Circle`), `GhostTrigger` (`PointingHand`), `PillRow` (`16 px` plumb line), `ActionButton` (`Primary` / `Subtle` / `Danger`, zero border).
3. **Pickers, Menus & Forms (6 — desktop `Overlay` ↔ iOS `Bottom Sheet`):** `ChoiceMenu<K>` (`<= 6` clean `PillRow + ✓` for Effort/Permission/View; `> 6` auto-searchable grouped list for Model/Workspace/Host/Font), `ActionMenu` (ContextMenu / `···` / `⋯`), `ToggleSwitch` (borderless off/on), `SegmentedPill`, `FramelessInput` (single/multiline/redacted), `InlineStepper` & `FormRow`.
4. **Global Command & Lua UI (1):** `CommandPalette` (wraps `octara_kit::command_palette`; serves **⌘K** / **⌘P** *Go to Anything* and Phase 3 `octoii.ui.input` / `octoii.ui.pick`).
5. **Feedback, Dialogs & Empty States (4):** `ToastBanner` (undo/status pill), `ConfirmSheet` (destructive/leave guard), `InlineBanner` (approvals, queued follow-up, disconnect, `SecuritySurface`), `QuietEmptyState` (wraps `octara_kit::empty_state`).
6. **Content & Discoverability (4):** `CardDeckIcon` (fixed-width vertical stacked deck), `LinearEntry` (Claude Code `● / └ / × / ✳ / ▸`, zero rails), `HoverActionSlot` (reserved `22 px`, zero CLS), `DiffStat` / `MonoMeta` + `Tooltip` / `Keycap` (`450 ms` delayed shortcut hints for icon-only buttons).

### Built-in Octara `MotionToken` and `HapticToken` presets

All motion uses Octara `0.1.9`'s velocity-preserving spring engine and automatically degrades under `ReduceMotion` and terminal hosts:

- **`MotionToken::Color` (`120 ms` color/opacity, zero relayout):** `PillRow`, `IconAction`, `GhostTrigger`, `HoverActionSlot`, `HoverGapHandle`, `ScrollFadeHeader`, `HoverRevealHeader`, `Pill::InlineLink`.
- **`MotionToken::Tactile` (`k = 650, bounce = 0`):** `ActionButton`, `ToggleSwitch`, `SegmentedPill`, `InlineStepper` (+ `HapticToken::ImpactLight` / `Selection`).
- **`MotionToken::Snappy` (`k = 420, bounce = 0.04`):** `ChoiceMenu`, `ActionMenu`, `CommandPalette`, `Tooltip`, `[ Cite  Copy ]`, `ToastBanner` (+ `HapticToken::Selection`).
- **`MotionToken::Smooth` (`k = 260, bounce = 0`):** `Sidebar` toggle, `TransientFilterBar`, `PaneFrame` split/zoom, `LinearEntry` expand, `ConfirmSheet` / Bottom Sheet, `New Thread` composer glide (+ `HapticToken::Warning` on destructive/approval actions).

### Silky-smooth `Thread` transcript guarantees (Octara `0.1.9`)

The transcript list preserves our `~2.2 ms` GPU p95 / `0.0%` empty-frame performance through seven Octara-native invariants:

1. **Block-level virtualization (`virtual_each` + `ExtentCache<(EntryKey, usize)>` + `LogicalGroupKey`):** Long replies virtualize per Markdown block while keeping cross-block text selection intact; alternating `ViewportMemory` caches restore exact per-thread `ExtentPosition` bookmarks with zero jump.
2. **Paced incremental streaming (`StreamingDocumentStore` + `paced(TextBuffer)` + `DocumentPrefetch`):** Tokens glide smoothly through `markdown_stream` (`StreamingEffects::Fade { duration_secs: 0.14 }`, honoring `ReduceMotion`) with `12`-block prefetch and `480 px` history lead.
3. **Zero-jump scroll anchoring (`ScrollAnchorPolicy::MaintainFirstVisible` + `AnchorMode::HoldRow`):** Expanding `LinearEntry`, `:::details`, `Thought for Ns`, or prepending history never shifts the reader's visible line; scrolling upward detaches cleanly (`4 px` threshold) and floats `JumpToLatest` via `MotionToken::Snappy`.
4. **Zero-CLS hover actions:** `HoverActionSlot` reserves its `22 px` height inside inter-turn spacing and animates GPU opacity only (`MotionToken::Color`) inside `.contain_content()` rows—zero Taffy relayout and zero `ExtentCache` churn.
5. **Retained GPU instance reuse:** Stable domain keys, `CompiledStyle`, and `.contain_content()` preserve Metal retained instances across fast 120Hz `CADisplayLink` flicks.
6. **Selection overlay anchoring:** `[ Cite  Copy ]` binds directly to Octara's `selection_rect` with `clear_on_scroll`.
7. **Touch ergonomics:** `scroll_dismisses_keyboard` collapses the iOS keyboard smoothly on drag, and desktop hover slots are omitted on touch hosts.

### Obsolete helpers removed (zero shims)

Delete all 9 `ColorToken::Custom` constants, `ThemeSettings::window_transparency`, `hairline_divider`, `inspector_surface`, `toolbar_bar`, `tool_payload_card`, `diff_badge` (merged into `DiffStat`), `nav_row` (merged into `PillRow`), `picker_trigger` / `status_pill` (merged into `Pill` / `GhostTrigger` / `ChoiceMenu`), and the `1 px` vertical rail inside `disclosure_branch`.

---

## 12. Phased rollout plan

- **Phase 1 (Design System Foundation, Zero-Line Glass Shell & Thread Polish — UI Iteration 3):**
  - Collapse all 9 custom color tokens to pure Octara built-in `ColorToken` L0/L1/L2 ramp, with `Interface style: Glass` (default on macOS via `WindowMaterial::Vibrancy`) / `Classic` and optional `Glass panes` toggle.
  - Build the 5 default-layout scaffolds and core orthogonal components (`PaneFrame` with `concentric()`, `FloatingSurface`, `HoverGapHandle`, `ScrollFadeHeader`, `Pill`, `IconAction`, `GhostTrigger`, `PillRow`, `ActionButton`, `ChoiceMenu<K>`, `ActionMenu`, `ToggleSwitch`, `SegmentedPill`, `InlineStepper`, `FormRow`, `ToastBanner`, `ConfirmSheet`, `InlineBanner`, `QuietEmptyState`, `CardDeckIcon`, `LinearEntry`, `HoverActionSlot`, `DiffStat`, `Tooltip`) with built-in `MotionToken` / `HapticToken` / `CursorStyle` and delete obsolete helpers.
  - Convert layout shell to L0 `Background` + `12 px` rounded L1 `Surface` panes starting at `y = 6 px` with `6 px` gaps, clean `38 px` sidebar top row, `16 px` single plumb line, vertical card-deck icons, and bottom floating strip (`⚙` | `🔍 ≡` + `⊞`).
  - Ship the pane-width responsive `Thread` stream (preserving all 7 Octara virtualization/streaming invariants), Claude Code `●` / `└` linear entries, borderless inline `:::view` + single-row `:::page` chip + calm neutral inline pills, reserved `22 px` hover-only message actions, `[ Cite  Copy ]` selection bar (`Copy on select` defaulting to Off), centered minimal `New Thread`, zero-line Settings, clean `Files` tree, and Codex-style compact iOS bottom dock.
- **Phase 2 (Per-Tab Split Pane Tree, Drag-to-Rearrange, Hover Headers, Compact Browser Pages & Overview):**
  - Replace fixed companion pane slot with per-tab persisted `SplitNode` (`Horizontal | Vertical | Leaf(Pane)`), peer drag-to-rearrange (`Artifact | Thread`), `⌘D` / `⌘⇧D` / `⌘Return` / `⇧⌘Return` zoom / `⇧⌘T` undo-close / `pane.balance`, plus standalone keep-alive tool tabs.
  - Replace generic pane tab strip with hover-reveal `Pane Header` + in-place view switcher (`Changes ▾`), add Safari-compact single-row multi-page pills inside `Browser`, optional subtle active-pane focus / inactive fade, and Workspace Overview Grid (`⊞`).
- **Phase 3 (Cross-Pane History & `octoii-lua`):**
  - Add cross-pane Back/Forward history (**⌥⌘[** / **⌥⌘]**).
  - Introduce `octoii-lua` (`init.lua`, `octoii do`, `octoii.bind/action/layout/on`, `octoii.ui.input` & `octoii.ui.pick` over **⌘K**), updating `AGENTS.md` and `ARCHITECTURE.md` accordingly.

See [M4B workbench acceptance](ARCHITECTURE.md#m4b-workbench-acceptance) for renderer-independent interaction coverage and native performance measurements.
