# Octoii 架构设计

Octoii 是一个基于 **Zig 0.17.1** 的确定性、跨平台 Coding Agent 内核与宿主体系。核心目标是：**内核极简纯粹且可独立发行，宿主无 UI 且可复用，扩展默认关闭且零内核侵入，多端与外部协议（ACP v2）对称接入**。

---

## 一、核心架构原则

1. **单一确定性内核（`Thread`）**
   - 所有对话推进、工具准入、钩子、上下文投影、压缩调度与持久恢复都收束在 `Thread.step(Input) -> []const Output`（有序 `Event` 与 `Effect` 切片）中。
   - 内核零环境 I/O、零隐式时钟、零随机数、零可变全局状态；所有外部输入、时间戳、存储确认与工具结果均由宿主显式注入。
   - 顶层状态拆为 8 个正交成员（[src/thread/state.zig](../src/thread/state.zig)）：`gpa`、`id`、`settings`、`caps`、`store`、`phase`（互斥生命周期 `.idle | .active | .summarizing | .preparing`）、`exchange`（互斥异步往返 `.none | .commit | .restore | .lookup | .discover`）、`runtime`。
2. **先提交确认，再派发副作用**
   - 完整模型快照确认后才提交助手消息并派发工具批次（只读批次最多 8 路并发，串行工具顺序执行）。
   - 未确认的存储提交必须先核实真实落盘结果，绝不猜测成功或盲目重试不安全副作用。
3. **固定环境绑定（Immutable `ExecutionEnv`）**
   - 每个 `Thread` 在其生命周期内绑定固定 `ExecutionEnv`（文件系统与可选 Shell）；更换执行环境须由宿主为新 `Thread` 或 `fork` 目标提供新的 `ExecutionEnv`（CLI 中的 `/new` 与 `/fork` 复用当前进程工作目录）。
4. **外部工具统一经 Code Mode 暴露**
   - 模型顶层仅见受控的内置工具与 `execute`；所有外部工具（MCP、扩展工具）均通过 QuickJS-ng Code Mode（`tools.<ns>.<name>`）以统一准入、钩子与确定性重放机制调用。
5. **可插拔存储与独立扩展**
   - 内核只依赖抽象 `Store`（`load` / `commit`）；原生默认提供零依赖 `DiskStore`，宿主可自由替换为 SQLite、IndexedDB 或远端数据库。
   - `skills`、`heuristics` 等非核心能力全部作为默认关闭的独立扩展（`src/extensions/`），零内核字段耦合。

---

## 二、当前代码组织

```text
src/
├── root.zig                 # 公共库入口 (@import("octoii"))
│
├── 【便携内核（零环境 I/O，Native / C ABI / WASI 共用）】
├── ids.zig                  # ThreadId(UUIDv7) / EntryId / CallId / Ticket / RequestId
├── event.zig / effect.zig   # 对外事件与宿主动作定义
├── message.zig + message/   # 四种角色消息与有界 JSON 编解码
├── context.zig              # 系统提示词投影、Token 预算与压缩切点
├── thread.zig + thread/     # Thread 状态机、state、dispatch、reads、recovery、schedule、commit、script、window
├── storage.zig + storage/   # Store 契约、State/Entry 编解码与附件流
├── model.zig + model/       # Responses / Completions / Messages 三协议、SSE、用量计费与重试
├── tools.zig + tools/       # 6 个内置工具、Schema 校验、Hooks、分页检索与批量 edit
├── codemode.zig + codemode/ # QuickJS-ng 运行时、目录注入、执行日志与脚本输出
├── env.zig + env/           # ExecutionEnv 契约、MemoryFS、核心 AGENTS.md 发现与图像/EXIF
├── codec/                   # 便携 C 图像解码包装
│
├── 【跨语言嵌入边界】
├── embedding.zig + embedding/  # JSON Wire v2 会话封装
├── abi.zig                     # C ABI v3 与 WASI reactor 导出（include/octoii.h）
│
├── 【可选扩展（默认关闭，仅依赖内核）】
├── extensions/
│   ├── skills.zig           # 可选 SKILL.md 元数据发现扩展 (--skills / "skills": true)
│   └── heuristics.zig       # 可选模型自维护工作区启发式扩展 (--heuristics / "heuristics": true)
│
└── 【原生宿主 / CLI / MCP】
    ├── main.zig             # CLI 入口与交互会话循环
    ├── native/              # DiskStore、NativeDriver、NativeFS、NativeShell、HTTP、OAuth/Auth
    ├── host/                # 终端编辑器、工具渲染、配置解析、CLI 参数、表单/URL 交互、登录
    └── mcp.zig + mcp/       # MCP Client 池、config、transport、discovery、modern、elicitation、resources、shared
```

---

## 三、目标 Monorepo 与多端 / ACP v2 蓝图

随着后续接入 **双向 ACP v2** 与 **macOS / iOS / Android** 原生端，仓库将重组为严格单向依赖的 Monorepo，使 `core` 可完全独立发行：

```text
octoii/
├── packages/
│   ├── core/          # 【独立发行】纯便携内核：Zig 包 + C ABI v3 (全平台) + WASI reactor
│   ├── extensions/    # 【可选扩展】只依赖 core：skills、heuristics
│   ├── mcp/           # 【独立可选包】MCP 客户端（桌面/服务端按需链入，移动端零负担）
│   ├── host/          # 【无 UI 运行时底座】Driver、Store、Config、HTTP、Auth/OAuth、FS、Shell
│   └── acp/           # 【双向 ACP v2 协议层】既将 Octoii 暴露为 ACP v2 Agent，也让多端作为 ACP v2 Client 接入外部 Agent
├── bindings/          # 跨端薄 FFI 绑定（swift XCFramework / kotlin JNI）
├── apps/
│   ├── cli/           # 终端 TUI 前端
│   ├── macos/         # macOS 原生端
│   ├── ios/           # iOS 原生端
│   └── android/       # Android 原生端
├── docs/              # 架构、规范、嵌入参考与路线图
└── probes/            # 跨宿主与端到端验证套件
```

依赖方向严格无环：

```text
                 packages/core  (独立发行：Zig / C ABI / WASI)
                  ▲     ▲     ▲
                  │     │     └──────────────┐
      extensions ─┘     │                    │
                   packages/mcp ──► packages/host ◄── packages/acp (双向 ACP v2)
                                          ▲
                        ┌─────────────────┼─────────────────┐
                    apps/cli          apps/macos      apps/ios & android
```
