# Archived RFCs (`0004`–`0010`)

本目录保存已被现行架构彻底取代的历史 RFC，仅作演进脉络留档，不再作为工程或设计依据。

| 已归档 RFC | 归档原因 | 现行替代真源 |
| :--- | :--- | :--- |
| `0004-octara-display-server.md` | `WindowService` / `Block` / `PaintedCapture` 服务端窗口协议已退役 | [RFC-0011.1](../0011.1-kernel-slimming-and-dewindowing.md) · [RFC-0017](../0017-headless-ui-host-model-and-protocol-deltas.md) |
| `0005-architecture-simplification-and-unification.md` | Phase 5A M2.5 过渡精简，已被四层 DAG 重构取代 | [RFC-0011](../0011-non-ui-architecture-overhaul.md) |
| `0006-unified-shell-and-directives.md` | 基于 `octara 0.7` 的旧单壳 UI 方案已归档至 `backup/ui-phase-r1` | [RFC-0011](../0011-non-ui-architecture-overhaul.md) · [RFC-0016](../0016-mobile-ui-and-octara-08-architecture.md) |
| `0007-browser-and-headless-operations.md` | 内置 CDP 浏览器已物理剥离为独立 `octoii-browser` MCP sidecar | [RFC-0011.1](../0011.1-kernel-slimming-and-dewindowing.md) |
| `0008-memory-mesh-mobile-and-extensibility.md` | 内核 `memory` CRUD、`scripts/init.ts` 与旧移动端方案均已退役 | [RFC-0012](../0012-three-layer-extensibility-and-plugins.md) · [RFC-0014](../0014-synced-home-and-userland-memory.md) · [RFC-0016](../0016-mobile-ui-and-octara-08-architecture.md) |
| `0009-apple-native-glass-ui-and-settings.md` | `octara 0.7` 桌面/移动 UI 调研与旧分屏拍平方案已取代 | [RFC-0016](../0016-mobile-ui-and-octara-08-architecture.md) · [RFC-0017](../0017-headless-ui-host-model-and-protocol-deltas.md) |
| `0010-octara-upstream-requirements.md` | 针对 `octara 0.7` 纯自绘的上游提案，已被 `octara 0.8` 混合原生架构取代 | [RFC-0016](../0016-mobile-ui-and-octara-08-architecture.md) |
| `0010-unified-minimal-ui-refactor.md` | `octara 0.7` 旧 UI 重构方案已取代 | [RFC-0016](../0016-mobile-ui-and-octara-08-architecture.md) · [UI_DESIGN.md](../../UI_DESIGN.md) |
