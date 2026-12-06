# Octoii native window

The desktop uses the default Octara 0.7 theme and controls. See the [unified shell RFC](rfcs/0006-unified-shell-and-directives.md) for the shell and the [Display Server RFC](rfcs/0004-octara-display-server.md) for the authenticated Block contract.

One open Session occupies one tab. The window can show top tabs, a sidebar grouped by Host and Workspace, or a Focus canvas. Radar filters activity in place within its Host and Workspace groups. Zoom, Peek, filtering, and the focus of each window are local presentation state.

Agent Blocks render the seven Proc entry kinds from verified Session data. Markdown, recorded diffs, and Peek use the same document components. Offline approval intents display **Pending host** until an authoritative receipt arrives. **Accepted**, **Expired**, and **Executed** are distinct states.

Authorized Blocks open through `octoii/v1` and retain their identity as panes move. Agent opens stay passive. A human can take control of a Terminal, and input requires both focus and a current controller grant. Closing the pane detaches its viewer. The PTY continues running.

Citations carry the original Session, exact Proc instance, committed source, and selected range. The daemon revalidates the source when sending a draft.

The native host owns SecuritySurface, terminal control, and PNG recomposition. Security confirmations accept an explicit click or Command-Return. The macOS host offers `--require-biometrics` for optional Touch ID after that gesture. Biometrics are off by default. SecuritySurface is sensitive in the semantic tree. Capture passes authorized Block draws to PaintedCapture. A terminal requires both an explicit capture request and its separate permission. A Client Browser mounts a native WebView with its own authenticated control lease. Native WebView pixels, sensitive subtrees, and dependent cached textures are excluded from PNG export. Browser capture requests fail closed until authorized native pixels can enter PaintedCapture.

On macOS the **Shortcuts → Review init.ts…** menu presents bindings before installation. Reviewed bindings can close Peek or return to Session navigation. Shortcut bindings carry no approval authority.
