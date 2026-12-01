# Octoii UI design

Rex is the visual reference for Octoii. The workbench brings the Superlogical and Ghostty terminal aesthetic to one native interface. [Architecture](ARCHITECTURE.md#6-native-presentation-and-design-system) owns rendering and host boundaries. [Tools](TOOLS.md) owns action authority.

## Visual principles

1. Use a single opaque `ColorToken::Background` canvas. It is white in Light mode and deep neutral in Dark mode. The sidebar, headers, transcript, Composer, statusline, and right workbench share the canvas. Separate regions with 1 px hairlines at 6–10% opacity and keep chrome free of shadows.
2. Use system sans-serif for conversation and monospace with tabular numbers for times, branches, diff counts, tools, model names, shortcuts, and other telemetry.
3. Keep corners small at 4–6 px and use `Radius::Concentric` for nested shapes. Align text and controls to common left edges.
4. Keep roughly 95% of the canvas neutral. Reserve color for focus, unread state, approvals, failures, and changes. Keep selected rows faint and use local contrast when the content needs it, such as change marks and code. Repeat color signals with text or glyphs.
5. Use a 22 px statusline for the Composer's environment, context, and shortcuts. Keep it subordinate to the reading flow.

Start with default Octara Kit component styling. Compose layout, matte material, and product semantics through typed Octara styles. Each region has one native scroll owner.

## Sidebar

- Use a 36 px titlebar. Put the sidebar toggle and **New thread** after the macOS traffic lights. New threads inherit the current project filter. Use one Kit search field and **⌘K** for the Kit command palette.
- Show a 24 px filter row when projects or active work exist. The project picker offers **All**, **Personal**, and each workspace with its marker. A workspace selection has a clear action. The other control filters active work and surfaces the waiting count.
- Render one flat virtual list with at most three sections. **Needs You** comes first and covers pending approvals, questions, and failures. **Pinned** starts in most-recent order and supports explicit drag ordering, context-menu pinning, and **⌘⇧P**. **Recent** shows the remaining timeline newest first. Omit empty sections and omit the Recent heading when it stands alone. The same projection drives keyboard navigation.
- Use a 32 px primary row with a 16 px status column, 13 px title, and fixed monospaced time or amber `wait` slot. Use `●` for Needs You, `◐` for Running, `×` for Failed, a faint `•` for unread, and silence for settled, read threads. The slot exposes an explicit menu on desktop hover without moving text. Keyboard and touch can reach the same actions.
- Under the primary row, an optional 11 px monospaced line shows the workspace's emoji or a 6 px muted color dot and its name. Hide that name in single-project results. Show at most two or three useful details such as working-tree changes, Harness, or remote host. Personal threads with no extra details stay at 32 px. Workspaces settings owns the optional emoji and subdued color.
- Keep host status, **⌘K**, and Settings in a 32 px footer below a hairline. Present actionable advisories and transient Undo beside the footer.
- Dock the sidebar when the conversation can retain at least 420 pt. At narrower widths, use the compact drawer and preserve the sidebar scroll position. Double-clicking the resize edge restores its default width.

## Transcript and Composer

- Give prompts and replies the same left edge. Distinguish prompts with a 2 px leading rule and spacing on the shared background. The Composer shares the 736 px reading measure. Reserve action-bar geometry so hovering or expanding controls preserves the reading anchor.
- Group consecutive tool calls into a compact expandable ToolRun. Mount details on expansion and preserve the visible row anchor. Render validated `octara.scene/2` cards in the reading flow.
- Detach from the tail when the reader scrolls upward. Reattach within 4 px of the end or when the reader chooses **Jump to latest**, preserving focus. Octara's paced text and native reveal handle streaming. Respect reduced motion and keep the live-to-durable replacement anchored.
- The host-owned `SecuritySurface` presents routine approvals inline and places protected approvals, credentials, plans and questions on a hairline surface. Escape collapses the interaction to a pending summary. Restore focus on reopening.
- Use the shared background inside the Composer and keep its hairline constant. Grow to eight lines, or three while an inline question is open. An active IME composition owns Enter. Use MarkdownComposer and stock completion components. Preserve Steer, Queue, Stop, and draft restoration on Rewind.

## Right workbench

- Split the right workbench from the transcript with one visible 1 px hairline. Use Octara `Resizable` with a wider invisible pointer target for accessibility and double-click reset.
- Use a single flat Kit tabs strip. Keep Changes, Terminal, Files, Browser, Artifact, and Surface on the same matte background with restrained hairlines and monospaced telemetry.
- Browser and Preview use one 32 px navigation row. Place Back, Forward, Reload, a monospaced URL field, Open externally, and Close in that row as Kit controls. The WebView fills the area directly below the hairline.
- Enter visits the address. Bare loopback addresses (`localhost`, `127.0.0.1`, `[::1]`) use HTTP. Other bare hosts use HTTPS. The platform modifier with L focuses and selects the address, Escape cancels edits, [ and ] traverse history, and R reloads or stops the active load. The address follows page navigation.
- Keep one authoritative file tree. Compress single-child directories and retain expansion by real path. Use the narrow Jump to File drawer and select Unified diff on compact screens while preserving the desktop preference.
- Adapt large Diff, Terminal, and File content through `ExternalTextSource` and `ExternalExtentSource`. Bound large and binary previews. Use validated `ScenePacket` content for declarative surfaces. Compact **Thread Details** and the workbench participate in native route history.

## Settings

Use two columns with one Kit search field and six sections. **General**, **Models & Harnesses**, **Accounts**, **Workspaces**, **Extensions**, and **Secrets** share the same typed registry for navigation, weighted search, and rendering. General owns System, Light, and Dark mode, font preferences, and reduced motion. Keep the window matte and opaque.

The same form state serves compact and wide layouts. One leave guard handles unsaved edits. Account operations remain scoped to the selected host. Secrets use host authentication and stay outside search, semantics, logs, snapshots, and extension rendering.

## Terminal parity

1. Represent hierarchy with semantic `Border::{None, Hairline, LeadingRail}`.
2. Use typed `StatusGlyph` and `ActionGlyph`. GUI renders vectors. A terminal backend maps these to single-cell symbols.
3. Give every hover action a keyboard or explicit command path. Use declarative regions and borrowed text sources for geometry.
4. Use semantic `ScenePacket` primitives so tables and progress keep their meaning and order in a terminal renderer.

See [M4B workbench acceptance](ARCHITECTURE.md#m4b-workbench-acceptance) for renderer-independent interaction coverage and native performance measurements.
