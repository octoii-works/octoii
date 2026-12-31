# Octoii 路线图

## 当前基线

当前 `main` 已完成核心精简、零包袱清理与跨宿主验证：

- **便携内核**：`Thread`（8 个顶层分组字段 + 互斥 `phase`/`exchange`）、Responses / Completions / Messages 三协议、6 个内置工具、8 路并行只读调度、QuickJS-ng Code Mode、同步 Markdown 压缩、可插拔 `Store` 与 `DiskStore`。
- **跨宿主嵌入**：C ABI v3、JSON Wire v2、WASI reactor（Node & Chrome 逐帧一致）。
- **原生宿主与 MCP**：无状态 `2026-07-28` 与有状态 `2025-11-25` MCP 客户端（拆分 `src/mcp/`）、OAuth/API Key 凭据管理、交互终端与离线 Schema 校验。
- **可选扩展**：`extensions/skills`（`SKILL.md`）与 `extensions/heuristics`（模型自维护工作区启发式），默认关闭。
- **发布流水线**：GitHub Actions 仅在 `v*` tag 或手动 `workflow_dispatch` 触发全平台校验与 5 目标 ReleaseSafe 打包。

---

## 下一阶段里程碑

### 1. Monorepo 重组与 `core` 独立发行
- [ ] 按 [ARCHITECTURE.md](ARCHITECTURE.md) 拆分为 `packages/{core,extensions,mcp,host}` 与 `apps/cli`，将 4 份 JSON Schema 归位到宿主包内。
- [ ] 确保 `packages/core` 可独立 `zig build` / `zig build test` / 发行（Zig 包、`liboctoii.a` + `octoii.h`、`octoii-reactor.wasm`），不依赖 `mcp`、`host` 或终端代码。
- [ ] 同步更新顶层 `build.zig`、`.github/workflows/{ci,release}.yml` 与全部探针路径。

### 2. 双向 ACP v2 协议层（`packages/acp`）
- [ ] 基于 **ACP v2** 设计并实现独立的 `packages/acp` 协议编解码与状态映射（零旧版本兼容包袱）。
- [ ] **Agent 侧**：将 Octoii `core` + `host` + `extensions` 暴露为标准 ACP v2 Agent（会话、流式增量、工具进度/Diff、权限审批、取消、客户端代理 `ExecutionEnv`）。
- [ ] **Client 侧**：使 Octoii 多端前端可通过 ACP v2 连接 Octoii 远端/本地守护进程及外部 ACP v2 Agent。

### 3. 多端原生应用与 FFI 绑定
- [ ] `bindings/swift`（XCFramework）与 `bindings/kotlin`（Android JNI），复用 `packages/core` C ABI v3 与 `packages/acp`。
- [ ] 推进 `apps/macos`、`apps/ios`、`apps/android` 原生客户端（本地轻量运行 + 远程连接 ACP v2 宿主）。

### 4. 可选存储后端扩展
- [ ] 作为可选宿主后端提供 `SqliteStore`（WAL 模式），同时支持 `Thread` `Store` 与 `heuristics.Store`，不影响核心库零依赖特性。
- [ ] 主流 Provider 直连线上端点按需实测（OpenAI / Anthropic / DeepSeek / OpenRouter）。
