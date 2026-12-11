# Octoii 工程里程碑与演进路线图（Roadmap）

> **单一规范源**：[RFC-0000](rfcs/0000-open-terminal-protocols.md) ~ [RFC-0005](rfcs/0005-clients-and-native-shells.md) · **工程选型**：[ADR-0001](adr/0001-implementation-stack.md) · **工程契约**：[AGENTS.md](../AGENTS.md)
> **当前基线**：纯 Zig 0.17.1 主干（`main`），Phase 0 ~ Phase 5 全部完工并持续通过全量 4 门禁（`zig fmt`、`zig build test`、`ReleaseSafe` 构建与测试、51 符号 C ABI 校验）。

---

## 已完成基线（Phase 0 ~ Phase 5）

| 阶段 | 状态 | 核心交付 | 验收指标 |
|---|---|---|---|
| **Phase 0** · 工具链与基础接线 | ✅ 完成 | Zig 0.17.1 工程骨架、`AGENTS.md`、原生 `libghostty-vt 1.0.2`、`octoii-tunnel-ffi` C ABI | 零泄漏构建与冒烟全绿 |
| **Phase 1** · 确定性纯协议层 | ✅ 完成 | `src/cbor/`（RFC 8949 + `comptime` 反射）、`src/core/`、`src/osc/`、`src/stream/`（官方 C `lz4 v1.10.0`）、`src/layout/`、`src/protocol/`（`octoii/v1`） | 零环境 IO/时钟 + 黄金向量 + 全量 `Smith` Fuzz |
| **Phase 2** · 存储、沙箱与出口代理 | ✅ 完成 | `src/storage/`（`O1` + `0600` 原子存储 + `VolumeStore`）、`src/sandbox/`（Seatbelt / Landlock）、`src/vault_proxy/`（SSRF + TLS + 流式脱敏） | 越权/SSRF/泄漏回归全绿 |
| **Phase 3** · Ring 0 微内核与网络面 | ✅ 完成 | `src/daemon/`（`Microkernel`、原生 `ghostty-vt` PTY、Pipe、线性 NFA Grep、Pressure Guard、UDS + E2EE QUIC 推流与实时吊销） | UDS/QUIC E2E 与并发安全全绿 |
| **Phase 4** · SDK、CLI 与系统服务引擎 | ✅ 完成 | `src/client/`（多路复用 SDK）、`src/cli/`（17+ 核心命令 + `--json`）、`src/services/`（Home JSONC/Memory、ScheduleEngine、MCP + Rug-Pull 防护、官方 C `quickjs-ng v0.18.0` CodeMode） | 确定性断点续跑 + 不可捕获中断防护 |
| **Phase 5** · `libsiphon` 与冻结 C ABI | ✅ 完成 | `src/storage/siphon.zig`、`include/octoii.h`、`src/ffi/`（51 符号 `liboctoii.a`，120Hz 二进制回调、引用计数乱序释放） | 130/130 测试 + 独立 C 消费者 `-Wall -Werror` 链接通过 |

---

## Stage 1 · 日常可用 CLI 与运行时闭环（Phase 6 — 核心已完成）

**目标**：打通内核与用户态运行时的“最后一公里”真接线，全面反超迁移前 Rust 基线，使 `octoii` 在 macOS + Linux 上可立刻作为日常主力工具替代 `tmux + ssh` 并承载外部 CLI Agent。

### Milestone 6A · 运行时核心接线（反超 Rust 基线）
- [x] **`vault.proxy` 本机 Loopback HTTP/CONNECT 服务**（`src/vault_proxy/server.zig` + `src/daemon/server.zig`）：监听 `127.0.0.1:0`，常量时间 BLAKE3 token 校验（堆零明文 token 滞留）、`MAX_ACTIVE_CONNS = 64`、SSRF/域名白名单与流式脱敏，支持 `octoii daemon --vault-proxy` 开启。（后续按需补 `octoii vault set|ls|rm` 与 macOS Keychain 持久化）
- [x] **`ServiceRunner` 用户态编排主循环**（`src/services/runner.zig`）：基于 `OctoiiClient` 订阅 `events.watch`，接入 `Home` JSONC 热加载（明文密钥拦截保护旧配置）、`PressureLevel` 退避与 `ScheduleEngine` 定时/事件触发执行。
- [x] **客户端离线幂等 `Outbox`**（`src/client/outbox.zig`）：`0600` 原子 CBOR FIFO 队列（`proc.send` / `ask.reply` + `idempotency_key`），永久错误丢弃、瞬态错误保序中断并重连幂等 `flush()`。
- [x] **自举 `terminal-holder` 进程隔离**（`src/daemon/holder.zig` + `src/main.zig`）：冻结 v1 ABI（8B 头 + 63B 状态帧、`ByteRing`、`0600` UDS + 同 UID + 32B 常量时间 token、`0600` 一次性 `BootstrapSpec`），实测独立 `fork + setsid` 进程在 daemon 断连/重启后无感重认领活 PTY。
- [x] **`HomeFileRecord` 同步模型与 `termios.ECHO` 投影**：`src/storage/home_file.zig`（256 KiB UTF-8 + BLAKE3 + rev CAS + Fuzz）及 `src/daemon/pty.zig` 实时 `termios.ECHO` 双向翻转投影。

### Milestone 6B · 高频 CLI 体验闭环（RFC-0003）
- [x] **`octoii attach <target>` & `octoii send-keys`**（`src/cli/attach.zig`）：本地 TTY raw mode（`defer` 保证恢复）、`SIGWINCH` `claim_size` / `release_size`、120Hz 输出泵与常用控制键注入。
- [x] **跨机节点簿与 `-N / --node` 真路由**（`src/cli/nodes.zig`）：`<data_dir>/nodes.o1` `0600` 节点簿（全量 `secureZero`）、`octoii node pair|join|ls|rm`（`octoii://pair` / `octoii://join` 签名校验）与 `-N <alias>` 真 E2EE QUIC 跨机执行。（后续按需补 `-N ssh://user@host`）
- [x] **核心操作命令补全**（`src/cli/layout_cmd.zig`、`src/cli/services_cmd.zig`、`src/cli/daemon_cmd.zig`）：
  - `octoii grep` / `octoii top` / `octoii export`（`asciicast v2`）
  - `octoii tab`（`ls|new|focus|rm`） / `octoii split`（`SessionLayout` + `expected_rev` CAS）
  - `octoii home`（`check|config|memory|skills`） / `octoii exec`（含 `--proc-mcp` 2-tool Stdio MCP 服务端）
  - `octoii daemon install|uninstall`（macOS `launchd` plist / Linux `systemd --user` unit，含 `--dry-run` / `--output`）
- [ ] **可选体验语法糖（按需补齐）**：`Preset` 快捷模板、`--name <label>` 相对寻址、`octoii spawn --worktree` + `octoii diff` / `wt clean`、`octoii skill setup|status`、`octoii vault set|ls|rm` + OS Keychain、`octoii schedule` / `octoii tool` CLI。

**Stage 1 出口标准**：
1. 重启 `octoii daemon` 时，正在运行交互程序的 PTY 通过 `terminal-holder` 无感存活并可重新 `octoii attach`；
2. 本地与远端节点经 `octoii node pair` + `-N <remote>` 走 E2EE QUIC 完成 `spawn / attach / grep / send / wait` 全闭环；
3. 子进程在无真实 API Key 环境下经 `OCTOII_VAULT_PROXY` 成功完成 HTTPS 凭据注入与响应脱敏；
4. 全量 Debug & `ReleaseSafe` 测试 0 失败、0 泄漏。

---

## Stage 2 · 原生端壳与内置 Agent（Phase 7，双主线可择一先攻）

Stage 1 完成后，内核、FFI、Outbox 与逻辑布局均已稳定，两条高感知产品主线可独立推进：

### Track A · Apple 全原生端壳（`OctoiiKit` + `Octoii` macOS / iOS / iPadOS，RFC-0005）
- [ ] **A1 · macOS 端壳**：建立 `OctoiiKit` Swift 包对接 `liboctoii.a` + `include/octoii.h`；实现内部 `TerminalEngine / TerminalPane / TerminalView / TerminalPool`（基于官方 `libghostty-vt` Metal，零第三方库名泄露）；完整渲染 `Session → Tab → SplitTree`、微顶栏（`OSC 7/7501/7900`）、注意力雷达、`⌘K` 与菜单栏常驻图标。
- [ ] **A2 · iOS / iPadOS 端壳与 XCFramework**：将 `octoii-tunnel-ffi` 与 `siphon-ffi` 合编为单 Rust umbrella 静态库以产出无冲突 Apple XCFramework；实现 iPhone 拍平分屏、Keyboard Safe-Zone、底部可折叠 Composer、极客终端 ↔ iMessage 气泡双投影、iPadOS 台前调度分屏。
- [ ] **A3 · Blind E2EE Push**：实现无明文推送中继协议与 iOS NSE（峰值内存 < 8 MB + 锁屏 Face ID `ask` 审批门禁）。

### Track D · 内置一等 PTY Agent（`octoii agent`，RFC-0003 §6）
- [ ] **D1 · 零密钥 LLM 流式引擎**：在 Zig 中实现经 `vault.proxy` 转发的流式模型客户端（进程内存永不接触真实 API Key），支持 `--model`、`--effort`、`--oneshot`、`--resume` 与 `/model /effort /mode /compact /clear`。
- [ ] **D2 · 5 个基础工具 + 开放生态**：内置 `read / edit / write / search / bash`（`ReadOnly` 自动隐藏写工具、派生子进程剥离 `OSC7901_TOKEN`/`OSC7577_TOKEN`）；按目录树加载 `AGENTS.md` + 渐进式披露 `SKILL.md`；外部海量工具经 `CodeMode` 调用。
- [ ] **D3 · Normal-Scrollback TUI 与全套 OSC 满配**：发射 `OSC 7501`、`OSC 7577`、`OSC 7900`（`badge`/`region`/`prompt`）、`OSC 7901`（签名多气泡）、`OSC 8`；对话历史加密落盘 `Session`。

---

## Stage 3 · 跨机同步、零信任协作与外设生态（Phase 8，RFC-0004 进阶）

- [ ] **真实跨节点 E2EE 同步（`Siphon` + `octoii/sync/v1`）**：扩展 `src/storage/siphon.zig` 封装 `VolumeWatch` / `InboxStore` / `StagedBlob` / `Backup` / `GC` / `SyncController`，将 `Session` 与 `Home`（`octoii.jsonc` / `MEMORY.md` / `memory/` / `skills/`）接入真实跨机增量同步与冲突副本处理。
- [ ] **`octoii share`（团队结对与家庭共享）**：限时单 `Session` 邀请（`octoii://join`）、差异化 `Grant` 与一键吊销。
- [ ] **`octoii forward`（TCP / UDS 安全转发）**：接入 `octoii-tunnel/tcp/v1` 命名白名单转发（`-L` 默认绑定 `127.0.0.1`，受 `REMOTE` 能力门禁）。
- [ ] **受控浏览器外设（`octoii-browser`）**：以标准 `Pipe` + `--control-fd` socketpair 接入，支持远端 Handoff 推流与 `Session Artifact` 截图/下载收口。
- [ ] **Channel Bridge & 零 SDK 扩展**：Telegram / Discord / Slack 纯出站 `Pipe` 桥接器（发信人白名单 + 群聊 `@` 触发 + 消费验签 `OSC 7901` 多气泡回复）；`octoii ext install <repo>`（commit/hash pinning）；可选远端按次审批签名代理与 OTLP 导出。

---

## Stage 4 · 全平台覆盖与服务器深度加固（Phase 9）

- [ ] **Track C · Windows 全平台支持**：ConPTY 终端后端、Named Pipe 本地传输（替代 UDS）、Windows 沙箱（AppContainer / Restricted Token）、MSVC / Zig 交叉编译与 Windows CI 门禁。
- [ ] **Linux 服务器深度加固**：`cgroups v2` 独立切片（`octoii-system.slice` vs `octoii-workloads.slice`）与 `memory.max` / `cpu.max` / `pids.max` / `cgroup.kill`、`pidfd` + `PR_SET_CHILD_SUBREAPER`、`openat2(RESOLVE_BENEATH)`、`memfd_create`、`systemd` socket activation / `FDSTORE`、以及系统休眠/唤醒感知 timer。
