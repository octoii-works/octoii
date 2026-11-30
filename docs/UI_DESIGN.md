# Octoii UI design

This is the UI and interaction specification for M4B and later. [Architecture](ARCHITECTURE.md#6-native-presentation-and-design-system) owns rendering and shell constraints. [Tools and extensions](TOOLS.md) owns tool authority. [Orca v1.4.214](https://github.com/stablyai/orca/releases/tag/v1.4.214) informs workspace navigation and change review. [Paseo v0.18.1](https://github.com/getpaseo/paseo/releases/tag/v0.18.1) informs agent attention, queueing and remote workspace controls.

## Visual principles

1. Separate flat chrome and matte floating surfaces with 2–4% surface tone changes and 1 px hairlines at 6–10% alpha. Keep chrome free of box shadows. Group related items in the same surface.
2. Use system sans-serif for human language and monospace with tabular numbers for timestamps, branches, diff counts, tool names, durations, model and Harness names, shortcuts and context percentages.
3. Use 4–6 px radii and `Radius::Concentric` for nested shapes. Align the left edges of content, controls and headings. Give rows compact, consistent vertical spacing.
4. Keep roughly 95% of the surface neutral. Reserve color for meaning. Use amber for Needs You, red and green for changes and failures where appropriate, and a small accent for focus or unread. Convey those states with text or glyphs as well.
5. Use a 22–24 px Utility Belt for quiet status and shortcuts. Keep it subordinate to the transcript and input.

Use one native view hierarchy and one scroll owner per region. Exclude separate card templates for three attention states, a JSON layout-template engine for the shell, DOM portals and view transitions, nested scroll views, and silent long-press archive. Render typed Octara views and validated inline scenes.

## Sidebar and AppRail

- Start with threads and account controls on a single host without workspaces. Reveal workspace, Harness and host grouping as those entities are added. Hide the Host label when there is only one host.
- Keep AppRail 40 px wide and outside the scroll area. Use 28 × 28 px controls at a 38 px pitch. Collapse secondary entries from the bottom up and keep Account and Settings at the bottom.
- Default the sidebar to 248 px and let users resize it within 220–460 px. Use an invisible 9 px resize target with a 1 px highlight on hover or focus. Double-click resets the width. Dock where the center can retain 420 pt, otherwise overlay. Use a native drawer at `Breakpoint::Compact`. Retain scroll position across modes. Use a fused 36 px top bar and leave at least 80 px for the macOS traffic lights.
- Order by Needs You, Running and Settled. Never hide a Needs You, Running or selected item behind folding or truncation. A collapsed header aggregates the state of its hidden children. Remove that aggregate when the group opens.
- Use one pure `project_sidebar -> Vec<SidebarRow>` projection for the one virtual list, keyboard navigation and numbered shortcuts. Up and Down traverse that sequence. Debounce repeat previews by 50–150 ms. Keys 1–9 make relative jumps without changing row width. Compute tree connectors per visible row using rail, branch, elbow and stem segments.
- Keep filters and one-click Reset available on empty results. Place one bounded slot for durable `Advisory` items above the footer. Expose desktop hover actions through keyboard or explicit menus too. On touch, put archive and destructive actions behind a confirmation or explicit menu. A long press never archives a thread.

## Messages and transcript

- Align every human prompt and assistant reply to the same left edge. Use a full-row, faint prompt tint with a 2 px leading rule or a `>` marker. Use 736 px for the reading measure and 960 px in wide mode. The Composer shares the exact content width.
- Anchor action bars to their turns and reserve their geometry so they never move the reading position. Group consecutive calls in one terminal-style `ToolRun` line. Parse and mount details only on expansion. Hold the visible row anchor on expand and collapse.
- Use the host-owned `SecuritySurface`. Routine tool approvals use an inline command row. High-risk approvals, credential input, plans and multi-step questions use a hairline surface. Escape folds the interaction into a one-line summary above the Composer and leaves the request pending. Restore keyboard focus predictably on reopening.
- Treat an upward scroll as an immediate end to tail-follow. Reattach after the reader scrolls within 4 px of the end or explicitly chooses **Jump to latest**. Jump preserves focus. Hold anchors as rows mount and the live tail becomes durable.
- Use a continuous 2 px right-edge prompt ruler and expose its navigation through keyboard controls. Render validated `octara.scene/2` views inline within the reading flow.

## Composer

- Keep the hairline border constant across focus and input changes. Grow to eight lines, or three while an inline question is open. While an IME composition is active, Enter belongs to the editor and cannot submit.
- Use one typed `ComposerControlItem` projection. Configure five levels of progressive compression with 12 px hysteresis. Decide with measured widths and preserve access to overflowed controls.
- During a run, expose Stop and Send. Keep Stop idempotent during an in-flight cancel so a second click cannot act on the next run. Holding Cmd or Ctrl previews Queue or Steer in place. Keep the Queued list collapsible and editable.
- Render a 16 px context ring after a 150 ms visibility delay, without shifting focus. Show the `+A -D` diff capsule when changes are available. Keep the Composer Utility Belt at 22 px.
- Rewind offers conversation, files, or both. Recover the prior prompt into the input only when the draft is empty.

## Right Workbench Drawer

- Use Octara `ExternalTextSource` and `ExternalExtentSource` throughout Diff and Terminal. Keep one file tree ordering authority. Compress single-child directories and store expansion against the deepest real path.
- On wide screens show TreeRail and the Unified/Split selector. Fall back to Unified on narrow screens and preserve the saved desktop preference. Give mobile a Jump to File drawer.
- Bound expensive large or binary previews and give the empty state a direct way to switch files or views. Open line annotations from the `+` in the line-number slot. Aggregate them under Notes with one send-to-agent action.
- Give the left resize edge an invisible 8 px target and native resize semantics.

## Settings, accounts and credentials

- Split settings into **App** and **Host**. Drive rendering and weighted search from one declarative Rust registry. Search updates immediately, expands matching sections and highlights the target. Rank exact setting names ahead of aliases, section and help matches.
- Share one form and validation state across widths. Use a single leave guard for unsaved changes and one focus restore path. Keep an explicit System Default account for local CLI login and key asynchronous account reads and responses by `host_scope`.
- Keep provider detail sections in fixed order, with diagnostics first. Show secrets in a separate high-sensitivity section. Require host authentication, including system biometrics when available, before protected operations. Keep secret values out of search and accessibility text.

## Terminal parity

1. Represent hierarchy with semantic `Border::{None, Hairline, LeadingRail}`. Every boundary remains legible without shadows, translucency or blur.
2. Use typed `StatusGlyph` and `ActionGlyph`. The GUI draws vectors. A terminal backend maps the same values to single-cell Unicode or Nerd Font symbols.
3. Give every hover action a keyboard or explicit command path. Use declarative regions and borrowed text sources instead of pixel offsets to establish structure. Treat each dimension above as a GUI token.
4. Define native `octara.scene/2` card primitives in terms of semantic content. A terminal backend can render the same tables and progress as cells and text while preserving ordering and meaning.

Verify the projections independently of the renderer. Cover empty filters, all attention states, keyboard paths, compact and overlay transitions, live-tail detachment, row anchoring, IME Enter, unchanged drafts on Rewind, and host-scoped settings responses. See the [M4B workbench acceptance](ARCHITECTURE.md#m4b-workbench-acceptance) for native performance gates.
