# Octoii Workbench and Stage

[Display Server RFC](rfcs/0004-octara-display-server.md) defines the display contract. The shared UI lives in the single `octoii-ui` crate. It uses Octara 0.6 and Octara Kit’s default theme, tokens and controls. `apps/octoii-desktop` supplies the native window, the VT adapter and the Metal capture host.

## Workbench

The Workbench reads authorized Catalog and Session volumes through `octoii-client`. It displays Session navigation, Proc status, structured Proc entries and approval receipts. Offline intents appear as **Pending host** until an authoritative receipt arrives. **Accepted**, **Expired** and **Executed** remain distinct.

All structured drivers publish the same seven kinds of Proc entries. The Stage renders them in an Agent Block. Messages render as Markdown, reasoning and consecutive exploration steps start collapsed, file edits open their recorded diff, and SubProc cards open a Peek that can be promoted to a split. The CLI follows these same events through `octoii proc watch [--json]`.

## Stage

Stage opens authorized Blocks through `octoii/ui/v1`. A Block keeps its identity as its pane moves. Agent opens stay passive. A human can explicitly focus a Block or take control of a Terminal. Native terminal input requires both focus and a valid controller grant. Closing the pane detaches the viewer and leaves the PTY running.

A citation carries the original Session, Proc instance, committed source and selected range. Sending it revalidates that source through the daemon. Switching the viewed Block leaves the draft anchored to its original source.

## Host boundaries

Octara 0.6 supplies the shared controls and semantic model. The native host owns `SecuritySurface`, the terminal controller and PNG recomposition. The export renderer selects authorized Block draws from one frame before passing them to PaintedCapture. Sensitive host content is redacted in semantic observations and excluded from export. A terminal requires a separate capture grant and an explicit capture request. A Browser snapshot requires the registered preview’s capture permission. Cached or dependent textures and host security content stay outside the exported draw set.

The macOS **Shortcuts → Review init.ts…** menu previews the exact bindings before installation. Reviewed bindings can close Peek or show the Workbench for the current window. The script has no privileged host methods and shortcuts carry no approval authority.
