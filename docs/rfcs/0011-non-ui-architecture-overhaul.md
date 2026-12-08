# RFC-0011：非 UI 全仓架构彻底重构、依赖图重塑与常驻内核治理规格

- **状态**：Approved（按 Wave 1–6 原子推进，严格执行「零兼容、零遗留、零垫片」铁律）
- **日期**：2026-12-08
- **基线提交**：`f35915a`（`main`，位于 UI Phase R1 / RFC-0010 落盘提交之后）
- **覆盖范围**：除 `crates/octoii-ui` 外的全部 **11 个 Workspace Crate / App**（227 个 `.rs` 文件、100,794 LOC；含 `octoii-ui` 的极薄依赖切换口）
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0002](0002-siphon-slimming-and-state-store.md) · [RFC-0003](0003-octoii-term-spec.md) · [RFC-0004](0004-octara-display-server.md) · [RFC-0005](0005-architecture-simplification-and-unification.md) · [RFC-0006](0006-unified-shell-and-directives.md) · [RFC-0007](0007-browser-and-headless-operations.md) · [RFC-0008](0008-memory-mesh-mobile-and-extensibility.md) · [RFC-0010](0010-unified-minimal-ui-refactor.md) · [RFC-0012](0012-three-layer-extensibility-and-plugins.md)
- **执行修订（2026-12-08）**：① 旧 `crates/octoii-ui` 与旧 Octara 0.7 `apps/octoii-desktop` 已归档至 `backup/ui-phase-r1`（`914b35d`）并自 Wave 2 起从重构工作区物理移除（后续将基于 Octara `0.8+` 从 0 到 1 重写原生优先 UI），Wave 6 抽离的 `crates/octoii-host` 彻底零 `octara*` 依赖；② 紧接本 RFC 之后落地 [RFC-0012](0012-three-layer-extensibility-and-plugins.md)，因此 Wave 5–6 对旧 `init.ts`（`init_config`）仅做最简迁移保门禁，不做额外功能扩展，同时确保 `automation::worker_pool`、`schedule` 与 `ObserveConfigEvents` 推送流保持通用以直接承接 RFC-0012。

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 当前处于 `0.0.1` 架构定型期。本 RFC 严格继承 [RFC-0005 §0](0005-architecture-simplification-and-unification.md)，面向 3–5 年长期演进彻底重塑全部非 UI 架构。

**严格执行以下三条铁律（重复强调三遍，不得打任何折扣）：**

1. **零兼容、零遗留、零垫片**：严禁引入任何过渡类型、`pub type Old = New` 兼容别名、兼容适配层、`#[deprecated]` 保留层或双轨路由分支。
2. **零兼容、零遗留、零垫片**：旧模块、旧 `#[path]` 拼接、旧 CLI 子进程代理通道、裸 `postcard` 历史回退分支、孤儿 `octoii-shell` crate 与生产态测试引擎必须在对应波次内直接物理删除，并在全仓一次性切换全部调用方、测试与文档。
3. **零兼容、零遗留、零垫片**：每个领域概念、协议 DTO、键前缀与安全原语在全仓只允许存在**唯一真源（Single Source of Truth）**与**唯一规范路径**；同时 100% 守住既有安全、确定性与分层红线，绝不因重构出现任何降级。

> **注（持久化演进边界）**：上述铁律同样适用于现有 `0.0.1` 开发期加密卷——不在运行时代码中常驻历史裸 `postcard` 双轨回退解析器（开发期测试卷直接重建初始化）；同时，自本 RFC 起所有新落盘记录一律强制封装 `RecordEnvelope` 版本信封（详见 §4.1.2），为未来正式发布后的平滑演进建立唯一规范机制。

### 0.1 为什么必须一次性彻底重构

在 Phase 1–5C 连续交付后，对除 `octoii-ui` 外全部 11 个 crate / app 开展的系统级架构审计给出了清晰结论：

> **Octoii 的安全边界意识与底层工程纪律达到生产教科书级别，但当前的 Crate 划分、依赖方向、常驻内核并发模型与宿主分层是“随功能切片叠加长出来的”，已累计 28 项系统性架构债务。如果不做一次零兼容的彻底重塑，后续多端扩展（iOS / Linux / Windows）、编译吞吐、二进制体量与常驻稳定性都将持续恶化。**

### 0.2 必须 100% 保留的 5 大架构硬实力

重构过程中，以下 5 项既有优势属于**硬不变量（Hard Invariants）**，任何波次不得降级：

1. **零环境时钟的确定性内核**：`octoii-core` 静态封禁环境时钟（`tools/check_layers.py`），`Kernel` 在恢复与每次状态迁移均执行 `StateVerifier`（`crates/octoii-core/src/kernel.rs:88,859-861`）。
2. **教科书级 FFI 与 OS 安全边界**：
   - `siphon-sdk` 的 SHA-256 锁定 + 私有拷贝防竞态加载（`native.rs:386-414`）、`Zeroize`、`catch_unwind`（`native_replica.rs:123-135`）与 ABI capability 握手；
   - Chromium 隔离启动（`env_clear` + `ProfileLease` + pipe fd 3/4 无 TCP DevTools 端口 + `kill(-pid, SIGKILL)`）；
   - `openat`/`O_NOFOLLOW` + `(dev, ino)` 防 TOCTOU、强隔离 SSH、强制 `X25519MLKEM768` 混合后量子隧道（`exec_peer.rs:725-736`）与 X-Wing v2/suite 1 卷封装。
3. **高纯度独立状态机**：`peer_pairing.rs`、`exec_protocol.rs`、`entry.rs`、`schedule/calendar.rs`、`approval.rs` 保持零 I/O 纯函数/纯状态机形态。
4. **QuickJS 确定性预算引擎**：`crates/octoii-script/src/engine.c` 按确定性步数而非墙钟计费、输出与事件内存计入 QuickJS 配额。
5. **高密度安全黄金回归测试**：全仓现有端到端安全测试（尤其是 `octoii-daemon` 内 11,056 LOC 安全黄金用例）在重构后 100% 保留并通过。

---

## 1. 全量审计缺陷总账（`D-01` – `D-28`）

以下 28 项缺陷覆盖了基线 `f35915a` 中除 `octoii-ui` 外的全部 11 个非 UI crate / app。本 RFC 要求 **28/28 全部闭环**，无一遗漏。

### 1.1 当前非 UI 代码体量基线

| Workspace 成员 | `.rs` 文件数 | LOC | 当前核心病灶一句话 |
| --- | ---: | ---: | --- |
| `crates/octoii-daemon` | 97 | 41,165 | 占非 UI **40.8%**；11 处 `#[path]`、全局单锁跨长 I/O、三大上帝对象与环引用 |
| `apps/octoii-desktop`（非 UI 宿主） | 22 | 13,925 | `src/macos/**` >99% 平台无关却锁死在 macOS；7 条 CLI 子进程代理 + 5s 轮询 |
| `apps/octoii-cli` | 22 | 9,577 | 链接 41kL `daemon` + 29kL `ui` + QuickJS；`commands.rs` 1,882L 上帝文件 |
| `crates/octoii-sandbox` | 14 | 9,496 | 58%（5,479L）为有状态分布式 RemoteExec 协议，污染本地无状态沙箱接口 |
| `crates/octoii-core` | 23 | 8,195 | 混入桌面 Settings/Peer/`LocalProcState` 与生产态 `MockTransport`；JSON 字段序摘要 |
| `crates/siphon-sdk` | 15 | 6,143 | 9 处 `#[path = "native_*.rs"]` 拼接、内联 1,250L 忽略测试、根导出面过宽冲突 |
| `crates/octoii-storage` | 6 | 3,645 | 0 调用 `local.rs` + 纯测试 `mem.rs`（1,659L）默认编进生产；错误拍扁；无版本信封 |
| `crates/octoii-runtime` | 15 | 3,270 | 名义 iOS 便携库，实含 `daemon_launch`、`systemd-creds`、raw `IOKit` FFI 与阻塞 `ureq` |
| `crates/octoii-script` | 5 | 2,504 | `config.rs` 反向依赖 `core`/`rustix`/UI Action ID，把 QuickJS C + SWC 拖进前端 |
| `crates/octoii-client` | 7 | 2,396 | **4 合 1 倒挂枢纽**，`daemon`/`runtime`/`ui` 全依赖它，破坏 `octoii-ui` 非 Unix 移植 |
| `crates/octoii-shell` | 1 | 478 | **100% 孤儿 crate**，全仓 0 依赖者、0 调用者 |
| **合计（非 UI）** | **227** | **100,794** | — |

### 1.2 六大类 28 项缺陷完整清单

#### A 类：依赖图倒挂与重耦合（`D-01` – `D-04`）

| 编号 | 级别 | 现状与源码证据 | 根因与长期危害 | 目标章节 / 波次 |
| --- | :-: | --- | --- | --- |
| **D-01** | P0 | `crates/octoii-client/src/rpc.rs`（1,150L）混装 RPC 线协议、UI 视图 `WindowSnapshot`、附件文案、`UnixStream` 传输；`daemon`/`runtime`/`ui` 全部反向依赖 `octoii-client`；`crates/octoii-client/src/lib.rs:5-6` 的 `#[cfg(unix)] pub mod rpc;` 破坏非 Unix 编译 | 把 `octoii-storage`/`siphon-sdk`/`libloading`/多线程 `tokio` 拖入纯 UI `octoii-ui`，锁死跨端 | §3.2, §4.4 / Wave 2 |
| **D-02** | P0 | `crates/octoii-script/src/config.rs`（717L）依赖 `octoii-core`、`rustix` 并硬编码桌面 UI Action ID（`:38-50`）；`octoii-desktop`（`init_config.rs:20`、`settings_backend.rs:28`）和 `octoii-cli`（`config.rs:10`）仅为 `CheckedConfig`/`check_graph` 被迫链接 QuickJS C + SWC | 前端与 CLI 编译/体积膨胀，VM crate 与应用配置层耦合 | §3.2, §3.3, §5.2 / Wave 2 |
| **D-03** | P0 | `apps/octoii-cli` 为 4 个调用点（`daemon.rs:84`、`main.rs:34,118,184`）链接 41kL `octoii-daemon`，又为 3 个调用点（`commands.rs:1088`、`proc_watch/directives.rs:12,159-167`、`inline.rs:22`）链接 29kL `octoii-ui`（甚至伪造空 `Catalog` 只为 `.status().label()`） | 改一行桌面按钮触发 CLI 全量重编重链，CLI 二进制臃肿 | §3.2, §5.1, §6.3 / Wave 2 & 6 |
| **D-04** | P0 | `apps/octoii-desktop/src/macos.rs` + `src/macos/**`（11,865L）中真正涉及 AppKit/Keychain/Metal/`plutil` 的代码 **< 55 行（< 0.5%）**；`terminal.rs`(1,987L)、`browser.rs`(1,255L)、`window.rs`(2,979L)、`settings_backend.rs`(747L)、`live_entries.rs` 全部被 `#[cfg(target_os = "macos")]` 锁死 | Linux / iOS / Windows 宿主零复用，平台逻辑与业务控制器纠缠 | §6.1 / Wave 6 |

#### B 类：`octoii-daemon` 并发锁竞争、不可逆变砖与运行时缺陷（`D-05` – `D-10`）

| 编号 | 级别 | 现状与源码证据 | 根因与长期危害 | 目标章节 / 波次 |
| --- | :-: | --- | --- | --- |
| **D-05** | P0 | 单线程 `LocalSet`（`service.rs:46`）+ 单把 `Rc<Mutex<State>>`（`manager/mod.rs:98`）跨长 I/O 与子进程：`remote_receiver.rs:169-307`（Hub HTTPS + 15s `git` + `server.handle().await`）；`manager/state.rs:598-742,1077-1169`（15s `git worktree` + PTY + 80ms paste + 串行 `N×1s` kill）；`manager/mod.rs:951-1052`（`tick()` 持锁做 Hub 同步 + 100k-step 同步 QuickJS + 写盘）；`wake.rs:24-45`（5s `refresh_hub_session`） | 任意慢 I/O 或脚本阻塞整个 daemon 的 RPC、审批、终端流与心跳（队头阻塞 / 假死） | §5.3 / Wave 1 & 5 |
| **D-06** | P0 | `manager/state.rs:409,443,853,1173` 任意一次写盘或 Hub 租约瞬断即把整个 daemon 永久置 `read_only = true`，无自动恢复路径 | 网络抖动或临时磁盘锁导致全 daemon 永久变砖，只能人工重启 | §5.4 / Wave 1 |
| **D-07** | P0 | `manager/wake.rs:6-10` 的 `local_working()` 调用 `state.try_lock()`，大锁短暂竞争时返回 `Err` 被当作“空闲” | 活跃 Agent/终端运行期间误释 macOS 防休眠锁，机器休眠断流 | §5.4 / Wave 1 |
| **D-08** | P0 | `rpc/tool_gateway.rs:306-359` 复制了 syscall 分发，在 `Read`/`Send`/`Stop` 上遗漏远端进程与远端终端分支，与 `manager/mod.rs:619-677` 行为分叉 | Agent 通过 ToolGateway 操作远端 Proc/终端失败或静默异常 | §5.5 / Wave 1 & 5 |
| **D-09** | P1 | 每次内核状态变更做 3 次全量 `KernelSnapshot` clone + `Kernel::rehydrate` | 随 Session/Proc 增长热路径退化为 O(N)，放大锁持有时间与分配压力 | §5.3 / Wave 5 |
| **D-10** | P1 | `manager/host_browser.rs:106`、`rpc/browser.rs:120` 等多处直调 `Instant::now()` 绕过 `HostClock` 休眠补偿；`manager/browser_port.rs:68` 使用进程全局 `static LEASES` | 休眠唤醒后 TTL 漂移；多实例测试/单进程多 daemon 互相串扰 | §5.6, §7 / Wave 1 & 5 |

#### C 类：持久化 Schema 版本化、确定性哈希、内存安全与错误透明性（`D-11` – `D-14`）

| 编号 | 级别 | 现状与源码证据 | 根因与长期危害 | 目标章节 / 波次 |
| --- | :-: | --- | --- | --- |
| **D-11** | P0 | `octoii-storage`（`delivery.rs`、`driver_state.rs`）、`octoii-daemon/src/state/*`（8 个文件 16 处）、`octoii-runtime`（`approval.rs`、`exec_grants.rs`）、`octoii-client/src/projection.rs`（8 处）直接裸写位置敏感 `postcard` 字节，无记录级版本信封；ID 类型未统一区分 `is_human_readable()` | 未来任何结构体加字段或调整枚举序将直接导致存量加密卷反序列化失败 | §3.1, §4.1.2 / Wave 1 |
| **D-12** | P0 | `crates/octoii-core/src/block.rs:40` 与 `crates/octoii-core/src/host_contact.rs:178` 对 `serde_json::to_vec` 输出直接做 BLAKE3 哈希/签名 | 对字段重命名、序列化顺序与 serde 升级高度脆弱，易破坏 Block ID 与 Peer 验签 | §3.1 / Wave 1 |
| **D-13** | P0 | `RpcCredential`（`rpc.rs:33`）、`WindowCredential`、`ProviderKey`（`settings.rs:93`）、`octoii_core::secrets::Redacted`（`secrets.rs:6`）、`ProcToken` 均未实现 `ZeroizeOnDrop` | 与 `siphon-sdk` 严格擦除纪律不一致，凭证滞留堆内存增加转储泄露面 | §3.1, §3.2 / Wave 1 |
| **D-14** | P1 | `crates/octoii-storage/src/octoii_store.rs:423-427` 的 `native_observer_error` 将全部 `siphon_sdk::Error`（含 `Unauthorized`/`EngineClosed`）拍扁成 `StoreError::InvalidOperation { reason }`；`StoreKey` 键前缀分散硬编码在 `projection.rs` 与 `daemon/state/` | 违背 RFC-0001 结构化错误透传约束，无法精确区分未授权/租约失效/引擎关闭 | §4.1.3 / Wave 1 |

#### D 类：`octoii-daemon` 内部假模块化、上帝对象与重复子系统（`D-15` – `D-18`）

| 编号 | 级别 | 现状与源码证据 | 根因与长期危害 | 目标章节 / 波次 |
| --- | :-: | --- | --- | --- |
| **D-15** | P1 | 全仓存在 **28 处** 非常规 `#[path = ...]` 拼接：其中 `octoii-daemon` 占 **11 处**（`manager/mod.rs:53,83,87,89,91` 5 处 `../` 穿透 `rpc/`、`state/`、根目录私有域 + `:76,78,81` 3 处 + `drivers/acp.rs:10` + `rpc/window.rs:33,35`），另有 `siphon-sdk`(9)、`sandbox`(4)、`cli`(3)、`desktop`(1) | 目录结构与实际可见性域严重背离，IDE 导航、代码审查与模块边界失真 | §3.5, §5.2, §7 / Wave 3 & 5 |
| **D-16** | P1 | 三大上帝对象：`State`（32 字段，`impl` 散落 19 文件）、`ProcManager`（`impl` 散落 19 文件）、`StateStore`（`impl` 散落 16 文件，且 `state/mod.rs:122-359` 在存储层直接构造上层 UI DTO `MountedBlock`/`PaneRef`）；存在 `RpcServer -> ProcManager/WindowService -> State -> Weak<ProcManager/WindowService>` 环引用与 `host_browser.rs:28` 反向导入 `rpc::window::browser_projection` | 牵一发而动全身，无法对单个子系统做独立单测或细粒度锁治理 | §5.2 / Wave 5 |
| **D-17** | P1 | `manager/drivers/remote_receiver.rs:70-90` 承担整个 daemon 的顶层 Peer 协议多路分流（Browser / Port / Release / Fetch / Exec）；Peer Grants 校验每次同步读盘无缓存 | 驱动层越权承担网络路由职责；热路径高频同步磁盘 I/O | §5.2, §5.6 / Wave 5 |
| **D-18** | P1 | `rpc/browser.rs` 与 `manager/host_browser.rs` 两套平行 Browser 管理器重复维护句柄表、TTL、eval 校验与 URL 清洗；`host_browser/peer.rs:401-415` 的 `Upload` 调 `Chrome::open_scoped` 会在 `host_chrome.rs:645-647` 无条件拒绝 | 策略漂移、重复维护与不可达死分支 Bug | §5.6 / Wave 5 |

#### E 类：`octoii-sandbox`、`octoii-runtime`、`octoii-desktop` 与 `octoii-cli` 边界错位（`D-19` – `D-24`）

| 编号 | 级别 | 现状与源码证据 | 根因与长期危害 | 目标章节 / 波次 |
| --- | :-: | --- | --- | --- |
| **D-19** | P0 | `crates/octoii-sandbox` 中 `remote.rs`(1,759L) + `remote/managed.rs`(2,395L) + `output.rs`/`dispatch_log.rs`/`approval.rs`（共 5,479L，占 58%）实为分布式有状态 RemoteExec 协议/Server/Client/落盘日志，并用 16 处 `#[cfg(feature = "remote")]` 反向污染本地 `Executor`/`ChildProcess`/`LocalExecutor` | 本地 OS 隔离 crate 强绑 `octoii-e2ee`/`postcard`/远端状态机，抽象边界混淆 | §3.4, §4.2 / Wave 3 |
| **D-20** | P0 | 沙箱 OS 安全 3 处缺口：① macOS `sandbox-exec` 路径字符串 vs FD 的 TOCTOU（`process/macos.rs:62-115`）；② macOS `open_leaf` 缺少 `O_NONBLOCK` + post-open `fstat` 常规文件校验，存在设备节点/FIFO 阻塞窗口（`path.rs:291-305`）；③ Linux seccomp 使用硬编码架构 syscall 号黑名单，且 `signal_orphan` 硬依赖内核 ≥6.9（`process/linux.rs:133-283`） | 存在真实 OS 隔离绕过、阻塞 DoS 及老 LTS Linux 内核兼容失效风险 | §3.4 / Wave 3 |
| **D-21** | P0 | `crates/octoii-runtime` 被 `check_layers.py` 划为 iOS 便携库并禁用 `OS_INTERFACES`，但实际塞入 `daemon_launch.rs`、`profile/linux.rs`（`systemd-creds`）、纯 daemon 用 `exec_grants`/`exec_replica`、`CredentialKey::Holder`、`lifecycle/macos.rs:24-53` 直接写 raw `#[link(name = "IOKit")]` 绕过层检查；且 `hub_transport.rs` 用阻塞式 `ureq` | 便携库名不副实，绕过 CI 边界审计，阻塞 HTTP 威胁 Tokio 调度 | §4.3, §7 / Wave 4 |
| **D-22** | P0 | `profile_keychain.rs` 错放 `apps/octoii-cli` 导致 `octoii-desktop` 维护 7 条 `Command::new("octoii")` 代理通道（`__settings-operator`/`__settings-service`/`__window-ticket`/`config approved`）；`init_config.rs:59-75` 每 5 秒 spawn `octoii config approved` 且每次在后台线程新建 `tokio::runtime::Builder::new_current_thread()`（`settings.rs:874-882` 亦同） | 持续后台进程风暴、临时 Tokio Runtime 泄漏与 5 秒状态延迟 | §4.3, §6.2 / Wave 4 & 6 |
| **D-23** | P2 | `apps/octoii-cli/src/commands.rs` 单文件 1,882 LOC 堆砌全部子命令 | 违背单文件 ≤ 1,200 LOC 纪律，修改冲突频发 | §6.3 / Wave 6 |
| **D-24** | P2 | `crates/siphon-sdk` 使用 9 个 `#[path = "native_*.rs"]` 扁平拼接、内联 ~1,250L `#[ignore]` 集成测试、`lib.rs:10-11` 根 `pub use native::*` 导出过宽引发 `WatchEvent`/`LocalFuture` 同名冲突 | 内部符号泄露到公共 API，测试与实现混杂 | §3.5 / Wave 3 |

#### F 类：死代码、生产打包测试引擎与跨 Crate 重复模型（`D-25` – `D-28`）

| 编号 | 级别 | 现状与源码证据 | 根因与长期危害 | 目标章节 / 波次 |
| --- | :-: | --- | --- | --- |
| **D-25** | P1 | `crates/octoii-shell`（478L）全仓 0 依赖者、0 调用者，仅出现在 `Cargo.toml` 与 `check_layers.py` | 僵尸 crate 占用编译预算与潜在安全面 | §3.6 / Wave 2 |
| **D-26** | P1 | `crates/octoii-storage/src/local.rs`（244L）全仓 0 调用；`mem.rs`（1,659L）仅用于 `#[cfg(test)]` 却默认编译进生产包（含 iOS），强拉 `tempfile`/`tokio` 并在生产错误枚举塞入 `StoreError::InjectedFault`（`siphon-sdk/src/error.rs:79`） | iOS/桌面生产包携带测试引擎与故障注入枚举，污染错误契约 | §4.1.1 / Wave 2 |
| **D-27** | P1 | `crates/octoii-core`：`MockTransport`（`llm.rs:280`）默认编进生产拖入 `bytes`/`http`（仅另一处 `http::Uri` 可改用 `url::Url`）；`SyscallHandler`/`AgentInjection::direct_syscall` 0 实现且破坏 `Send`；`verify::{script_pending, redacted_output}` 与 `declarations::{script_signature, search}` 0 外部调用；`settings.rs`/`peer.rs`/`LocalProcState` 错放进 `core`；`syscall.rs`（958L）过载 | 纯内核 crate 携带无关依赖、死抽象与 UI/宿主机 DTO | §3.1 / Wave 2 |
| **D-28** | P1 | 跨 crate 重复模型与工具：`ModelSettings` vs `ModelChoice`、`octoii_core::HostId` vs `siphon_sdk::HostId`（缺显式转换边界）、`octoii_core::Redacted` vs `octara::Redacted`、3 份重复 `O_NOFOLLOW` 限长文件读取实现 | 概念分叉、重复维护与安全工具实现漂移 | §3.1, §3.2, §3.4 / Wave 2 & 3 |

---

## 2. 目标四层零倒挂 DAG 架构

### 2.1 目标拓扑（严格单向依赖，零回边）

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 0 · 纯叶节点（零网络 / 零常驻状态 / 零 UI 框架 / 零反向依赖）            │
│   ├── octoii-core       纯 Kernel / Gate / IDs / Proc / Entry / Approval /   │
│   │                     Schedule / Block / CanonicalHash / ZeroizeSecrets    │
│   ├── octoii-protocol   唯一跨端契约真源（无 OS 限制，支持 macOS/iOS/Linux/   │
│   │                     Windows/Wasm）：RPC Wire / Window DTO / Browser DTO / │
│   │                     Directives / Scene / Config Schema / Settings & Peer │
│   ├── octoii-script     纯 QuickJS-NG + SWC 确定性预算 VM（无 core/rustix）   │
│   ├── octoii-sandbox    纯无状态 OS 隔离 / PathPolicy / LocalProcess / PTY    │
│   └── siphon-sdk        冻结 Siphon C ABI 绑定（src/native/ 子目录 + 窄导出） │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 1 · 存储、远端执行协议、便携身份与轻客户端                               │
│   ├── octoii-storage    类型化卷操作 + StoreKey 唯一常量 + RecordEnvelope     │
│   │                     (仅依赖 siphon-sdk + octoii-e2ee；无 local/mem 生产态)│
│   ├── octoii-exec-proto 分布式远端执行协议（RemoteFrame / ManagedExecServer / │
│   │                     RemoteExecutor / ManagedExecJournal / SignedApproval）│
│   ├── octoii-wire       帧编解码 / 记录绑定 / 存储投影 / PTY 快照读取           │
│   ├── octoii-runtime    纯便携身份 + 注入式 CredentialStore(macOS/Linux对称)  │
│   │                     + HostClock + DeviceApprover + 异步 HttpsHub          │
│   │                     (零 octoii-client 依赖、零 IOKit FFI、零 daemon 启动) │
│   └── octoii-client     薄 UDS RPC 客户端 + ScopedReader + 只读卷投影         │
│                         (零服务端反向依赖，仅服务于上层宿主/CLI/iOS 客户端)    │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 2 · 常驻内核与跨端无头宿主控制器                                         │
│   ├── octoii-daemon     独立可执行服务二进制（含 __term-holder 入口）          │
│   │                     6 个显式子系统 + 细粒度锁域 + 零 #[path] + 零持锁 I/O │
│   ├── octoii-host       跨端 UI 无关无头宿主控制器（从 backup/ui-phase-r1 抽离）│
│   │                     单共享 Tokio Runtime + PlatformAdapter（零 octara*）  │
│   └── (后续新建)        octoii-ui（基于 Octara 0.8+ Native-First 从 0 到 1，  │
│                         仅依赖 octoii-core + octoii-protocol）                │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 3 · 极薄端侧产品壳                                                      │
│   ├── octoii-cli        锋利 CLI + Inline TUI + 服务管理（launchd/systemd）    │
│   │                     (零 octoii-daemon / 零 octoii-ui / 零 octoii-script)  │
│   └── (后续新建)        octoii-desktop / octoii-ios / octoii-linux            │
│                         基于 Octara 0.8+ 直接组合新 octoii-ui + octoii-host   │
└──────────────────────────────────────────────────────────────────────────────┘
```

> **孤儿与归档清除**：`crates/octoii-shell` 从 Workspace 物理删除（详见 §3.6）；旧 `crates/octoii-ui` 与旧 Octara 0.7 `apps/octoii-desktop` 归档于 `backup/ui-phase-r1` 并从本重构工作区物理移除，彻底消除旧 UI 对零兼容重构的牵制。

### 2.2 Workspace 依赖矩阵（唯一合法边白名单）

| Crate / App | 所属层 | 唯一允许的 Workspace 直接依赖 | 明确禁止的传递依赖（由 `check_layers.py` 强制封禁） |
| --- | :-: | --- | --- |
| `octoii-core` | L0 | *无* | `octoii-*`（仅外置 `octoii-ai`/`octoii-e2ee`）、`http`、`bytes`（生产态）、`tokio`、任何 `OS_INTERFACES`、任何 `UI_FRAMEWORKS` |
| `octoii-protocol` | L0 | `octoii-core` | `octoii-storage`、`siphon-sdk`、`octoii-client`、`octoii-runtime`、`tokio`、任何 `OS_INTERFACES`、任何 `UI_FRAMEWORKS` |
| `octoii-script` | L0 | *无* | `octoii-core`、`octoii-protocol`、`rustix`、`tokio`、`UI_FRAMEWORKS` |
| `octoii-sandbox` | L0 | *无* | `octoii-e2ee`、`postcard`、`octoii-core`、`octoii-protocol`、`tokio` |
| `siphon-sdk` | L0 | *无* | 任何私有 `siphon*` Git 包、`tokio` |
| `octoii-storage` | L1 | `siphon-sdk` | 生产态禁止 `tempfile`、`tokio`、`octoii-core`、`octara*` |
| `octoii-exec-proto` | L1 | `octoii-sandbox` | `octoii-daemon`、`octoii-ui`、`octoii-client` |
| `octoii-runtime` | L1 | `octoii-core`, `octoii-protocol`, `octoii-storage` | `octoii-client`、`octoii-daemon`、`octoii-ui`、`ureq`、raw `#[link(name = "IOKit")]` |
| `octoii-wire` | L1 | `octoii-core`, `octoii-protocol`, `octoii-storage` | `octoii-client`、`octoii-runtime`、`octoii-daemon` |
| `octoii-client` | L1 | `octoii-core`, `octoii-protocol`, `octoii-storage`, `octoii-wire` | `octoii-daemon`、`octoii-runtime`、`octoii-ui`、`octoii-script` |
| `octoii-host` | L2 | `octoii-core`, `octoii-protocol`, `octoii-client`, `octoii-runtime` | `octoii-daemon`、`octoii-script`、`octoii-ui`、`octara*`、`objc2*`、`appkit`、`metal` |
| `octoii-daemon` | L2 | `octoii-core`, `octoii-protocol`, `octoii-storage`, `octoii-wire`, `octoii-runtime`, `octoii-sandbox`, `octoii-exec-proto`, `octoii-script` | `octoii-client`、`octoii-ui`、`octoii-host` |
| `octoii-cli` | L3 | `octoii-core`, `octoii-protocol`, `octoii-client`, `octoii-runtime`, `octoii-wire` | `octoii-daemon`、`octoii-ui`、`octoii-script`、`portable-pty`、`vt100`、`libloading` |
| *（后续新建）* `octoii-ui` | L2 | `octoii-core`, `octoii-protocol` | `octoii-client`、`octoii-storage`、`siphon-sdk`、`libloading`、`tokio`、`OS_INTERFACES` |
| *（后续新建）* `octoii-desktop` | L3 | `octoii-core`, `octoii-protocol`, `octoii-host`, `octoii-ui` | `octoii-daemon`、`octoii-script`、`octoii-storage` |

---

## 3. Layer 0 · 纯叶节点详细重构规格

### 3.1 `crates/octoii-core`：纯确定性领域内核（解决 `D-11`, `D-12`, `D-13`, `D-27`, `D-28`）

1. **剥离错放模块（零残留）**：
   - 将 `settings.rs`、`peer.rs` 迁出至 `octoii-protocol`；
   - 将 `LocalProcState` 从 `octoii-core` 迁入 `octoii-daemon::exec`（该类型为宿主机进程运行态细节，不属于纯领域内核）；
   - 删除 0 实现且破坏 `Send` 的 `SyscallHandler` 与 `AgentInjection::direct_syscall`；
   - 删除 0 外部调用的 `verify::{script_pending, redacted_output}` 与 `declarations::{script_signature, search}`。
2. **拆分过载 `syscall.rs`（958 LOC）**：
   拆分为 `src/syscall/` 目录：
   - `mod.rs`（`Syscall` / `SyscallReply` 顶层分发枚举与版本常量）
   - `proc.rs`（`SpawnRequest`、`ProcRef`、`ProcTarget`、`SendReceipt`、`WaitMode`、`Cascade`）
   - `session.rs`（Workspace / Session / Relocation / Schedule / Memory 调用）
   - `approval.rs`（Approval / Grant / Peer 操作调用）
   - `browser.rs`（Browser / Port Lease 调用）
3. **剔除生产态 `bytes` 与 `http` 依赖**：
   - `MockTransport`（`llm.rs:280`）移入 `#[cfg(any(test, feature = "test-support"))]`，其所需的 `http` / `bytes` 改为 optional 依赖（仅 `test-support` 启用）；
   - 将 `llm.rs` 剩余唯一一处 `http::Uri` 替换为已有的 `url::Url`。
4. **规范二进制确定性哈希（根治 `D-12`）**：
   新增 `crates/octoii-core/src/canonical.rs`，提供确定性长度前缀编码器 `CanonicalEncoder`（大端序长度 + UTF-8 字节 + 显式变体 discriminant `u8`）：
   - `BlockId::for_kind`（`block.rs:33-43`）改用 `CanonicalEncoder` + `blake3::Hasher::new_derive_key("octoii/v2/block/kind")`，彻底脱离 `serde_json::to_vec`；
   - `HostContact::digest`（`host_contact.rs:177-187`）改用 `CanonicalEncoder` 按显式字段序编码后派生 `blake3::derive_key("octoii/v2/host-contact", ...)`，不再受结构体字段重命名或 JSON 键序影响。
5. **敏感类型强制 `ZeroizeOnDrop`（根治 `D-13`）**：
   - `octoii-core` 引入 `zeroize = { version = "1", features = ["derive"] }`；
   - `secrets::Redacted<T: Zeroize>` 实现 `ZeroizeOnDrop`（显式 `Drop` 擦除内部值），`ProcToken` 实现 `Zeroize` + `ZeroizeOnDrop`；
   - 明确与 `octara::Redacted` 的边界：`octoii_core::secrets::Redacted` 是带内存擦除语义的安全凭证包装，UI 层渲染脱敏统一经由 `octoii-protocol` 转换为不可逆掩码字符串，禁止 UI 直接持有明文 `Redacted<T>`（解决 `D-28`）。
6. **ID 类型统一序列化契约（协同 `D-11`, `D-28`）**：
   - `HostId`、`DeviceId`、`SessionId`、`ProcId`、`WorkspaceId`、`BlockId`、`ApprovalId` 统一通过宏实现 `Serialize`/`Deserialize`：当 `serializer.is_human_readable()` 时编码为小写定长 hex，二进制格式（`postcard`）下编码为定长原始字节数组 `[u8; N]`；
   - 与 `siphon_sdk::HostId` 之间仅在 `octoii-storage` 边界层保留显式 `From`/`Into` 转换函数，业务 crate 禁止直接导入 `siphon_sdk::HostId`。

### 3.2 新建 `crates/octoii-protocol`：全端唯一跨进程/跨端契约真源（根治 `D-01`, `D-02`, `D-03`, `D-13`, `D-28`）

**定位**：纯数据结构与纯校验函数叶 crate，**无任何 `#[cfg(unix)]`、无异步运行时、无 I/O、无 UI 框架**，全平台（macOS / iOS / Linux / Windows / Wasm）无条件编译。

**模块划分（每项概念唯一真源）**：

```text
crates/octoii-protocol/src/
├── lib.rs
├── rpc.rs          // RpcRequest / RpcCall / RpcReply / RpcFrame / RpcError / SOCKET_NAME
│                   // RpcCredential(ZeroizeOnDrop) / WindowCredential(ZeroizeOnDrop)
├── window.rs       // WindowSnapshot / WindowMode / WindowStatus / WindowMount /
│                   // MountedBlock / PaneRef / BlockPlacement / AnchoredDraft /
│                   // CiteRange / WindowCommand / WindowAction / WindowRequest / WindowResponse
├── browser.rs      // 从 octoii-client/src/browser.rs 迁入的纯 BrowserPane / BrowserCommand / Reply DTO
├── projection.rs   // ApprovalSnapshot / ApprovalActivity / ApprovalKey / PendingState /
│                   // ProcEntries / SessionSummary 纯视图类型（剥离存储读取器）
├── attachments.rs  // ComposerAttachment / MIME 白名单与校验纯函数（剥离硬编码英文 UI 提示）
├── settings.rs     // 从 octoii-core 迁入的 Settings / ProviderKey(ZeroizeOnDrop) +
│                   // 统一合并 ModelSettings 与 ModelChoice -> 唯一 ModelProfile / ModelInfo / ModelSelection
├── peer.rs         // 从 octoii-core 迁入的 Peer 视图与配对 DTO
├── config.rs       // 从 octoii-script/src/config.rs 抽离的 CheckedConfig / ScriptGraph /
│                   // ActionId / TriggerSpec / CapabilitySpec 纯 Schema 与静态校验
├── directives.rs   // 从 octoii-ui/src/directives.rs 抽离的纯 Directive 解析/状态模型
│                   // （使 octoii-cli 与 octoii-ui 共享同一套数据模型，彻底切断 cli -> ui）
└── scene.rs        // 从 octoii-client/src/scene.rs 迁入的 check_static_packet
```

**关键收口收益**：
- `octoii-ui` 依赖从 `octoii-core + octoii-client`（传递引入 `storage` + `siphon-sdk` + `libloading` + `tokio`）收缩为 **`octoii-core + octoii-protocol`**，彻底零 I/O、零异步运行时、零 Unix 绑定；
- `octoii-daemon` 与 `octoii-runtime` 不再依赖 `octoii-client`，彻底消除倒挂环；
- `ModelSettings` 与 `ModelChoice` 合并为唯一规范类型 `ModelSelection` + `ModelInfo`，消除重复模型（`D-28`）；
- `RpcCredential`、`WindowCredential`、`ProviderKey` 全部实现 `ZeroizeOnDrop`（`D-13`）。

### 3.3 `crates/octoii-script`：纯确定性 QuickJS-NG VM 叶 crate（根治 `D-02`）

1. **彻底剥离应用配置层**：
   - 删除 `crates/octoii-script/src/config.rs`（717L）：其中纯 Schema / 静态图校验类型迁入 `octoii-protocol::config`，`init.ts` 文件加载、沙箱求值与审批签名逻辑迁入 `octoii-daemon::automation::init_config`；
   - 移除 `Cargo.toml` 中的 `octoii-core` 与 `rustix` 依赖；
   - `octoii-desktop` 与 `octoii-cli` 的 `Cargo.toml` 移除 `octoii-script`，不再为读取配置 Schema 而编译链接 QuickJS-NG C 代码与 SWC。
2. **纯 Host 回调注入接口**：
   - `octoii-script` 不再直接碰文件系统或硬编码路径，改为通过宿主注入的 trait 加载模块：
     ```rust
     pub trait ModuleLoader {
         fn load(&self, canonical_specifier: &str) -> Result<ModuleSource, ScriptError>;
     }
     ```
   - 保留既有确定性步数预算（`step_budget`）、堆内存上限（`memory_limit_bytes`）、输出/事件配额计费与 `catch_unwind` FFI 安全围栏。

### 3.4 `crates/octoii-sandbox`：纯无状态 OS 隔离叶 crate（根治 `D-19`, `D-20`, `D-28`）

1. **剥离全部 5,479 LOC 分布式远端执行代码**：
   - 将远端协议、执行状态机、输出和审批迁入 `crates/octoii-exec-proto`。派发日志的 `ManagedExecJournal` 契约归执行协议，落盘实现归 `octoii-daemon::store::dispatch_log`，复用唯一的卷记录编码器。
   - 删除 `Cargo.toml` 中的 `remote` / `signed-approval` features 以及 `octoii-e2ee`、`postcard`、`blake3`、`hex`、`serde`、`bytes` 依赖；
   - 彻底清理 `lib.rs` 中全部 16 处 `#[cfg(feature = "remote")]` 条件分支，`Executor` / `ChildProcess` / `LocalExecutor` 回归纯粹的本地进程与 PTY 隔离契约；
   - 消除 `process/unix.rs` 中 4 处 `#[path = "..."]`，改用标准子模块目录组织（`process/mod.rs` + `process/capture.rs` / `linux.rs` / `macos.rs` / `pty.rs`）。
2. **三项 OS 安全加固（根治 `D-20`）**：
   - **macOS `sandbox-exec` 防 TOCTOU（`process/macos.rs:62-115`）**：在进入 `sandbox-exec` 前通过 `PathPolicy::open_dir_anchored()` 打开工作区与目标目录的 `OwnedFd`，用 `fcntl(fd, F_GETPATH)` 提取内核解析后的真实规范路径生成 Seatbelt 规则，并保留目录 FD 供子进程 `fchdir(fd)`，封堵字符串路径解析与 `exec` 之间的 symlink 替换窗口；
   - **macOS `open_leaf` 防设备节点/FIFO 阻塞（`path.rs:291-305`）**：`openat` 强制附加 `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`，打开后立即执行 `fstat(fd)` 校验 `S_ISREG(st.st_mode)` 且比对 `(st_dev, st_ino)`，非普通文件立即关闭并返回 `SandboxError::NonRegularFile`，再清掉 `O_NONBLOCK`；
   - **Linux seccomp 策略升级与内核兼容降级（`process/linux.rs:133-283`）**：
     - 将硬编码架构 syscall 号黑名单替换为按架构表驱动的**显式最小权限 Allowlist + 分级拒绝策略**（覆盖 `x86_64` 与 `aarch64`），禁止未知新 syscall 默认放行；
     - Linux 宿主机基线为 6.12 LTS 及更新版本，包括 7.0+。活进程由拥有者在回收 leader 前清理进程组，持久会话由认证 Holder 清理。跨重启孤儿只通过验证过的 pidfd 执行组信号。低于 6.9 的内核缺少这项能力时返回结构化 `Unsupported`。
3. **统一安全读文件原语（协同 `D-28`）**：
   - 由 `octoii-sandbox::fs::read_regular_bounded(dir_fd, rel_path, max_bytes)` 提供全仓唯一的 `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `fstat(S_ISREG)` 限长读文件函数，替代散落在 `daemon` / `script` / `cli` 的 3 份重复实现。

### 3.5 `crates/siphon-sdk`：模块规整与窄公共 API（根治 `D-15`, `D-24`, `D-26`）

1. **消除 9 处 `#[path = "native_*.rs"]` 拼接**：
   - 建立标准目录 `crates/siphon-sdk/src/native/`，将 `native.rs` 改为 `native/mod.rs`，其余 9 个 `native_*.rs` 重命名为 `admin.rs`、`sync.rs`、`inbox.rs`、`ops.rs`、`replica.rs`、`store.rs`、`scan.rs`、`watch.rs`、`writer.rs`。
2. **测试迁出生产源码树**：
   - 将内联在 `native*.rs` 和 `native_replica_golden.rs` 中 ~1,250 LOC 的 `#[ignore]` 集成/黄金测试迁入 `crates/siphon-sdk/tests/`，不再膨胀库 crate 源码；
   - `StoreError::InjectedFault`（`error.rs:79`）仅在 `#[cfg(any(test, feature = "test-support"))]` 下编译，从生产错误契约移除（协同 `D-26`）。
3. **收窄公共导出面**：
   - 删除 `lib.rs:10-11` 的通配 `pub use native::*;`，改为显式导出稳定高层契约类型（`NativeVolumeStore`、`AuthenticatedHubTransport`、`LoadedLibrary` 等），彻底消除 `WatchEvent` 与 `LocalFuture` 根命名空间冲突，隐藏未使用的底层原始 C ABI 包装符号。

### 3.6 删除 `crates/octoii-shell`（根治 `D-25`）

- 实测全仓 0 依赖者、0 调用者，且已无计划中的独立用户面入口。
- 严格遵循零遗留铁律：**直接物理删除 `crates/octoii-shell/`**，同步从根 `Cargo.toml` 与 `tools/check_layers.py` 的 `CORE_PACKAGES` / 检查列表中移除。未来若需命令 AST 安全策略校验，直接在 `octoii-sandbox` 策略模块按真实需求实现。

---

## 4. Layer 1 · 存储、远端执行协议、便携身份与轻客户端重构规格

### 4.1 `crates/octoii-storage`：纯净生产存储、版本化信封与结构化错误（根治 `D-11`, `D-14`, `D-26`）

#### 4.1.1 清理死代码与隔离测试引擎（`D-26`）
- **物理删除 `src/local.rs`（244 LOC）**：全仓 0 调用，`LocalVolumeStore` 彻底移除；
- **`src/mem.rs`（1,659 LOC）迁入 `test-support` feature**：
  - `Cargo.toml` 中 `tempfile`、`tokio` 改为 `optional = true`，仅由 `[features] test-support = ["dep:tempfile", "dep:tokio", "siphon-sdk/test-support"]` 启用；
  - 生产依赖图（含 macOS / iOS / Linux Release）彻底不含 `MemVolumeStore`、`tempfile`、`tokio` 及 `StoreError::InjectedFault`。

#### 4.1.2 持久化记录版本信封 `RecordEnvelope`（根治 `D-11`）
全仓所有写入加密卷的 `postcard` 记录（覆盖 `octoii-storage`、`octoii-daemon/src/state/*`、`octoii-runtime`、`octoii-client/src/projection.rs` 共 30+ 处读写点）**禁止直接调用裸 `postcard::to_stdvec` / `postcard::take_from_bytes`**，必须全部收口到 `octoii-storage::codec` 唯一编解码入口：

```rust
pub const ENVELOPE_MAGIC: [u8; 2] = *b"O2";

/// 持久化记录二进制格式：
/// [0..2]  magic = b"O2"
/// [2..4]  schema_tag: u16 (大端序，显式区分记录族，防跨键错读)
/// [4..6]  schema_version: u16 (大端序，当前均为 1)
/// [6..]   postcard payload (严格检查无 trailing bytes)
pub trait VersionedRecord: Serialize + DeserializeOwned {
    const SCHEMA_TAG: u16;
    const CURRENT_VERSION: u16 = 1;
}

pub fn encode_record<T: VersionedRecord>(value: &T) -> Result<Vec<u8>, StoreError>;
pub fn decode_record<T: VersionedRecord>(bytes: &[u8]) -> Result<T, StoreError>;
pub fn decode_record_versioned<T, F>(bytes: &[u8], migrate: F) -> Result<T, StoreError>
where
    F: FnOnce(u16, &[u8]) -> Result<T, StoreError>;
```

**强制记录族注册表（`schema_tag` 唯一分配）**：

| `schema_tag` | 规范记录类型 | 原裸写位置 |
| :-: | --- | --- |
| `0x0001` | `SessionRecord` / `CatalogSessionIndex` | `daemon/state/sessions.rs`, `projection.rs` |
| `0x0002` | `ProcRecord` / `KernelMeta` | `daemon/state/mod.rs`, `projection.rs` |
| `0x0003` | `ProcEntry` / `EntryChunk` | `daemon/state/entries.rs`, `projection.rs` |
| `0x0004` | `ApprovalRequest` / `ApprovalDecision` / `ApprovalReceipt` | `daemon/state/approvals.rs`, `runtime/approval.rs`, `projection.rs` |
| `0x0005` | `DriverState` | `storage/octoii_store/driver_state.rs` |
| `0x0006` | `OutboxMessage` / `Alarm` | `storage/octoii_store/delivery.rs` |
| `0x0007` | `PtySnapshot` | `daemon/state/pty_snapshots.rs` |
| `0x0008` | `ScheduleRecord` / `ScriptApproval` | `daemon/state/schedules.rs` |
| `0x0009` | `BrowserEvidence` | `daemon/state/browser_evidence.rs` |
| `0x000A` | `RosterRevocation` / `ExecGrantRecord` | `daemon/state/roster_revocation.rs`, `runtime/profile/exec_grants.rs` |

- **零 trailing bytes 铁律**：`decode_record` 强制校验 `rest.is_empty()`；若 `schema_tag` 不匹配返回 `StoreError::SchemaMismatch`，若 `schema_version > CURRENT_VERSION` 返回 `StoreError::UnsupportedSchemaVersion { tag, found, max_supported }`。
- 未来字段演进只需递增对应记录族的 `CURRENT_VERSION` 并在 `migrate` 分支实现从 `vN -> v(N+1)` 的显式纯函数升级，彻底根除位置敏感反序列化炸弹。

#### 4.1.3 结构化错误透传与 `StoreKey` 键空间唯一常量（根治 `D-14`）
- **删除 `native_observer_error` 拍扁函数**（`octoii_store.rs:423-427`），改为对 `siphon_sdk::Error` 全部变体的**穷举无通配（exhaustive）`match` 映射**：
  - `Unauthorized` / `ScopeDenied` → `StoreError::Unauthorized`
  - `LeaseFenced` / `StaleGeneration` → `StoreError::Fenced`
  - `EngineClosed` → `StoreError::EngineClosed`
  - `NotFound` → `StoreError::NotFound`
  - `Corrupt` / `DigestMismatch` → `StoreError::Corrupt { detail }`
  - `TransientIo` / `Busy` → `StoreError::Transient { detail }`（直接支撑 §5.4 的可恢复健康状态机！）
- **统一 `StoreKey` 前缀常量**：将 `LOG_PREFIX`、`DRIVER_PREFIX`、`APPROVAL_*_PREFIX`、`CATALOG_SESSION_INDEX`、`PTY_SNAPSHOT_PREFIX`、`SCHEDULE_PREFIX`、`EVIDENCE_PREFIX` 全部集中于 `octoii-storage::keys` 模块公开常量与构造器，清除 `octoii-client/src/projection.rs` 与 `octoii-daemon/src/state/` 中的硬编码字面量。

### 4.2 新建 `crates/octoii-exec-proto`：分布式远端执行协议与状态机（根治 `D-19`）

从 `crates/octoii-sandbox` 彻底剥离全部 5,479 LOC 远端执行代码，成立独立 Layer 1 crate `crates/octoii-exec-proto`：

```text
crates/octoii-exec-proto/src/
├── lib.rs
├── frame.rs          // RemoteFrame / RemoteRequest / RemoteResponse 显式版本化 wire codec
├── managed.rs        // ManagedExecServer / ManagedLaunch / ManagedExit（原 remote/managed.rs）
├── client.rs         // RemoteExecutor / RemoteChild（原 remote.rs 客户端侧）
├── output.rs         // ProcessOutput / OutputStream / 有界环形输出缓冲
└── approval.rs       // 绑定 octoii-e2ee 验签
```

- **唯一依赖**：仅依赖 `octoii-sandbox`（复用本地隔离进程执行器）+ `octoii-e2ee` + `postcard` + `blake3` + `bytes` + `serde`。
- **零反向污染**：`octoii-sandbox` 完全不知道 `octoii-exec-proto` 的存在，本地 `Executor` trait 不再包含任何 `#[cfg(feature = "remote")]` 方法。
- 由 `octoii-daemon::store::dispatch_log` 实现 `ManagedExecJournal`。执行协议不依赖存储层。

### 4.3 `crates/octoii-runtime`：真正的跨端便携身份与密钥运行时（根治 `D-21`, `D-22`）

**重构目标**：让 `octoii-runtime` 名副其实地成为 macOS / iOS / Linux 共享的便携运行时库。

1. **彻底切断反向依赖与宿主机杂项（`D-21`）**：
   - 删除 `Cargo.toml` 中的 `octoii-client` 依赖（`approval.rs`、`profile.rs` 改用 `octoii-protocol::projection` + `octoii-storage::ReadGrant`）；
   - 将 **daemon / 桌面宿主机专用模块**迁出 `octoii-runtime`：
     - `daemon_launch.rs` → 迁入 `octoii-client::daemon_launch`（客户端启动/探测常驻 daemon 属于客户端职责）；
     - `profile/exec_grants.rs`、`profile/exec_replica.rs`、`CredentialKey::Holder` → 迁入 `octoii-daemon::peer` / `octoii-daemon::exec`；
     - `lifecycle/macos.rs`（含 raw `#[link(name = "IOKit")]` 与 `CoreFoundation` FFI）→ 迁入 `octoii-daemon::platform::macos_power`（仅宿主机 daemon 需要 `IOPMAssertion` 睡眠锁；`octoii-runtime` 仅保留纯 trait `PowerAssertion` / `SleepObserver` 与 `HostClock`）。
2. **对称的 macOS / Linux 注入式 `CredentialStore`（根治 `D-21`, `D-22`）**：
   - 将原错放在 `apps/octoii-cli/src/profile_keychain.rs` 的 macOS Keychain 实现收回至 `crates/octoii-runtime/src/profile/keychain/`，与 `linux.rs` 对称组织：
     ```rust
     pub trait CredentialStore: Send + Sync {
         fn load(&self, key: CredentialKey) -> Result<Option<Redacted<Vec<u8>>>, ProfileError>;
         fn store(&self, key: CredentialKey, secret: &Redacted<Vec<u8>>) -> Result<(), ProfileError>;
         fn delete(&self, key: CredentialKey) -> Result<(), ProfileError>;
     }
     ```
   - 提供 `OsCredentialStore`（macOS Security Framework / Linux `systemd-creds` + Secret Service / iOS Keychain 通过平台 feature 开关注入）与 `MemoryCredentialStore`（仅 `test-support`），全部通过 `LocalProfile::open(root, Arc<dyn CredentialStore>)` 构造注入，**彻底消灭进程全局单例与 CLI 子进程中转 Keychain**。
   - **安全红线保留**：桌面进程（`octoii-host` / `octoii-desktop`）的只读卷授予仍然严格受 `ReadOnlyEnvelope` 隔离，不触碰 `Volume::Secrets`；操作员签名与服务配置变更通过经认证的 `octoii/v1` RPC 或 `DeviceApprover` 显式授权流完成，而非裸 spawn CLI 子进程。
3. **异步 `HttpsHub` 取代阻塞 `ureq`（`D-21`）**：
   - `crates/octoii-runtime/src/hub_transport.rs` 移除同步阻塞依赖 `ureq`，改用全仓已有的纯 Rust 异步栈 `hyper` + `hyper-util` + `rustls`（沿用内置 Mozilla roots 与既有 `MAX_HUB_MESSAGE = 34 MiB` 严格限制），消除在 Tokio 线程上阻塞调用导致的工作线程饥饿风险。

### 4.4 `crates/octoii-client`：薄 UDS RPC 客户端与只读卷投影（根治 `D-01`）

经过 §3.2 将全部纯协议 DTO / View / Scene / Browser / Attachments 迁入 `octoii-protocol` 后，`octoii-client` 回归极简薄客户端本质（预计从 2,396 LOC 瘦身至 ~1,100 LOC）：

```text
crates/octoii-client/src/
├── lib.rs
├── transport.rs      // 纯 UDS 帧读写与连接管理（仅 #[cfg(unix)]，替代原 ipc.rs + rpc.rs 传输部分）
├── client.rs         // OctoiiClient：call_syscall / window_action / attach_window /
│                     // observe_terminal / observe_entries / observe_config_events
├── scoped_reader.rs  // 端无关只读卷访问 ScopedReader / ScopedVolume / ReadGrant
├── projection.rs     // 从 ScopedVolume 读取并用 RecordEnvelope 解码为 octoii-protocol::projection 视图
└── daemon_launch.rs  // 从 octoii-runtime 迁入的 ensure_daemon（仅 #[cfg(unix)]）
```

- **单向消费**：仅 `octoii-host`、`octoii-cli`（及未来 iOS 客户端的 `ScopedReader`）依赖 `octoii-client`；`octoii-daemon`、`octoii-runtime`、`octoii-ui` 零依赖 `octoii-client`。

---

## 5. Layer 2 · `octoii-daemon` 独立二进制化、并发重写与 6 子系统拆解

`octoii-daemon` 占非 UI 代码 **40.8%（41,165 LOC）**，是本次重构的核心深水区。目标是将其彻底改造为**独立可执行服务二进制、零 `#[path]` 拼接、零环引用、零持锁 I/O、可自愈的高并发常驻内核**。

### 5.1 独立可执行二进制（根治 `D-03`）

- 将常驻服务入口从 `apps/octoii-cli/src/daemon.rs` 与 `apps/octoii-cli/src/main.rs:118` 抽离，在 `crates/octoii-daemon`（或 `apps/octoii-daemon`）直接产出独立二进制 **`octoii-daemon`**（同时承担 `octoii-daemon serve` 与 `octoii-daemon __term-holder` 终端托管入口）；
- `octoii-cli` 的 `daemon start / stop / status / install` 仅通过 `launchd` / `systemd` 或 `exec` 同目录的 `octoii-daemon` 二进制启动服务，通过 `octoii.sock` RPC 通信，**彻底从 `octoii-cli` 依赖树删除 `octoii-daemon`**；
- 发布版本号 `BUILD_VERSION` 统一由 `octoii-protocol::release` 导出，`HostPublication` 类型迁入 `octoii-protocol::peer`。

### 5.2 消灭全部 11 处 `#[path]` 与 6 子系统规范目录树（根治 `D-15`, `D-16`, `D-17`）

删除 `crates/octoii-daemon` 中全部 **11 处 `#[path = ...]`**，将原上帝对象 `State`（32 字段 / 19 文件）、`ProcManager`（19 文件）、`StateStore`（16 文件）拆解为 **6 个边界清晰、严格单向依赖的子系统 + 纯仓储层 + 纯传输层**：

```text
crates/octoii-daemon/src/
├── main.rs                    // 独立 octoii-daemon 二进制入口（serve / __term-holder）
├── lib.rs                     // 仅暴露测试装配所需的 DaemonApp 构造函数
├── runtime_wiring.rs          // 唯一依赖注入装配根（构造 6 子系统并单向接线，零 Weak 环）
├── platform/
│   └── macos_power.rs         // 从 octoii-runtime 迁入的 IOKit 防休眠锁（实现 PowerAssertion）
├── store/                     // 纯加密卷仓储层（禁止构造 MountedBlock/PaneRef 等 UI DTO！）
│   ├── mod.rs                 // StateStore（仅依赖 core + protocol::storage + storage）
│   ├── sessions.rs            // Session / Workspace / Relocation 持久化（原 state/relocate_workspace.rs 归位）
│   ├── entries.rs             // ProcEntry 冷存与派发预留
│   ├── approvals.rs           // 签批请求/决定/回执
│   ├── pty_snapshots.rs       // 终端快照
│   ├── schedules.rs           // 定时与脚本审批记录
│   ├── browser_evidence.rs    // Browser 证据落盘
│   └── roster_revocation.rs   // 成员吊销记录
├── hub/                       // 实时广播与全文索引（纯订阅层，无反向写权限）
│   ├── mod.rs
│   ├── event_hub.rs           // EntryTail / Terminal / ConfigChanged / SettingsChanged 广播
│   └── entry_index.rs         // 本地 EntryIndex
├── kernel_auth/               // 子系统 1：确定性 Kernel、Gate 鉴权与会话健康状态机
│   ├── mod.rs                 // KernelAuthService（保护内核状态的唯一细粒度锁）
│   ├── health.rs              // SessionHealth 状态机（取代全局 read_only = true）
│   ├── approvals.rs           // ApprovalDispatchGate 与审批命令执行
│   └── catalog.rs             // HostCatalog / Settings / Memory / Artifacts
├── exec/                      // 子系统 2：唯一进程/终端执行路由器（本地 + 远端大一统）
│   ├── mod.rs                 // ExecRouter（统一 Spawn/Read/Send/Stop/Wait，消灭 ToolGateway 分叉）
│   ├── local_state.rs         // 从 octoii-core 迁入的 LocalProcState
│   ├── drivers/               // ProcDriver：builtin / direct / acp(+acp_entry.rs 归位) / pty / profiles
│   ├── terminal_pool.rs       // HeldTerminal / TerminalActivity / PtySnapshots
│   └── exits.rs               // 进程退出回收与级联终止
├── worktree/                  // 子系统 3：独立 Git Worktree 队列服务
│   ├── mod.rs                 // WorktreeService（专用有界 blocking 队列，15s git 绝不阻塞 RPC）
│   └── repo_fingerprint.rs    // 仓库指纹计算
├── browser/                   // 子系统 4：统一 Browser 与 Port Lease 服务（消灭双套管理器）
│   ├── mod.rs                 // BrowserService（合并原 rpc/browser.rs + manager/host_browser.rs）
│   ├── sanitize.rs            // 唯一 URL 清洗、eval 校验与上传策略（修复 Upload 死分支）
│   ├── chrome.rs              // Chromium 隔离启动与清理（保留 env_clear + fd 3/4 + kill -pid）
│   ├── port_leases.rs         // 实例级 PortLeasePool（彻底删除全局 static LEASES）
│   └── projection.rs          // 纯 Browser 投影转换（消灭 host_browser -> rpc 倒置）
├── peer_mesh/                 // 子系统 5：PQC 隧道、入站多路分流与 Peer Grants 缓存
│   ├── mod.rs                 // PeerMeshService
│   ├── ingress.rs             // 顶层 PeerIngressRouter（从 drivers/remote_receiver.rs 抽出）
│   ├── exec_receiver.rs       // 纯远端 Exec 接收处理器（无顶层协议分流职责）
│   ├── exec_peer.rs           // X25519MLKEM768 隧道与 HostDirectory
│   ├── grants_cache.rs        // 内存 LRU/代次缓存 PeerGrants（消除每次同步读盘）
│   ├── pairing.rs             // 纯状态机 peer_pairing.rs
│   └── upgrade.rs             // 远端版本发布与自更新协调
├── automation/                // 子系统 6：定时调度与隔离 QuickJS 脚本工作池
│   ├── mod.rs                 // AutomationService（独立 tick 调度）
│   ├── worker_pool.rs         // 专用 OS 线程 / LocalSet 隔离池执行 QuickJS（100k steps 绝不堵主循环）
│   ├── init_config.rs         // 从 octoii-script/src/config.rs 迁入的 init.ts 加载/求值/审批
│   └── schedule.rs            // 定时任务触发与投递
└── rpc/                       // 纯本地控制面与窗口传输层（仅调用上述 6 子系统）
    ├── mod.rs                 // RpcServer（UDS 监听与 octoii/v1 编解码）
    ├── dispatch.rs            // 统一 Syscall / Window / Config 路由入口
    ├── tool_gateway.rs        // 仅做受控工具参数适配，100% 委托给 ExecRouter（零自建分支）
    └── window/                // WindowService + blocks.rs + scenes.rs（彻底消除 ../ 穿透）
```

**严格单向依赖律（零 `Weak<ProcManager>` / `Weak<WindowService>` 环引用）**：
- `rpc` → `{kernel_auth, exec, browser, peer_mesh, automation, hub}`
- `exec` → `{kernel_auth, worktree, peer_mesh, store, hub}`
- `automation` → `{kernel_auth, exec, store, hub}`
- `browser` → `{kernel_auth, store, hub}`（**禁止导入 `rpc`**）
- `peer_mesh` → `{kernel_auth, exec_receiver, browser, store}`（通过显式 trait 回调解耦，不反向持有 `RpcServer`）
- `store` → 仅依赖 `octoii-core` / `octoii-protocol` / `octoii-storage`（**禁止构造任何 `WindowSnapshot` / `MountedBlock` / `PaneRef`**；视图组装统一由 `rpc::window::blocks` 在上层完成）

### 5.3 并发模型重写：细粒度锁域、零持锁 I/O 与 O(1) 内核热路径（根治 `D-05`, `D-09`）

#### 1. 告别全局单锁：6 个独立细粒度锁域 + 强制锁序（Lock Ordering）
废除 `Rc<Mutex<State>>`，daemon 切换为多线程 Tokio Runtime（仅需 `!Send` 的 Siphon/QuickJS 句柄驻留各自专用单线程 Actor / Worker 通道），拆分为 6 个独立锁域，**全局强制单向加锁顺序（低号可向高号申请，严禁逆序）**：

```text
L1: KernelAuth::core_lock   (纯内存 Kernel + CheckoutGeneration + ActiveCount；纯同步 RwLock，持有时间 < 100µs)
L2: ExecRouter::table_lock  (本地/远端运行句柄表 + HeldTerminal 表；纯同步 RwLock)
L3: BrowserService::lock    (Browser 句柄与 TTL 表；纯同步 Mutex)
L4: PeerMesh::grants_lock   (已校验 PeerGrants 内存缓存；纯同步 RwLock)
L5: WindowService::lock     (窗口连接与 Pane 挂载态；纯同步 Mutex)
L6: StoreActor 通道         (mpsc 有界队列串行化加密卷写提交，替代大锁持锁写盘)
```

#### 2. **铁律：严禁持锁跨越任何 `.await`、磁盘 I/O、子进程或 QuickJS 执行**
所有阻塞或异步操作强制执行 **「短锁快照 → 释放锁 → 异步/阻塞执行 → 重新校验代次(generation)并短锁提交」**（两阶段 CAS 范式）：

| 原队头阻塞点（`D-05` 证据） | 重构后并发执行路径 |
| --- | --- |
| `manager/state.rs:598-742` `spawn` 持锁跨 15s `git worktree` + PTY + 80ms paste | ① 短锁 `L1` 过 `Gate` 并写入 `Spawning` 占位 + 获取 `checkout_generation`；② **释锁**，交给 `WorktreeService`（`spawn_blocking`）准备 worktree 并启动 PTY；③ 短锁 `L1+L2` 核对代次未过期后转入 `Running`（若过期则立即清理孤儿进程/worktree） |
| `manager/state.rs:1077-1169` `stop` 串行持锁等 `N × 1s` kill | ① 短锁 `L1+L2` 标记 `Stopping` 并取出目标句柄列表；② **释锁**，`futures::future::join_all` 并发执行 `SIGTERM -> timeout(1s) -> SIGKILL`；③ 短锁提交 `Exited` |
| `drivers/remote_receiver.rs:169-307` 持锁跨 Hub HTTPS + 15s `git` + `server.handle().await` | ① 无锁读 `L4` 缓存校验 Peer Grant；② Hub 同步与 `git` 准备全部在无锁异步任务中完成；③ 仅在写入回执/状态迁移时短锁 `L1` + 发往 `StoreActor` |
| `manager/mod.rs:951-1052` `tick()` 持锁做 Hub 同步 + 100k-step QuickJS + 写盘 | `tick()` 拆为 3 个独立后台循环：① `AutomationService` 触发脚本后投递到独立 QuickJS OS 线程工作池（带并发上限与步数预算）；② Hub 同步走异步 `HttpsHub` 任务；③ 磁盘提交走 `StoreActor` |
| `manager/wake.rs:24-45` 持锁跨 5s `refresh_hub_session` | `wake` 事件无锁发起带 5s 超时的异步 Hub 刷新，刷新结果经消息回传更新会话健康态 |

#### 3. O(1) 内核增量变更替代 3× 全量 `KernelSnapshot` Clone（根治 `D-09`）
- 在 `octoii-core::Kernel` 中引入 **`KernelTransaction` / `KernelDelta`**：
  - 每次变更在内存直接构造轻量 `KernelMutation`（单条 `ProcRecord` / `SessionRecord` 差异），通过 `StateVerifier::verify_mutation(&self, &mutation)` 在 O(1) 时间内校验单实体及关联不变量（全量 `verify_all` 仅在启动恢复与测试中执行）；
  - 落盘失败时按 `KernelUndo` 精准回滚单条变更，彻底消除热路径上每次变更做 3 次全量 `KernelSnapshot` clone + `Kernel::rehydrate` 的 O(N) 开销。

### 5.4 会话级自愈健康状态机与无锁防休眠计数（根治 `D-06`, `D-07`）

1. **废除全局不可逆 `read_only = true` 变砖机制（`D-06`）**：
   以**会话级健康状态机 `SessionHealth`** 取代全局 `read_only: bool`：
   ```rust
   pub enum SessionHealth {
       Healthy { lease_gen: u64 },
       /// 瞬态磁盘/网络/Hub 租约错误：仅暂停该会话写入并启动指数退避自愈，不连坐其他会话
       Degraded {
           since_ms: u64,
           reason: StoreError,
           attempts: u32,
           next_retry_ms: u64,
       },
       /// 明确收到 StoreError::Fenced（另一宿主合法接管写租约）：进入只读观察态，需显式重新抢占或迁移
       FenceLost { observed_at_ms: u64 },
   }
   ```
   - 借助 §4.1.3 结构化错误透传：`StoreError::Transient` 进入 `Degraded` 并按 `1s → 2s → 4s → ... → 30s` 自动重试恢复至 `Healthy`（同时向 UI 广播 `SessionHealthChanged`）；仅 `StoreError::Fenced` 进入该会话的 `FenceLost`，绝不再因单次抖动令整个 daemon 永久变砖。
2. **原子活跃计数根治 `try_lock` 误释防休眠锁（`D-07`）**：
   - `KernelAuth` 维护 `active_local_procs: Arc<AtomicUsize>`，仅在本地 Proc 进入 `Running` 时 `fetch_add(1, AcqRel)`、退出时 `fetch_sub(1, AcqRel)`；
   - `wake::local_working()` 直接读取 `active_local_procs.load(Acquire) > 0`，**完全无锁、零竞争、永不误判**。

### 5.5 `ExecRouter` 唯一收口：根治 `ToolGateway` 行为分叉（根治 `D-08`）

- 废除 `rpc/tool_gateway.rs:306-359` 中复制的 syscall 分发 `match`；
- `ExecRouter` 对外提供唯一的 `dispatch(principal, syscall)` 方法，完整覆盖本地 Proc、本地 PTY、远端 Proc、远端 PTY 四象限的 `Spawn` / `Read` / `Send` / `Stop` / `Wait`；
- `ToolGateway` 仅负责将工具调用参数转换为标准 `Syscall` 并施加调用方 `ProcClaims` 凭证，100% 委托给 `ExecRouter::dispatch`，结构性杜绝本地与远端路径分叉。

### 5.6 `BrowserService` 大一统、实例级 `PortLeasePool` 与全量 `HostClock` 注入（根治 `D-10`, `D-17`, `D-18`）

1. **合并两套 Browser 管理器（`D-18`）**：
   - 删除 `rpc/browser.rs` 与 `manager/host_browser.rs` 的重复句柄表、TTL 清理、eval 校验与 URL 清洗代码，统一收口到 `browser::BrowserService` + `browser::sanitize`；
   - 明确并修复 `Upload` 死分支（`host_browser/peer.rs:401-415` vs `host_chrome.rs:645-647`）：在协议层与 `BrowserCapability` 显式区分 `HostBrowserMode::Local` 与 `HostBrowserMode::ScopedPeer`，Scoped Peer 浏览器在 `Gate` 入口即明确返回结构化 `GateError::UnsupportedInScopedBrowser`，彻底消除调用已通过鉴权却在底层 `Chrome::upload` 无条件拒绝的死路径（若未来开放经审批的文件上传，统一通过带哈希校验的专用暂存目录能力开启）。
2. **消灭全局 `static LEASES`（`D-10`）**：
   - 将 `manager/browser_port.rs:68` 的进程全局 `static LEASES` 重构为 `BrowserService` 实例持有的 `PortLeasePool`（基于实例内 `Mutex<BTreeMap<u16, LeaseEntry>>` + `Arc<Semaphore>` 配额），彻底支持同进程多 daemon 并发测试与干净销毁。
3. **全 daemon 强制注入 `HostClock`（`D-10`）**：
   - `BrowserService`、`RpcServer`、`PeerMesh`、`AutomationService`、`ProcManager` 统一注入 `clock: HostClock`（带休眠补偿单调时钟），彻底清除 `host_browser.rs:106`、`rpc/browser.rs:120` 等处的裸 `Instant::now()`，并由 §7 的 `check_layers.py` 永久封禁。
4. **Peer Grants 缓存与入站分流归位（`D-17`）**：
   - `PeerIngressRouter` 从 `drivers/remote_receiver.rs:70-90` 提升为 `peer_mesh::ingress`，顶层按帧类型分流至 `exec_receiver` / `browser` / `port_leases` / `upgrade`；
   - `peer_mesh::grants_cache` 在内存缓存经签名验证的 `ExecPeerGrants`（按文件 `(mtime, size, blake3)` 或显式写入事件失效），消除热路径同步读盘。

---

## 6. Layer 2–3 · 零 `octara*` 无头 `octoii-host` 抽离与瘦身 `octoii-cli`

### 6.1 新建 `crates/octoii-host`：抽离 100% UI 无关的跨端宿主控制器（根治 `D-04`）

鉴于旧 `crates/octoii-ui` 与旧 Octara `0.7.0` 桌面壳已归档于 `backup/ui-phase-r1`、后续 UI 将基于 **Octara `0.8+` 原生优先从 0 到 1 重写**，Wave 6 从 `backup/ui-phase-r1:apps/octoii-desktop/src/macos/**` 仅提取 **100% UI 框架无关（零 `octara*`、零 Metal/帧捕获/视觉 Demo）** 的无头宿主控制器，成立独立 Layer 2 crate **`crates/octoii-host`**，供未来 macOS / iOS / Linux / Windows 壳直接复用：

```text
crates/octoii-host/src/
├── lib.rs
├── platform.rs           // 极小 PlatformAdapter trait（全平台唯一适配面）
├── runtime.rs            // 单共享多线程 Tokio Runtime 持有器（全宿主唯一）
├── session_host.rs       // 无头窗口会话状态机、命令派发与事件流（替代旧 window.rs 业务内核，零 octara*）
├── terminal.rs           // 平台无关 VT + PTY 控制器（依赖 octoii-term）
├── browser/              // 平台无关 Browser Bridge 控制器与传输
├── settings_backend.rs   // 直连 RPC + octoii-runtime（零 CLI 子进程代理）
├── config_watcher.rs     // 基于通用 ObserveConfigEvents UDS 推送流（取代 5s 轮询，直接承接 RFC-0012）
└── live_entries.rs       // 实时流式条目订阅聚合
```

**极小 `PlatformAdapter` trait（纯宿主机能力，零渲染框架耦合）**：

```rust
pub trait PlatformAdapter: Send + Sync + 'static {
    fn system_appearance(&self) -> SystemAppearance;
    fn subscribe_appearance(&self, on_change: Box<dyn Fn(SystemAppearance) + Send + Sync>) -> SubscriptionGuard;
    fn open_external_url(&self, url: &url::Url) -> Result<(), HostError>;
    fn pick_files(&self, req: FilePickerRequest) -> Result<Vec<PathBuf>, HostError>;
    fn show_notification(&self, note: HostNotification);
    fn credential_store(&self) -> Arc<dyn octoii_runtime::CredentialStore>;
}
```

### 6.2 单共享 Tokio Runtime 与消灭全部 7 条 CLI 子进程代理通道（根治 `D-22`）

1. **唯一共享异步运行时**：
   - `octoii-host::HostRuntime` 在应用启动时创建**唯一一个多线程 Tokio Runtime**，通过 `Handle` 注入全部控制器；
   - **彻底删除**旧 `init_config.rs:59-75` 与 `settings.rs:874-882` 中每次轮询/每次点击在后台线程新建 `tokio::runtime::Builder::new_current_thread()` 的反模式。
2. **消灭全部 7 条 `Command::new("octoii")` 代理通道与 5s 轮询**：

| 原 CLI 子进程黑魔法（`D-22` 证据） | 重构后规范路径（零子进程） |
| --- | --- |
| `macos/init_config.rs:45,64` 每 5s spawn `octoii config approved` | 通用 `ObserveConfigEvents` UDS 推送流 + 初始化单次拉取（直接承接 RFC-0012，配置/插件变更毫秒级推送，空闲进程创建归零） |
| `macos/settings_backend.rs:526` `__settings-operator` | 直接使用注入的 `octoii-runtime`（`DeviceApprover` + `OsCredentialStore`）或经 `octoii/v1` 认证 RPC |
| `macos/settings_backend.rs:557,576` `__settings-service` | 改为 `octoii-client` 查询/控制 daemon 状态 + 宿主机服务管理钩子 |
| `macos/window.rs:2078-2081` `__window-ticket --existing` | 直接通过 `octoii-client::OctoiiClient::issue_window_ticket`（使用宿主机 Keychain 中受保护凭证，零 CLI 子进程） |
| `macos.rs:427,443` 启动期两次 `Command::new(daemon)` | 使用 `octoii-client::ensure_daemon` 检测/拉起独立 `octoii-daemon` 二进制 |

3. **移除旧 Octara `0.7.0` 桌面依赖**：
   - 本重构工作区不再保留旧 `apps/octoii-desktop`、`visual_demo/` 与 `Cargo.toml` 中的旧 `octara* 0.7.0` 依赖（全部归档在 `backup/ui-phase-r1` 供参考），待后续新建 Octara `0.8+` Native-First UI 时按新版本干净引入。

### 6.3 `apps/octoii-cli`：彻底瘦身与按领域拆分 `commands.rs`（根治 `D-03`, `D-15`, `D-23`）

1. **切断 3 条重型错误依赖**：
   - 移除 `octoii-daemon`：daemon 进程改为独立 `octoii-daemon` 二进制（§5.1），CLI 仅通过 `octoii-client` 与 `launchd`/`systemd` 管理它；
   - 移除 `octoii-ui`：`proc_watch/directives.rs` 与 `inline.rs` 改用 `octoii-protocol::directives`（删除伪造空 `Catalog` 只为 `.status().label()` 的 hack），`commands.rs:1088` 的 `Action` 改用 `octoii-protocol::window::WindowAction`；
   - 移除 `octoii-script`：`apps/octoii-cli/src/config.rs` 改用 `octoii-protocol::config` + 调用 daemon 的 `RpcCall::CheckConfig` / `ApproveConfig` RPC，CLI 不再链接 QuickJS C 与 SWC；
   - 移除 `apps/octoii-cli/src/profile_keychain.rs`（已归位至 `octoii-runtime::profile::keychain`，同时 CLI 移除 `core-foundation` / `security-framework` 直接依赖）。
2. **拆分上帝文件 `commands.rs`（1,882 LOC）并消灭 3 处 `#[path]`**：
   - 将 `commands.rs` 拆分为 `src/commands/` 目录：`mod.rs`、`proc.rs`、`session.rs`、`workspace.rs`、`approval.rs`、`window.rs`、`config.rs`、`peer.rs`、`browser.rs`、`daemon_ctl.rs`，单文件严格 ≤ 500 LOC；
   - 消除 `commands.rs:36` 与 `proc_watch.rs:18,20` 的 3 处 `#[path = ...]`，改为标准 `src/proc_watch/mod.rs`。

---

## 7. `tools/check_layers.py` 永久架构门禁升级规格

为确保本次彻底重构后 **3–5 年内绝不回退**，必须将全部架构不变量编码为 [tools/check_layers.py](../../tools/check_layers.py) 的静态 CI 门禁（作为 Wave 1–6 的同步交付项，最终在 Wave 6 全部设为强制硬失败）：

### 7.1 四层 DAG 依赖图检查升级
1. **移除 `octoii-shell`**，新增 `octoii-protocol`、`octoii-exec-proto`、`octoii-host` 到对应分层集合；
2. **`octoii-ui` 纯净度升级**：`UI_EDGES = {"octoii-ui": {"octoii-core", "octoii-protocol"}}`，传递图禁止出现 `octoii-client`、`octoii-storage`、`siphon-sdk`、`libloading`、`tokio` 及任何 `OS_INTERFACES`；
3. **`octoii-core` 生产图升级**：`--no-default-features` 生产图禁止出现 `http`、`bytes`、`tokio`、`octoii-protocol`；
4. **`octoii-script` 叶节点检查**：禁止依赖 `octoii-core`、`octoii-protocol`、`rustix`、`tokio`；
5. **`octoii-sandbox` 叶节点检查**：禁止依赖 `octoii-e2ee`、`postcard`、`octoii-core`、`tokio`；
6. **`octoii-storage` 生产图检查**：默认（无 `test-support`）生产图禁止出现 `tempfile`、`tokio` 及 `InjectedFault` 符号；
7. **`octoii-runtime` 便携度检查**：禁止依赖 `octoii-client`、`ureq` 及任何 `OS_INTERFACES`（除显式 `keychain` 平台适配器边界外）；
8. **`octoii-host` 跨平台检查**：禁止依赖 `objc2*`、`appkit`、`metal`、`octara-render-metal`、`octoii-daemon`、`octoii-script`；
9. **`octoii-cli` 瘦身检查**：`--all-features` 传递图禁止出现 `octoii-daemon`、`octoii-ui`、`octoii-script`、`portable-pty`、`vt100`、`swc_ts_fast_strip`、`libloading`。

### 7.2 源码级静态红线新增 5 项检查
1. **零 `#[path = ...]` 拼接红线（`check_no_path_attrs`）**：
   扫描 `crates/*/src/**/*.rs` 与 `apps/*/src/**/*.rs`，禁止任何 `#[path = "..."]` 属性（彻底根绝 `D-15`、`D-24`）。
2. **禁止便携 crate 绕过层检查的 raw FFI（`check_no_raw_link_ffi`）**：
   扫描 `octoii-core`、`octoii-protocol`、`octoii-runtime`、`octoii-ui`、`octoii-host`、`octoii-storage` 源码，禁止出现 `#[link(name = ...)]`（直接封死 `lifecycle/macos.rs` 类绕过漏洞，`D-21`）。
3. **全域环境时钟检查扩展（`check_ambient_clock`）**：
   除 `octoii-core` 外，将 `AMBIENT_TIME` 静态检查扩展至 `octoii-protocol` 与 `crates/octoii-daemon/src`（仅白名单允许 `octoii-runtime/src/clock.rs` 与 `#[cfg(test)]` 块，封死 `D-10`）。
4. **持久化记录版本信封检查（`check_versioned_persistence`）**：
   在 `crates/octoii-daemon/src/store/`、`crates/octoii-runtime/src/`、`crates/octoii-client/src/projection.rs` 禁止直接调用裸 `postcard::to_stdvec` / `postcard::from_bytes` / `postcard::take_from_bytes`，强制统一经由 `octoii_storage::codec::{encode_record, decode_record*}`（封死 `D-11`）。
5. **宿主反模式与单文件规模护栏（`check_host_hygiene_and_file_size`）**：
   - `crates/octoii-host/src/` 与 `apps/octoii-desktop/src/`（不含 `visual_demo/` 与 `native_smoke.rs`）禁止 `tokio::runtime::Builder::new_current_thread` 及调用 `octoii` CLI 子进程（封死 `D-22`）；
   - 生产源码文件（剔除 `#[cfg(test)] mod tests` 之后）超过 **1,200 LOC** 时 CI 报错，防止新的上帝文件回潮（封死 `D-16`、`D-23`）。

---

## 8. 六波次原子实施路线（Wave 1 – Wave 6）

每一波次均设计为**独立可编译、全门禁绿通、零半成品残留的原子里程碑**，严格遵循“先高危止血与持久化基座 → 再依赖图解耦 → 再边界抽离与安全加固 → 最后 daemon 深度拆解与宿主瘦身”的顺序。

### Wave 1：高危运行时止血、持久化版本信封与内存/错误安全加固
- **覆盖缺陷**：`D-05`（核心高危持锁 I/O 止血）、`D-06`、`D-07`、`D-08`、`D-10`、`D-11`、`D-12`、`D-13`、`D-14`
- **关键交付**：
  1. `octoii-core`：新增 `canonical.rs` 修复 `block.rs` / `host_contact.rs` 确定性哈希；ID 类型统一 `is_human_readable()` 序列化；`Redacted`/`ProcToken` 补 `ZeroizeOnDrop`；
  2. `octoii-client` / `octoii-core`：`RpcCredential`/`WindowCredential`/`ProviderKey` 补 `ZeroizeOnDrop`；
  3. `octoii-storage`：新增 `codec::VersionedRecord` + `RecordEnvelope` 并将全部持久化读写点切换至版本信封；新增 `keys` 统一前缀常量；删除 `native_observer_error` 改为穷举结构化 `StoreError` 映射；
  4. `octoii-daemon`：
     - 将 `spawn` / `stop` / `remote_receiver` / `tick` / `wake` 5 处高危持锁 I/O 改为两阶段 CAS（释锁执行 + 校验代次提交），`tick` 内 QuickJS 移出锁外；
     - 用 `SessionHealth` 状态机替换不可逆全局 `read_only = true`；
     - 用 `AtomicUsize` 修复 `wake::local_working()` 的 `try_lock()` 误释防休眠锁 Bug；
     - `ToolGateway` `Read`/`Send`/`Stop` 统一委托至包含远端分支的唯一分发入口；
     - `browser_port.rs` 去除全局 `static LEASES`，`host_browser`/`rpc/browser` 改用注入 `HostClock`。
- **Wave 1 验收门禁**：
  - `cargo test --workspace --locked` 与 `--all-features` 全绿；
  - 新增专项回归测试：① 持锁期间并发 RPC/心跳无阻塞（模拟 2s 慢 `git`/QuickJS 时 RPC p99 < 50ms）；② 瞬态写盘失败进入 `Degraded` 并自动自愈恢复 `Healthy`；③ `Fenced` 仅隔离目标会话；④ `ToolGateway` 远端 Proc/PTY `Read`/`Send`/`Stop` 黄金用例；⑤ `RecordEnvelope` 篡改 tag / 高版本拒绝 / 往返测试；⑥ `CanonicalEncoder` 跨字段重排稳定测试。

### Wave 2：`octoii-protocol` 抽出、依赖倒挂解耦与僵尸代码物理清场
- **覆盖缺陷**：`D-01`、`D-02`、`D-03`（UI & Script 侧）、`D-25`、`D-26`、`D-27`、`D-28`（模型重复）
- **关键交付**：
  1. 新建 `crates/octoii-protocol`，迁移 RPC Wire / Window DTO / Browser DTO / Projection Views / Attachments / Settings & 统一 `ModelSelection` / Peer / Config Schema / Directives / Scene；
  2. `octoii-ui` 切断 `octoii-client`，仅依赖 `octoii-core + octoii-protocol`；
  3. `octoii-script` 删除 `config.rs`、`octoii-core`、`rustix`，暴露纯 `ModuleLoader` trait；`init.ts` 求值/审批迁入 `octoii-daemon`；`octoii-desktop` 与 `octoii-cli` 切断 `octoii-script`；
  4. `octoii-cli` 切断 `octoii-ui`（改用 `octoii-protocol::directives` 与 `WindowAction`）；
  5. 物理删除 `crates/octoii-shell`；
  6. `octoii-storage` 物理删除 `local.rs`，`mem.rs` 与 `StoreError::InjectedFault` 迁入 `test-support` feature；
  7. `octoii-core` 迁出 `settings.rs`/`peer.rs`/`LocalProcState`，删除死符号（`SyscallHandler`/`direct_syscall`/`verify::*`/`declarations::*`），`MockTransport` 进 `test-support` 并剔除生产 `http`/`bytes`，拆分 `syscall/` 目录。
- **Wave 2 验收门禁**：
  - `cargo check --target aarch64-apple-ios -p octoii-ui -p octoii-protocol -p octoii-core` 全绿；
  - `cargo tree -p octoii-ui` 确认 0 出现 `octoii-client`、`octoii-storage`、`siphon-sdk`、`libloading`、`tokio`；
  - `cargo tree -p octoii-storage --no-default-features` 确认 0 出现 `tempfile`、`tokio`；
  - `cargo tree -p octoii-core --no-default-features` 确认 0 出现 `http`、`bytes`；
  - `cargo test --workspace --all-features` 全绿。

### Wave 3：`octoii-sandbox` 纯化、`octoii-exec-proto` 抽离、OS 安全加固与 `siphon-sdk` 收口
- **覆盖缺陷**：`D-15`（sandbox/sdk 部分）、`D-19`、`D-20`、`D-24`、`D-28`（3 份安全读文件统一）
- **关键交付**：
  1. 新建 `crates/octoii-exec-proto`，迁出原 `sandbox` 全部 5,479 LOC 远端执行代码；`octoii-sandbox` 清除全部 16 处 `#[cfg(feature = "remote")]` 及 `octoii-e2ee`/`postcard` 依赖；
  2. `octoii-sandbox` 消除 4 处 `#[path]`，落地 3 项 OS 安全加固（macOS FD 锚定 `F_GETPATH`+`fchdir` 防 TOCTOU、`open_leaf` `O_NONBLOCK`+`fstat(S_ISREG)`、Linux seccomp 表驱动 Allowlist + `< 6.9` LTS 降级）并导出唯一 `fs::read_regular_bounded` 替代全仓 3 份重复实现；
  3. `siphon-sdk` 重组为 `src/native/` 标准目录（消除 9 处 `#[path]`），将 ~1,250L `#[ignore]` 集成测试迁入 `tests/`，收窄根导出面消除 `WatchEvent`/`LocalFuture` 冲突。
- **Wave 3 验收门禁**：
  - `cargo test -p octoii-sandbox -p octoii-exec-proto -p siphon-sdk --all-features` 全绿；
  - 新增沙箱安全回归用例（FIFO/设备节点拒绝不阻塞、symlink 竞态拦截、Linux seccomp allowlist 拒绝未授权 syscall 与老内核降级）；
  - `cargo check --target aarch64-unknown-linux-gnu -p octoii-sandbox -p octoii-exec-proto` 通过。

### Wave 4：`octoii-runtime` 便携纯化、对称注入式 Keychain、异步 `HttpsHub` 与 `octoii-client` 瘦身
- **覆盖缺陷**：`D-21`、`D-22`（runtime 侧）
- **关键交付**：
  1. `octoii-runtime` 切断 `octoii-client` 依赖；
  2. 迁出 `daemon_launch.rs` → `octoii-client`，迁出 `exec_grants`/`exec_replica`/`CredentialKey::Holder`/`lifecycle/macos.rs`（raw IOKit）→ `octoii-daemon`；
  3. 收回 `apps/octoii-cli/src/profile_keychain.rs` 至 `octoii-runtime::profile::keychain`，落地 macOS/Linux 对称注入式 `CredentialStore` trait；
  4. `hub_transport.rs` 用异步 `hyper` + `rustls` 替换阻塞 `ureq`；
  5. `octoii-client` 精简为纯 UDS 传输 + `ScopedReader` + `projection` + `daemon_launch`。
- **Wave 4 验收门禁**：
  - `cargo check --target aarch64-apple-ios -p octoii-runtime -p octoii-client` 全绿；
  - `cargo tree -p octoii-runtime` 确认 0 出现 `octoii-client`、`ureq`；
  - 源码静态验证 `octoii-runtime` 零 `#[link(name = ...)]`；
  - 真实 Hub 签批重连双顺序测试 + 异步 Hub 并发压测全绿。

### Wave 5：`octoii-daemon` 独立二进制化、消灭 11 处 `#[path]`、6 子系统拆解与 O(1) 内核热路径
- **覆盖缺陷**：`D-03`（daemon 侧）、`D-05`（彻底根治）、`D-09`、`D-15`（daemon 部分）、`D-16`、`D-17`、`D-18`
- **关键交付**：
  1. 产出独立 `octoii-daemon` 二进制（含 `serve` 与 `__term-holder`），`octoii-cli` 移除 `octoii-daemon` 依赖；
  2. 彻底消灭 `octoii-daemon` 全部 11 处 `#[path]`，按 §5.2 拆解为 6 个显式子系统 + `store/` + `hub/` + `rpc/`，消除 `Weak<ProcManager/WindowService>` 环引用、`store -> UI DTO` 倒置与 `host_browser -> rpc` 倒置；
  3. 落地 6 细粒度锁域（`L1`–`L6` 严格锁序）、专用 QuickJS 线程工作池（`automation::worker_pool`，后续直接被 RFC-0012 `PluginHost` / `RuleBus` 复用）、独立 `WorktreeService` 队列、Peer Grants 内存缓存与 `PeerIngressRouter`；
  4. **RFC-0012 减负衔接**：搬运旧 `init_config.rs` 至 `automation/` 时**仅做最简迁移保持既有门禁通过，不对旧 `init.ts` 注册逻辑做额外功能扩写**（RFC-0012 Phase E2 将直接物理替换为 `octoii.jsonc` + `CommandRegistry` + `RuleBus`）；
  5. `BrowserService` 大一统并清除 `Upload` 死分支；
  6. `Kernel` 引入 `KernelTransaction` / `KernelDelta` + `StateVerifier::verify_mutation`，消灭热路径 3× 全量 `KernelSnapshot` clone。
- **Wave 5 验收门禁**：
  - `cargo test -p octoii-daemon --all-features`（含全部 11k+ LOC 安全黄金回归用例）100% 全绿；
  - `cargo test --workspace --locked` 全绿；
  - 基准验证：1,000 Proc 会话下热路径状态变更从 O(N) 降至 O(1)（微秒级），并发 `git worktree` / QuickJS 执行不阻塞 RPC 心跳；
  - 静态扫描确认 `crates/octoii-daemon` 0 处 `#[path = ...]`、单生产文件 ≤ 1,200 LOC。

### Wave 6：零 `octara*` 无头 `octoii-host` 抽出、单共享 Runtime、`octoii-cli` 拆分与 CI 门禁终态锁定
- **覆盖缺陷**：`D-03`（闭环）、`D-04`、`D-15`（cli 闭环）、`D-22`（闭环）、`D-23`
- **关键交付**：
  1. 新建零 `octara*`、零 `octoii-ui` 的无头 `crates/octoii-host`，从 `backup/ui-phase-r1:apps/octoii-desktop/src/macos/**` 提取平台无关宿主控制器（`session_host` / `terminal` / `browser` / `settings_backend` / `config_watcher` / `live_entries`），定义极小 `PlatformAdapter` trait；同步从根 `Cargo.toml` 清除旧 `octara* 0.7.0` 依赖（后续新建 Octara `0.8+` UI 时再引入）；
  2. 落地唯一共享多线程 `HostRuntime`，删除全部 per-poll/per-click `Builder::new_current_thread()`，用通用的 `ObserveConfigEvents` 推送流（保持配置事件负载可扩展以直接承接 RFC-0012，不在旧 `init.ts` 字段上过度耦合）与直接 `octoii-client`/`octoii-runtime` 调用消灭全部 7 条 `Command::new("octoii")` 代理通道与 5s 轮询；
  3. `apps/octoii-cli/src/commands.rs`（1,882L）按领域拆分为 `src/commands/*.rs`（预留 `config.rs` 供 RFC-0012 扩展 `do`/`plugin`），消除 CLI 最后 3 处 `#[path]`；
  4. 升级并锁定 [tools/check_layers.py](../../tools/check_layers.py) 全部 §7 门禁（含 `octoii-host` 禁 `octara*` / `objc2*`），同步更新全仓文档。
- **Wave 6 终态验收门禁**：
  - `python3 tools/check_layers.py --slice3-exit`（含 §7 全部新门禁）全绿；
  - `cargo test --workspace --locked` & `cargo test --workspace --all-features` 全绿；
  - `cargo check --target aarch64-apple-ios -p octoii-core -p octoii-protocol -p octoii-storage -p octoii-runtime -p octoii-client -p octoii-host` 全绿；
  - `cargo check --target aarch64-unknown-linux-gnu -p octoii-daemon -p octoii-cli -p octoii-host` 全绿；
  - `cargo fmt --check` & `cargo clippy --workspace --all-targets -- -D warnings` 零告警；
  - 同机对比 `f35915a` 的 macOS ARM64 Release 单体和新双二进制合计大小。热缓存下分别测量 CLI 命令、daemon 和 Window 协议单行修改的增量编译中位数与实际重编集合。daemon 修改必须使 CLI 零重编，协议修改须保持 daemon、QuickJS 与 SWC 在 CLI 图之外。
  - 全仓 0 处 `#[path]`，空载 `octoii-host` 创建 `octoii` 子进程的次数为 0。CLI 生产图与 iOS 原生静态 SDK 图均不引入 `libloading`。

---

## 9. 全量缺陷闭环矩阵、风险控制与文档同步清单

### 9.1 28/28 缺陷闭环核对总表

| 缺陷编号 | 缺陷摘要 | 设计章节 | 落地波次 | 自动化防回退门禁 |
| :-: | --- | --- | :-: | --- |
| **D-01** | `octoii-client` 4 合 1 倒挂与非 Unix 破坏 | §3.2, §4.4 | Wave 2 | `check_layers.py` UI/Daemon/Runtime 图检查 + iOS 编译 |
| **D-02** | `octoii-script/config.rs` 把 QuickJS+SWC 拖进前端 | §3.2, §3.3 | Wave 2 | `check_layers.py` script 叶节点 + CLI/Desktop 禁 script |
| **D-03** | `octoii-cli` 链接 `daemon` + `ui` | §3.2, §5.1, §6.3 | Wave 2, 5, 6 | `check_layers.py` CLI 禁 `daemon`/`ui`/`script` |
| **D-04** | `octoii-desktop` 11.8kL 平台无关代码锁死 macOS | §6.1 | Wave 6 | `octoii-host` 跨 Linux/iOS `cargo check` + 禁 `objc2*` |
| **D-05** | `octoii-daemon` 全局单锁跨长 I/O/git/QuickJS | §5.3 | Wave 1, 5 | 并发队头阻塞压测（慢 I/O 下 RPC p99 < 50ms） |
| **D-06** | `read_only = true` 不可逆全局变砖 | §5.4 | Wave 1 | `SessionHealth` 瞬态自愈与 `FenceLost` 隔离单测 |
| **D-07** | `wake.rs` `try_lock()` 竞态误释防休眠锁 | §5.4 | Wave 1 | `AtomicUsize` 无锁活跃计数并发单测 |
| **D-08** | `ToolGateway` 漏掉远端 Proc/PTY 分支 | §5.5 | Wave 1, 5 | `ToolGateway` 远端 `Read`/`Send`/`Stop` 黄金测试 |
| **D-09** | 每次内核变更 3× 全量 `KernelSnapshot` clone | §5.3 | Wave 5 | `KernelTransaction` O(1) 变更与回滚单测/基准 |
| **D-10** | 绕过 `HostClock` 裸调 `Instant::now()` + `static LEASES` | §5.6, §7.2 | Wave 1, 5 | `check_layers.py` 扩展 daemon 环境时钟禁令 + 多实例并行测试 |
| **D-11** | 落盘 `postcard` 无版本信封 + ID 序列化不统一 | §3.1, §4.1.2 | Wave 1 | `check_layers.py` 禁裸 `postcard::` + 信封版本回归测试 |
| **D-12** | `block.rs`/`host_contact.rs` JSON 键序哈希 | §3.1 | Wave 1 | `CanonicalEncoder` 确定性向量黄金测试 |
| **D-13** | 5 类核心凭证缺失 `ZeroizeOnDrop` | §3.1, §3.2 | Wave 1 | 编译期 trait bound 断言（`assert_zeroize_on_drop::<T>()`） |
| **D-14** | `native_observer_error` 错误拍扁 + 硬编码前缀 | §4.1.3 | Wave 1 | `StoreError` 穷举映射单测 + 唯一 `StoreKey` 常量 |
| **D-15** | 全仓 28 处 `#[path = ...]`（daemon 占 11 处） | §3.4, §3.5, §5.2, §6.3 | Wave 3, 5, 6 | `check_layers.py` `check_no_path_attrs` 零容忍 |
| **D-16** | `State`/`ProcManager`/`StateStore` 上帝对象与环引用 | §5.2 | Wave 5 | 单文件 ≤ 1,200 LOC + `store` 禁 UI DTO 编译隔离 |
| **D-17** | `remote_receiver` 越权顶层分流 + grants 每次读盘 | §5.2, §5.6 | Wave 5 | `PeerIngressRouter` 分流单测 + grants 缓存命中测试 |
| **D-18** | 两套平行 Browser 管理器 + `Upload` 无条件拒绝死分支 | §5.6 | Wave 5 | 唯一 `BrowserService` 测试 + Scoped `Upload` 明确 `GateError` |
| **D-19** | `octoii-sandbox` 混入 5.5kL RemoteExec 污染本地接口 | §3.4, §4.2 | Wave 3 | `check_layers.py` sandbox 禁 `octoii-e2ee`/`postcard` |
| **D-20** | 沙箱 macOS TOCTOU / 设备节点阻塞 / Linux seccomp 黑名单 | §3.4 | Wave 3 | 3 项 OS 沙箱专项安全回归 + Linux cross-check |
| **D-21** | `octoii-runtime` 混入宿主机杂项、raw IOKit 与阻塞 `ureq` | §4.3, §7.2 | Wave 4 | `check_layers.py` 禁 `#[link]`/`octoii-client`/`ureq` |
| **D-22** | 7 条 CLI 子进程黑魔法 + 5s 轮询 + 临时 Tokio Runtime | §4.3, §6.2 | Wave 4, 6 | `check_layers.py` 禁 `new_current_thread`/CLI 代理 + 推送测试 |
| **D-23** | `octoii-cli/commands.rs` 1,882L 上帝文件 | §6.3 | Wave 6 | `check_layers.py` 单文件 ≤ 1,200 LOC 门禁 |
| **D-24** | `siphon-sdk` 9 处 `#[path]`、内联忽略测试、导出冲突 | §3.5 | Wave 3 | `check_layers.py` 零 `#[path]` + `tests/` 独立编译 |
| **D-25** | `crates/octoii-shell` 100% 孤儿 crate | §3.6 | Wave 2 | 目录物理删除 + Workspace 成员清单校验 |
| **D-26** | `octoii-storage` 生产编入 `local.rs`/`mem.rs`/`InjectedFault` | §4.1.1 | Wave 2 | `check_layers.py` storage 生产图禁 `tempfile`/`tokio` |
| **D-27** | `octoii-core` 生产 `MockTransport`/死抽象/错放模块 | §3.1 | Wave 2 | `check_layers.py` core 生产图禁 `http`/`bytes` |
| **D-28** | 跨 crate 重复模型（Model/HostId/Redacted）与 3 份读文件 | §3.1, §3.2, §3.4 | Wave 2, 3 | 唯一真源编译切换 + 统一 `octoii-sandbox::fs::read_regular_bounded` |

### 9.2 关键实施风险与缓解策略

1. **Wave 1 加密卷格式切换风险（`RecordEnvelope` 与 `v2` 确定性哈希）**：
   - 属于 `0.0.1` 零兼容期的一次性格式升级。开发机既有本地测试数据目录按 RFC-0005 §5 的既定部署纪律通过重建测试 profile 初始化，不在生产代码内保留裸 `postcard` 回退路径；同时所有集成测试 fixture 在 Wave 1 同步更新并锁定金标准字节向量。
2. **Wave 5 `octoii-daemon` 从 `LocalSet` 迁往多线程 Tokio 的 `!Send` 兼容风险**：
   - Siphon 原生句柄与 QuickJS `JSRuntime` 均为 `!Send`；按 §5.3 设计，两者分别驻留在专属 `StoreActor`（单线程）与 `AutomationWorkerPool`（每 OS 线程独立 QuickJS Runtime），通过有界 `tokio::sync::mpsc` + `oneshot` 通道与主多线程 Tokio 通信，既彻底消除单线程队头阻塞，又 100% 满足 Rust 线程安全类型系统。
3. **Wave 6 macOS App Bundle 打包路径同步**：
   - `octoii-daemon` 成为独立二进制后，同步更新 `apps/octoii-desktop/bundle-assets/`、`tools/sign_release.swift` 与 `launchd`/`systemd` 服务模板，使桌面 `.app` 内同时签名打包 `octoii-daemon` 与 `octoii-desktop`（不再塞入全量 `octoii` CLI 作为内部代理）。

### 9.3 必须同步更新的文档清单（随 Wave 6 收尾）

- [docs/ARCHITECTURE.md](../ARCHITECTURE.md)：更新 4 层拓扑、新增 `octoii-protocol` / `octoii-exec-proto` / `octoii-host`、独立 `octoii-daemon` 二进制与删除 `octoii-shell`；
- [docs/TOOLS.md](../TOOLS.md) & [docs/HARNESS.md](../HARNESS.md)：同步 `ToolGateway -> ExecRouter` 统一远端能力与 `GetApprovedConfig` / `ObserveConfigEvents` 契约；
- [docs/rfcs/0001-agent-os-proc-kernel.md](0001-agent-os-proc-kernel.md) – [docs/rfcs/0008-memory-mesh-mobile-and-extensibility.md](0008-memory-mesh-mobile-and-extensibility.md)：在受影响的模块路径处补注由 RFC-0011 演进取代的交叉引用。
