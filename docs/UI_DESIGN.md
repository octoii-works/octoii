# Octoii UI design

Rex is the visual reference for Octoii. The workbench brings the Superlogical and Ghostty terminal aesthetic to one native interface. [Architecture](ARCHITECTURE.md#6-native-presentation-and-design-system) owns rendering and host boundaries. [Tools](TOOLS.md) owns action authority.

## Visual principles

1. Use a single pure opaque `ColorToken::Background` canvas by default (`#FFFFFF` in Light mode and `#09090B` in Dark mode). An optional **Window transparency** toggle in **Settings > General** switches only the OS window backing to `WindowMaterial::Vibrancy` with one unified subtle translucent canvas tint across the entire window, with zero patchy blocks and zero `glass_chrome` or `glass_regular` shader passes.
2. Separate primary columns (`sidebar | main | right panel`) with `1 px` structural hairlines at `5–7%` opacity and keep chrome free of shadows. Replace interior horizontal dividers with clean whitespace and use frameless soft fills (`3.5–4%` surface, zero border) for search fields, composer, and Settings controls.
3. Decouple chrome font scale (`12–13 px`) from content reading scale. Use system sans-serif for conversation and monospace with tabular numbers for times, branches, diff counts, tools, model names, shortcuts, and telemetry.
4. Align headers, controls, and security grids along a strict vertical plumb line: the `32 px` header breadcrumb, `720 px` reading column left edge, compact composer left edge, and bottom statusline left edge share one vertical axis; sidebar header, search, sections, and thread titles share one vertical baseline.
5. Keep roughly 95% of the canvas neutral. Reserve color for focus, unread state, approvals, failures, and changes. Settled threads stay quiet in the header; only **Running**, **Needs You**, and **Failed** show state.
6. Keep a compact single-row (`~36–40 px`) Composer above a `22 px` pure-text `11 px` monospaced bottom statusline (`branch · +A −D · Copied` on the left; `5%` context popover hidden at `0%` · permission mode on the right). On compact widths (`Breakpoint::Compact`), show at most two readable statusline items.
7. Ensure every badge, shortcut keycap, and workspace marker uses guaranteed renderable glyphs or `octara-icons` symbols so neither headless nor native rendering produces missing-glyph boxes (`▯`).

Start with default Octara Kit component styling composed with matte Rex surfaces and typed Octara styles. Each region has one native scroll owner and applies `.contain_content()` on scrollport rows/containers.

## Sidebar

- Use a `36 px` titlebar. Put the sidebar toggle and **New thread** after the macOS traffic lights, followed by a frameless Search trigger and **⌘K** for the Kit command palette.
- Show a `24 px` filter row when projects or active work exist. The project picker offers **All**, **Personal**, and each workspace with its marker. A workspace selection has a clear action. The other control filters active work (`Waiting` / `Active`), surfaces the waiting count, and toggles via **⌘.**.
- Render one flat virtual list with at most three sections. **Needs You** comes first and covers pending approvals, questions, failures, and waiting subagent threads (labeled `↳ parent`). **Pinned** starts in most-recent order and supports explicit drag ordering, context-menu pinning, and **⌘⇧P**. **Recent** shows remaining root timeline threads newest first (keeping settled/running subagents out of Recent). Omit empty sections and omit the Recent heading when it stands alone.
- Use a `32 px` primary row aligned to the left plumb line with a `16 px` status column, `13 px` title, and fixed monospaced time or amber `wait` slot. Use `●` for Needs You, `◐` for Running, `×` for Failed, a faint `•` for unread, and silence for settled, read threads.
- Under the primary row, an optional `11 px` monospaced line aligned directly under the title shows the workspace's marker icon/glyph or a `6 px` muted color dot and its name, plus concise telemetry (`+A −D`, Harness, remote host).
- Keep host status, **⌘K**, and Settings in a `32 px` footer separated cleanly by whitespace (zero horizontal divider). Present actionable advisories and transient Undo beside the footer.
- Dock the sidebar when the conversation can retain at least `420 pt`. At narrower widths, use the compact drawer and preserve scroll position. Double-clicking the resize edge restores its default width.

## Transcript, Subagents, and Composer

- **Right-aligned User Messages (Texture A):** Align user messages to the right inside the bounded `720 px` reading column (`max-w: 72%`, shrinking to content width for short prompts). Style with a subtle `4–5%` flat tint (`#141417` on `#09090B` dark; `#F4F4F5` on `#FFFFFF` light), a whisper-thin `1 px` hairline (`~6%`), `8 px` corner radius, and `10 px 14 px` padding.
- **Zero Scattered Action Buttons:** Do not render per-message `Copy` / `Rewind` / `Fork` button bars under user or assistant messages, and do not render a `Copy` button on code blocks.
- **Ghostty Copy-on-Select & Native Context Menu:** Selecting text in the transcript automatically copies clean plain text or Markdown (with internal directive markers stripped) to the clipboard and flashes a 1 s `Copied` indicator in the bottom statusline, alongside **⌘C**. Route message and code-block actions (**Copy**, **Copy as Markdown**, **Copy code**, **Rewind**, **Fork**) exclusively through native `ContextMenu`.
- **Ghostty + Rex Typography & Optical Contrast:** Support **Comfortable** (default) and **Compact** transcript density in **Settings > General**, plus **⌘=**, **⌘-**, and **⌘0** content zoom.
  - **Comfortable:** `14 px` prose / `1.65` line-height, `14 px` / `1.55` user prompt, `H1 17 px` / `H2 15.5 px` / `H3 14 px`, `12.5 px` / `1.55` inline `code` and code blocks (`1.5 px` smaller than prose), `12 px` mono telemetry, `12 px` paragraph gap, `28 px` turn gap.
  - **Compact:** `13 px` / `1.55` prose, `12 px` / `1.50` code, `22 px` turn gap.
  - **Contrast:** Dark mode prose `#E4E4E7` (bold `#FAFAFA`, muted `#71717A` on `#09090B`); light mode prose `#18181B` (muted `#71717A` on `#FFFFFF`).
  - **Code & Links:** Inline `code` uses no border, a `5%` tint, and `3 px` radius. Code blocks use a flat tint and single-line language header with no `Copy` button. Enable `TextRecognizer::file_paths` clickable workspace file links in prose.
- **Subagent Live Rows & Header Lineage:** Delegated/child threads render in the parent transcript as compact monochrome Rex rows (`▸ subagent · Title · ◐ running / ✓ settled / ! waiting · ↗`) clickable to drill in, with **⌘[** / **⌘]** back/forward navigation backed by `octara::Router`. When viewing a lineage thread, the `32 px` header displays clickable ancestor breadcrumbs (`octoii / Parent / Child`), and clicking the breadcrumb title or pressing **⌘⇧L** opens a lightweight `Popover` listing the family tree. Deep debug metadata (**Thread info**: ID, workspace path, model, tokens/cost, events) lives in the **⌘K** command palette.
- Group consecutive tool calls into a compact expandable ToolRun. Render validated `octara.scene/2` cards in the reading flow.
- Detach from the tail when the reader scrolls upward. Reattach within `4 px` of the end or when choosing **↓ Jump to latest**, overlaid cleanly at the bottom edge of the transcript without stealing scroll viewport space and preserving composer focus.
- The host-owned `SecuritySurface` presents routine approvals inline and places protected approvals, credentials, plans, and questions on a single-column left-aligned grid (`Octoii Security`).
- Use the compact single-row (`~36 px`, growing up to 6 lines) frameless soft-surface Composer (`+` attach trigger on the left, editor in the center, inline frameless mono `model · effort` + send/stop on the right), paired with ghost-text selectors (`<= 6` items in clean checkmarked `Popover` + `Listbox`; `> 6` items with frameless auto-focused filter). Preserve Steer, Queue, Stop, and draft restoration on Rewind.

## Right Workbench

- Split the right workbench from the transcript with one vertical `1 px` hairline—zero `Thread Details` route or floating card, and only ONE clean right-panel toggle in the header. Use Octara `Resizable` with a wider invisible pointer target and double-click reset.
- Use a `32 px` flat tab strip (`1.5 px` bottom indicator on the active tab, zero pills, hover-only `×`), holding only `+` and `↗` (`pane.zoom`, **⇧⌘Return**) on the right. Closing the last tab collapses the panel automatically.
- **Changes:** One quiet `28 px` top bar (`Uncommitted ▾ · N files +A −D · path`, optional `Send N comments ↵` when draft line comments exist, and `⋯` popover for Unified/Split layout, Refresh, Commit, and Revert). Hide `@@` hunk headers and support click-gutter / context-menu line comments.
- **Terminal:** Full-bleed monochrome PTY canvas (`12.5 px` / `19.5 px` rows) starting directly under the tab hairline, with Lock/Unlock, Clear, and Quote actions in the right-click context menu.
- **Files:** `28 px` path breadcrumb + `/` search filter + **⌘[** back to the file tree + right-click `Quote in composer` context menu.
- **Browser:** `32 px` nav bar (`← → ↻`) + frameless-until-focused monospaced URL bar + external open action, with WebView directly below the hairline. **⌘L** focuses the address, Escape cancels edits, `[` and `]` traverse browser history, and **⌘R** reloads or stops.
- **Artifact & Surface:** Match thread typography, zoom, and pure matte canvas.
- Adapt large Diff, Terminal, and File content through `ExternalTextSource` and `ExternalExtentSource`. Compact `Workbench` panels participate in native route history.

## Settings

Use two columns on the unified pure canvas matching the window, with zero row-divider lines (`20–24 px` vertical spacing), frameless `4%` / `10%` active fills for `Segmented` (`System / Light / Dark`, `Comfortable / Compact`) and soft frameless inputs, and clean separation before **Keyboard shortcuts**. **General**, **Models & Harnesses**, **Accounts**, **Workspaces**, **Extensions**, and **Secrets** share the same typed registry for navigation, weighted search, and rendering. **General** owns Appearance mode, **Window transparency**, **Transcript density**, **Copy on select**, font preferences, reduce motion, reset appearance, launch at login, and keyboard shortcuts.

The same form state serves compact and wide layouts. One leave guard handles unsaved edits. Account operations remain scoped to the selected host. Secrets use host authentication and stay outside search, semantics, logs, snapshots, and extension rendering.

## Terminal parity

1. Represent hierarchy with semantic `Border::{None, Hairline, LeadingRail}`.
2. Use typed `StatusGlyph` and `ActionGlyph`. GUI renders vectors. A terminal backend maps these to single-cell symbols.
3. Give every hover action a keyboard or explicit command path. Use declarative regions and borrowed text sources for geometry.
4. Use semantic `ScenePacket` primitives so tables and progress keep their meaning and order in a terminal renderer.

See [M4B workbench acceptance](ARCHITECTURE.md#m4b-workbench-acceptance) for renderer-independent interaction coverage and native performance measurements.
