# Octoii 路线图

## 当前基线

当前 `main` 已完成核心精简、零包袱清理与跨宿主验证：

- **便携内核**：`Thread`（8 个顶层分组字段 + 互斥 `phase`/`exchange`）、Responses / Completions / Messages 三协议、6 个内置工具、8 路并行只读调度、QuickJS-ng Code Mode、同步 Markdown 压缩与可插拔抽象 `Store`。
- **跨宿主嵌入**：C ABI v3、JSON Wire v2、WASI reactor（Node & Chrome 逐帧一致）。
- **原生宿主与 MCP**：无状态 `2026-07-28` 与有状态 `2025-11-25` MCP 客户端（`packages/mcp/`）、`DiskStore` / `Driver` / OAuth 与 API Key 凭据管理（`packages/host/`）、交互终端（`apps/cli/`）与离线 Schema 校验。
- **可选扩展**：`packages/extensions/src/skills.zig`（`SKILL.md`）与 `packages/extensions/src/heuristics.zig`（模型自维护工作区启发式），默认关闭。
- **发布流水线**：GitHub Actions 仅在 `v*` tag 或手动 `workflow_dispatch` 触发全平台校验与 5 目标 ReleaseSafe 打包。

---

## 下一阶段里程碑

### 1. Monorepo 重组与 `core` 独立发行
- [x] 按 [ARCHITECTURE.md](ARCHITECTURE.md) 拆分为 `packages/{core,extensions,host,mcp}` 与 `apps/cli`，将 4 份 JSON Schema 归位到宿主包内（`packages/host/schemas/`、`packages/mcp/schemas/`）。
- [x] 确保 `packages/core` 可独立 `zig build` / `zig build test` / 发行（Zig 包、`liboctoii.a` + `octoii.h`、`octoii-reactor.wasm`），不依赖 `mcp`、`host`、`extensions` 或终端代码。
- [x] 同步更新顶层 `build.zig`、`.github/workflows/ci.yml` 与全部探针路径。

### 2. 双向 ACP v2 协议层（`packages/acp`）
- [x] 基于官方 **ACP v2** schema（`packages/acp/schemas/acp-v2.schema.json`，严格 `protocolVersion = 2`，拒绝非 2 返回 `-32022`）实现纯便携编解码、有界 NDJSON 帧与状态投影（`octoii_acp_wire`，Native + WASI）。
- [x] **Agent 侧（2A）**：将 Octoii `core` + `host` + `extensions` 暴露为标准 ACP v2 Agent（`octoii --acp`，覆盖会话生命周期、非阻塞 `session/prompt`、流式 `session/update`、内置工具、`idempotencyKey`、运行中 Steering/配置切换、`session/cancel` 与 `session/resume` 回放）。
- [x] **Client 侧（2A）**：提供双向 `Client`（支持 `MemoryTransport`、`StdioTransport`、`ChildProcessTransport`、流式状态投影与反向权限/表单回调），完成 `Client <-> Agent` 闭环测试与 `probes/acp.py` 端到端校验。
- [x] **阶段 2B 扩展**：CLI Client 模式（`octoii --connect`）、权限审批拦截（`octoii --acp --approval` + `session/request_permission`）、会话 `mcpServers` 透传（经薄 `McpBridge` 注入，零 `acp -> mcp` 依赖）、MCP Elicitation 桥接（`elicitation/create` / `elicitation/complete`）与认证扩展能力（`auth/status`、`auth/login`、`auth/logout`、`auth/status_update`）。

### 3. 多端原生应用与 FFI 绑定
- [ ] `bindings/swift`（XCFramework）与 `bindings/kotlin`（Android JNI），复用 `packages/core` C ABI v3 与 `packages/acp`。
- [ ] 推进 `apps/macos`、`apps/ios`、`apps/android` 原生客户端（本地轻量运行 + 远程连接 ACP v2 宿主）。

### 4. 可选存储后端扩展
- [ ] 作为可选宿主后端提供 `SqliteStore`（WAL 模式），同时支持 `Thread` `Store` 与 `heuristics.Store`，不影响核心库零依赖特性。
- [ ] 主流 Provider 直连线上端点按需实测（OpenAI / Anthropic / DeepSeek / OpenRouter）。
