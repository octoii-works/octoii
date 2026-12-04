# Siphon Octoii bridge

The bridge implements the Octoii Durable extension traits at revision
`8b8f374b50de61d72a34a22e3f6b5994507e30c3`. Only the bridge and the workspace
facade can depend on these traits. The core scope, storage, and scheduling
crates remain independent of the upstream host.

- **Storage.** Supply a scope factory and a trusted tenant to
  `SiphonObjectStore`. It maps each upstream object to a Siphon scope and
  commits state, alarm deadlines, effect tracking and cursor-ordered events
  under the same lease and parent CAS. Run one upstream single-writer namespace
  per scope and give independent hosts different admitted writer identities.
- **Events.** Upstream snapshot and cursor queries read the durable event table.
  `wait_for_events` subscribes before checking the event suffix and reads the
  durable cursor after each DeltaRing notification or reset. It can drive a live
  SSE handler without retaining values in a subscriber queue.
- **Effects.** `SiphonEffectRunner` dispatches bounded native work using
  `siphon_durable::EffectRunner`. Dropping its upstream future drops the
  Siphon effect future. The storage adapter remembers the started epoch.
  Upstream recovery receives its unit `Interrupted` variant, and Siphon
  callers can restore the epoch from the persisted record.
- **Placement and authorization.** `SiphonObjectLocator` derives the scope
  from length-delimited tenant, namespace and key, and resolves it through
  the host's placement function. The trusted host verifies a signed request
  against its expected scope and operation, supplies the decrypted capability
  policy, and passes the bound `AuthContext` to the router. The capability
  guard then applies the current scope grants and approval rules.

The `native` feature enables the upstream HTTP/MCP guard and the native effect
worker. Wasm builds use local object storage and effect futures.

The native end-to-end tests serve HTTP over loopback with both MemStore and
PackStore. They exercise MCP calls, cursor-based SSE replay and live delivery,
and interruption recovery after the host runtime is stopped.
