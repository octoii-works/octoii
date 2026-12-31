# Octoii 架构设计

Octoii 是一个基于 **Zig 0.17.1** 的确定性、跨平台 Coding Agent 内核与宿主体系。核心目标是：**内核极简纯粹且可独立发行，宿主无 UI 且可复用，扩展默认关闭且零内核侵入，多端与外部协议（ACP v2）对称接入**。

---

## 一、核心架构原则

1. **单一确定性内核（`Thread`）**
   - 所有对话推进、工具准入、钩子、上下文投影、压缩调度与持久恢复都收束在 `Thread.step(Input) -> []const Output`（有序 `Event` 与 `Effect` 切片）中。
   - 内核零环境 I/O、零隐式时钟、零随机数、零可变全局状态；所有外部输入、时间戳、存储确认与工具结果均由宿主显式注入。
   - 顶层状态拆为 8 个正交成员（[packages/core/src/thread/state.zig](../packages/core/src/thread/state.zig)）：`gpa`、`id`、`settings`、`caps`、`store`、`phase`（互斥生命周期 `.idle | .active | .summarizing | .preparing`）、`exchange`（互斥异步往返 `.none | .commit | .restore | .lookup | .discover`）、`runtime`。
2. **先提交确认，再派发副作用**
   - 完整模型快照确认后才提交助手消息并派发工具批次（只读批次最多 8 路并发，串行工具顺序执行）。
   - 未确认的存储提交必须先核实真实落盘结果，绝不猜测成功或盲目重试不安全副作用。
3. **固定环境绑定（Immutable `ExecutionEnv`）**
   - 每个 `Thread` 在其生命周期内绑定固定 `ExecutionEnv`（文件系统与可选 Shell）；更换执行环境须由宿主为新 `Thread` 或 `fork` 目标提供新的 `ExecutionEnv`（CLI 中的 `/new` 与 `/fork` 复用当前进程工作目录）。
4. **外部工具统一经 Code Mode 暴露**
   - 模型顶层仅见受控的内置工具与 `execute`；所有外部工具（MCP、扩展工具）均通过 QuickJS-ng Code Mode（`tools.<ns>.<name>`）以统一准入、钩子与确定性重放机制调用。
5. **可插拔存储与独立扩展**
   - 内核只依赖抽象 `Store`（`load` / `commit`）；原生默认提供零依赖 `DiskStore`，宿主可自由替换为 SQLite、IndexedDB 或远端数据库。
   - `skills`、`heuristics` 等非核心能力全部作为默认关闭的独立扩展（`packages/extensions/`），零内核字段耦合。

---

## 二、当前 Monorepo 代码组织

```text
octoii/
├── build.zig / build.zig.zon         # Monorepo 聚合构建（引用 packages/core 路径包，装配各模块与探针）
├── packages/
│   ├── core/                         # 【独立发行】纯便携内核：Zig 包 + C ABI v3 + WASI reactor
│   │   ├── build.zig / build.zig.zon # 唯一 C 依赖声明点（stb / resize / webp / quickjs_ng）
│   │   ├── include/octoii.h          # C ABI v3 公开头文件
│   │   └── src/
│   │       ├── root.zig              # 公共库入口 (@import("octoii_core"))
│   │       ├── ids.zig / event.zig / effect.zig / context.zig
│   │       ├── message.zig + message/
│   │       ├── thread.zig + thread/  # Thread 状态机、state、dispatch、reads、recovery、schedule、commit、script、window
│   │       ├── storage.zig + storage/
│   │       ├── model.zig + model/    # Responses / Completions / Messages 三协议、SSE、用量计费与重试
│   │       ├── tools.zig + tools/    # 6 个内置工具、Schema 校验、Hooks、分页检索与批量 edit
│   │       ├── codemode.zig + codemode/ # QuickJS-ng 运行时、目录注入、执行日志与脚本输出
│   │       ├── env.zig + env/ + codec/  # ExecutionEnv 契约、MemoryFS、AGENTS.md 发现与图像/EXIF
│   │       ├── embedding.zig + embedding/ # JSON Wire v2 会话封装
│   │       └── abi.zig               # C ABI v3 与 WASI reactor 导出
│   ├── extensions/                   # 【可选扩展，默认关闭，仅依赖 octoii_core】
│   │   └── src/
│   │       ├── root.zig              # (@import("octoii_extensions"))
│   │       ├── skills.zig            # 可选 SKILL.md 元数据发现扩展 (--skills / "skills": true)
│   │       └── heuristics.zig        # 可选模型自维护工作区启发式扩展 (--heuristics / "heuristics": true)
│   ├── host/                         # 【无 UI 原生运行时底座，依赖 octoii_core + octoii_extensions】
│   │   ├── schemas/                  # config.schema.json、project-config.schema.json
│   │   └── src/                      # root.zig (@import("octoii_host"))、DiskStore、Driver、NativeFS、NativeShell、HTTP、OAuth/Auth、Config 与 tests/
│   ├── mcp/                          # 【独立可选 MCP 客户端，依赖 octoii_core + octoii_host】
│   │   ├── schemas/                  # mcp.schema.json、project-mcp.schema.json
│   │   └── src/                      # root.zig (@import("octoii_mcp"))、client、config、transport、discovery、modern、elicitation、resources、shared、tests
│   └── acp/                          # 【双向 ACP v2 协议层与运行时，wire 零依赖，运行时依赖 core + extensions + host】
│       ├── schemas/                  # acp-v2.schema.json、meta.json（官方 ACP v2 规范快照）
│       └── src/                      # wire.zig (@import("octoii_acp_wire"))、root.zig (@import("octoii_acp"))、protocol、framing、session_state、transport、client、agent、tests
├── apps/
│   └── cli/                          # 【终端 TUI 前端 + `octoii --acp` / `octoii --connect`，装配 core + extensions + host + mcp + acp】
│       └── src/                      # main.zig、cli.zig、acp_mcp.zig、acp_client.zig、interaction.zig、login.zig、terminal.zig、tool_report.zig
├── docs/                             # 架构、规范、嵌入参考与路线图
└── probes/                           # 跨宿主与端到端验证套件（含 probes/acp.py 与 probes/acp_2b.py）
```

依赖方向由 Zig 模块 `.imports` 强制无环：

```text
                 packages/core  (独立发行：Zig / C ABI / WASI，零仓库内依赖)
                  ▲     ▲     ▲
                  │     │     └────────────────┐
      extensions ─┘     │                      │
         ▲              │                      │
         └─────── packages/host ◄── packages/mcp
                    ▲       ▲                  ▲
      packages/acp ─┘       └────────┬─────────┘
     (双向 ACP v2，wire 零依赖)      apps/cli
```

---

## 三、多端与双向 ACP v2 演进蓝图

在已落地的 Monorepo 分层与 `packages/acp` 双向 ACP v2 协议层之上，后续将扩展原生移动端与桌面端应用，保持严格单向依赖：

```text
                 packages/core  (独立发行：Zig / C ABI / WASI)
                  ▲     ▲     ▲
                  │     │     └────────────────┐
      extensions ─┘     │                      │
         ▲              │                      │
         └─────── packages/host ◄── packages/mcp
                    ▲       ▲
      packages/acp ─┘       └──────────┬──────────────────┐
     (双向 ACP v2)                  apps/cli          apps/macos
          ▲                                         apps/ios & android
          └────────── bindings/{swift,kotlin} ───────────┘
```
