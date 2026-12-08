# RFC-0003：`octoii-term` 独立开源 Crate 详细协议规格

> 当前终端 Holder 由独立 `octoii-daemon` 启动。终端宿主控制器与协议边界见 [RFC-0011](0011-non-ui-architecture-overhaul.md)。

- **状态**：Proposed（面向 Slice 1 实施基线；独立开源 MIT OR Apache-2.0）
- **日期**：2026-12-04
- **协议基线**：`octoii-term/v1`（零历史包袱，全套初始化 `v1` 基线）

---

## 1. 定位与边界红线

`octoii-term` 是面向所有终端程序、Shell 与 CLI/TUI Agent 的**跨平台持久 PTY 运行时与终端协议引擎**。它既是 Octoii `ProcKernel` 中 `Pty` 驱动的底层底座，也独立发布到 crates.io 供社区自由复用。

### 架构红线
1. **100% 产品无关**：严禁依赖 `octoii-core`、`siphon*`、`octara*`、`octoii-harness*` 或任何 LLM / MCP / 同步概念。
2. **哑 Holder + 智引擎分离**：将「极简受鉴权进程持有器（`octoii-term-holder`）」与「VT 解析 / 多端分发 / 策略控制库（Engine）」物理拆成两个进程边界。
3. **绝不猜屏**：进程状态严格来自标准 OSC 协议或显式进程退出码，绝不用正则启发式猜测终端画面内容。
4. **诚实分层承诺**：严格区分 **① 子进程存活**、**② 字节流连续**、**③ VT 画面连续** 三层保证，超环或强制退清时诚实返回 `Gap`，绝不虚标“任意场景 0 丢失”。

---

## 2. 双层进程架构：受鉴权哑 Holder + 智 VT 引擎

```text
┌───────────────────────────────────────────────────────────────────────────┐
│ 上层调用方（octoii-daemon / 外部 CLI / 任意嵌入应用）                        │
│   └─ octoii-term 库（权威 VT 状态机 · OSC 解析 · 唯一输入仲裁 · draft_wait） │
└───────────────────────────────┬───────────────────────────────────────────┘
                                │ 本机 UDS / Named Pipe + 独立能力令牌握手 · octoii-term/holder/v1
                                ▼
┌───────────────────────────────────────────────────────────────────────────┐
│ octoii-term-holder（独立哑常驻进程 · 极小、支持单接管者热升级）              │
│   只做 5 件事：spawn(含原子 pre_exec) · pump(+1 MiB 尾环) · resize · signal · reap │
│   不解析 VT · 不解析 OSC · 不含任何业务逻辑                                  │
└───────┬────────────────────────┬────────────────────────┬─────────────────┘
        ▼                        ▼                        ▼
   [PTY #1: pi]            [PTY #2: nvim]          [PTY #3: cargo watch]
```

### 2.1 `octoii-term-holder` 核心设计与安全边界

- **单控源拓扑与宿主凭据托管**：
  - `octoii-term-holder` **仅接受单一活跃控制连接**（即宿主 `octoii-daemon` / 唯一控制引擎），不向外部 Viewer 或程序化客户端开放直连；所有 `Observer` / `Controller` / `Injector` 均经上层控制引擎接入并过 `Gate`，彻底消除多角色 holder 令牌与双边状态分裂。
  - **初次交付、宿主托管与重启认领**：holder 启动时生成高熵 `HolderAuthToken` 经受控初始化通道交给启动它的 daemon，并由 daemon 存入**宿主安全存储**（macOS Keychain / Linux Secret Service / 宿主私有凭据托管，绝不注入受管子进程环境）；daemon 崩溃重启后从宿主安全存储取回凭据完成重连认领；未通过令牌握手的同用户连接立即拒绝。macOS / Linux 使用 `0600` UDS，Windows 使用仅当前用户 SID 可访问的本地 Named Pipe。同时诚实界定 OS 边界：未沙盒化的同 UID 本地进程本身与宿主同权，强隔离场景须叠加 `octoii-sandbox` 阻断子进程访问 holder socket 路径。
  - **唯一单调 `control_epoch` 与写入点最终裁决**：每次经认证的控制端接管（含重启认领），holder 推进唯一单调 **`control_epoch: u64`** 并立即围栏踢出旧控制连接；所有发往 holder 的 stdin 写入帧均携带 `(control_epoch, owner_epoch)`，**holder 在实际 `write(pty_fd)` 的瞬间原子校验两个代次**，并在接管、换主或取消通知到达时立即丢弃排队/背压中的未写字节，彻底闭合“Engine 仲裁与 holder 实际写入”之间的分裂窗口。
- **独立写入线程与有界背压**：每个受管 PTY 拥有独立 stdin 写入通道；子进程卡死不读 stdin 时只阻塞它自己；发往上层引擎的帧队列设 `8 MiB` 有界背压上限（注意：暂停读取会让高速输出的子进程在内核 PTY 缓冲区满时反压阻塞）。
- **三层诚实恢复承诺**：
  1. **子进程存活**：上层 daemon 重启或崩溃期间，只要 `octoii-term-holder` 存活，受管子进程 PID 与运行态保持存活；**若 holder 自身崩溃，上层必须独立识别并记录 `Lost` / `Unknown`**。
  2. **字节流连续**：holder 为每个终端维护单调 `raw_offset: u64` 与最近 **`1 MiB` 原始字节尾环**；daemon 重连时，若断连期间总输出未超过尾环上限，可无损补齐字节；若超出尾环上限，**显式返回 `ReplayGap { missed_from, resumed_at }`**，绝不假装连续。此外，macOS 的 `release_pty_exit` 在强制退出时本质上通过 `tcflush(TCOFLUSH)` **显式丢弃未排空输出**以防 XNU 死锁，此时尾部输出不保证完整。
  3. **VT 画面连续**：仅有可见单元格与偏移量不足以重建处于转义序列中间态的 VT；画面连续恢复必须以**完整 VT 解析器 checkpoint + 连续字节区间**为准，一旦出现 `ReplayGap` 或解析器状态缺失，返回 `ScreenGap` 并仅在权威引擎仍保有完整状态时提供重新快照。
- **协议兼容原位认领与单接管者热升级（Draining 模式）**：
  - 每个 holder 实例带唯一单调 **`holder_gen: u64`** 与版本化 socket 路径；
  - **协议兼容优先原位认领**：`octoii-term/holder/v1` 冻结极简核心原语（`spawn / write / resize / signal / replay / drain / health`），只要握手时的 `holder_protocol_version` 兼容，上层 daemon 升级或重启**直接凭 `HolderAuthToken` 原位重连老 holder 认领，不触发 `Draining`**；
  - **停稳快照**。holder v2 在输出、重放和退出边界携带可采集状态，手动采集走鉴权后的 `CheckScreen`。一旦候选生命周期观测到 ECHO-off 或收到普通输入，后续采集关闭。Unix ECHO 采样无法看到完全发生在两次采样之间的切换。v1 持有器按既有的协议不兼容流程退场。
  - 默认关闭 Session 快照同步。`octoii proc spawn --kind agent --sync-snapshot` 供宿主显式选择可信输出的非交互启动。此启动不注入 Proc bearer，也不携带额外 Proc 权限或初始输入。`proc read <proc> --capture` 请求手动采集，`proc read <proc> --snapshots` 读取已提交的快照。可见屏超过 16 KiB 或无法确认采集资格时不写入。Windows 当前在无法验证 ECHO 时关闭快照采集及程序化注入。
  - 仅在需要升级不兼容协议大版本或显式替换 holder 实例时，通过唯一锁文件选举**单一接管者（Single Takeover Coordinator）**，避免并发拉起双新 holder；旧 holder 收到 `EnterDrain` 后拒绝新 `spawn`，保持旧 socket 稳定路由直至其托管终端全部退出后自动销毁清理。
- **自带零存在感保活、单二进制多入口与轻量自检**：
  - **脱离子树与防僵尸 socket**：holder 启动时自带脱离逻辑（`setsid()` + 重定向 stdio 至 `/dev/null` + 忽略 `SIGHUP`/`SIGPIPE`），确保上层 daemon 崩溃或重启不连坐 holder（不依赖外部 `launchd`/`systemd` 对 holder 做无脑 `KeepAlive`；Linux `systemd --user` 托管上层 daemon 时须配 `KillMode=process` 避免 cgroup 连坐）；连接探测采用 `flock` 锁文件 + `connect()` 实探，自动清理异常断电残留的死 socket；
  - **空载静默退场**：当托管 PTY 归零且无活跃控制连接超过可配置宽限期（默认 `60s`）时，holder 自动优雅退出并清理 socket，空载零内存占用，下次 `spawn` 由 `connect_or_spawn_holder` 毫秒级透明拉起；
  - **单二进制多入口**：`octoii-term` 既独立交付 `octoii-term-holder` 可执行文件，也导出库入口 **`run_holder_main(...)`**，支持宿主（如 `octoii-daemon __term-holder`）通过 `current_exe()` 单二进制内嵌拉起，彻底消除打包签名、权限组与外部二进制路径/版本漂移；
  - **只读健康自检**：提供轻量 `Health / Stats` 帧（当前托管 PTY 数、各 PTY 尾环水位、`control_epoch`、`holder_gen`、运行时长），供上层 `doctor` 与诊断视图零侵入观测。
- **Unix 内核防护、原子 `pre_exec` 与诚实进程组终止边界**：
  - **安全 PTY 开盘**：macOS 用 `TIOCPTYGNAME` + `O_NOCTTY | O_CLOEXEC | O_NOFOLLOW`，Linux 用 `TIOCGPTPEER`，杜绝 `ptsname` 竞争与符号链接攻击。
  - **fork 后全量 `CLOEXEC` 清理**：macOS 经 `PROC_PIDLISTFDS`、Linux 经 `SYS_close_range(3, u32::MAX, CLOSE_RANGE_CLOEXEC)` 清理父进程继承 FD（含 holder 控制密钥与 UDS）。
  - **原子 `pre_exec` 隔离序列**：当上层请求 OS 沙盒（如 `octoii-sandbox` Seatbelt / Landlock / Seccomp / `PathPolicy`）时，必须在最终 `fork/exec` 的**同一 `pre_exec` 原子序列内**完成，绝不拆到两个进程边界——**PTY 进程**按顺序执行 **`verified cwd FD (fchdir) → setsid / 控制终端绑定 → isolation.apply()`**；**非 PTY 批命令**（在 `octoii-sandbox` / `octoii/exec/v1` 中）按顺序执行 **`verified cwd FD (fchdir) → setpgid → isolation.apply()`**。
  - **XNU 退出防死锁（`release_pty_exit`）**：循环 `tcflush(TCOFLUSH)` 直至 `waitid(WNOHANG)` 可观测退出。
  - **PID 复用防误杀与诚实进程组终止边界**：记录 `ProcessIdentity { pid, start_time, pgid }` 核验进程快照；对失去亲子关系的非子进程组孤儿清理，Linux 遵循 `pidfd` 能力，**macOS 保留 `Unsupported` 诚实边界**（绝不仅凭 PID 快照强杀非子进程组）。需诚实面对 Unix 进程组语义：`nohup` 本身不改变 PGID，而交互式 shell 的前台作业可能另立 PGID——因此 `kill` 明确负责终止受管启动进程组（及经核验的当前受管前台进程组），**在延迟升级为 `SIGKILL` 前必须重新持有安全的 `ProcessIdentity` 核验依据**，若无法证明所有脱离后代均已停止，向调用方返回明确的未完全确认回执。

### 2.2 Windows 持有器契约

- **进程与终端**：通过 ConPTY 创建、调整并关闭伪控制台。启动时以受限继承句柄和 `STARTUPINFOEX` 绑定控制台，先将挂起的子进程加入 Job Object 再恢复执行。用 `GetProcessTimes` 的创建时间和已持有的进程句柄核验 `ProcessIdentity`；终止回执须区分已确认的 Job 退出与无法确认的后代。ConPTY 读写与收尾各有独立调度，输出堵塞仍须可取消和回收。
- **本机控制通道**：使用拒绝远端连接的版本化 Named Pipe，显式 DACL 仅授权当前用户 SID，且每次认领均校验 `HolderAuthToken`。令牌经私有引导管道交付，由宿主安全存储保管。与 Unix 共用协议版本、控制代次、写入点围栏、尾环和 `Draining` 语义。
- **保活与清理**：用 `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` 脱离父控制台并重定向标准句柄。`CREATE_NO_WINDOW` 可用于未采用 `DETACHED_PROCESS` 的无窗口启动，Windows 会忽略同时设置的 `CREATE_NO_WINDOW`。部署时父进程 Job 必须允许 holder 独立存活。协调锁保护版本分配，以实际 Named Pipe 连接判断活性，空载退场释放句柄。无可靠回显信息时，程序化输入按秘密态边界拒绝。 [Windows 进程启动标志](https://learn.microsoft.com/en-us/windows/desktop/ProcThread/process-creation-flags) · [ConPTY 会话](https://learn.microsoft.com/en-us/windows/console/creating-a-pseudoconsole-session) · [Named Pipe 访问控制](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)

---

## 3. 权威 VT 状态机与原生 OSC 协议族

### 3.1 唯一权威响应器与 Headless 启动零卡死
- **唯一权威解析与响应器**：一个终端在任何时刻**仅由单一权威 VT 引擎实例**负责解析并应答终端查询（`DA1/DA2`、`DSR`、`OSC 10/11/12`、`CSI 16t`）；外部 Viewer（如 Ghostty 或 Octara 窗格）以只渲染方式接入，**绝不与权威引擎重复应答终端查询**，避免双份响应污染子进程 stdin。
- 无 Viewer 后台启动时，权威引擎按默认 `PtySize` 与 `DisplayMetrics` 毫秒级自动应答，杜绝现代 TUI 启动卡死。

### 3.2 原生 OSC 协议解析与安全边界

| 协议 | 解析内容 | 对外事件与安全约束 |
| --- | --- | --- |
| **OSC 7501**（Program Status） | `working` / `blocked` / `idle` / `done` / `error` / `clear` + 简短文本 | 发出 `TermEvent::StatusChanged(ProgramStatus)`；Unix 检测到前台进程回到交互式 root shell 时自动清零 |
| **OSC 7577**（Program Resume） | 程序自报的恢复命令行与工作目录 | 记录在 `TermMeta::resume_hint`；**严格视为不可信提示（Untrusted Hint）**——绝不自动执行其声明的命令行，任何基于此的恢复均须经上层宿主白名单或用户显式确认 |
| **OSC 7** | 当前工作目录 URI | 更新 `TermMeta::cwd_hint` 并发出 `TermEvent::CwdChanged`（仅展示提示，不替代宿主注册表） |
| **OSC 0 / 2** | 窗口 / 图标标题 | 更新 `TermMeta::title` 并发出 `TermEvent::TitleChanged` |
| **OSC 52**（剪贴板） | 剪贴板读写请求 | **默认拦截并从原始字节流剥离**：不仅在权威 VT 内部拦截，**转发给任何外部 Viewer 的实时原始字节流也必须过滤/剥离未授权的 OSC 52 序列**，防止后台程序借外部终端（如 Ghostty）静默窃取或篡改系统剪贴板 |

### 3.3 `VtBackend` 与 `ghostty-vt`

- **共享安全与恢复语义**：`VtBackend` 提供 VT 处理、显示快照、增量渲染与输入编码接缝。Ground 边界、过滤后 `stream_offset`、OSC 52 屏蔽和 OSC 7501/7577 应用协议由后端之外的共享路径负责。使用 `memchr` 扫描控制序列边界，普通字节区间借用传入切片并成批送入后端。未授权 OSC 52 在进入解析器及外部 Viewer 前移除。Checkpoint 绑定后端及其格式，恢复时校验连续性。
- **默认纯 Rust，产品启用 Ghostty**：独立 crate 默认使用纯 Rust 后端。可选 `ghostty-vt` feature 启用 Rust 封装 `0.9.0+ghostty-vt.1.0.1`，Octoii 产品宿主自 WP1.3 起启用它。Rust 封装为 Apache-2.0，底层 `libghostty-vt` 为 MIT。Apple 平台可使用官方预编译 XCFramework，Windows GNU 可使用官方静态库，Linux 的封装构建须准备匹配的 Zig 工具链。两种后端共用与平台无关的 VT 接缝。 [Rust 封装](https://docs.rs/ghostty-vt/0.9.0%2Bghostty-vt.1.0.1/ghostty_vt/) · [原生库构建与分发](https://docs.rs/crate/ghostty-vt-sys/0.9.0%2Bghostty-vt.1.0.1)
- **复用原生能力**：用 `Terminal` 成批解析 VT，并由其处理 Mode 2027 Unicode Grapheme、宽字符、调整尺寸重排、历史页、Alternate Screen 和 Mode 2026 同步输出。用 `RenderState`、`RowIterator`、`CellIterator` 取得原生脏行和单元格，为 Stage 1/2 画面更新以及 Slice 4 Octara Metal 的借用读取提供数据。用 `KeyEncoder` 和 `MouseEncoder` 支持当前终端模式及 Kitty 键盘协议，用 `Formatter` 生成纯文本读屏与 Ground-State ANSI 快照。 [libghostty-vt API](https://lib.ghostty.org/vt/topics.html) · [渲染状态](https://lib.ghostty.org/vt/group__render.html)

### 3.4 默认 Rust 后端的生产设计

1. **页式单元格和样式**：活动网格与滚动历史共用 `PageList` 的连续页，每个对齐的 8 字节单元格用 `u16 style_id` 引用页内去重样式表。Framer 直接驱动网格，连续可打印文本批量写入单元格，CSI 更新光标、样式与布局。样式缓存绑定当前页，历史达到上限后按整页回收。
2. **增量 `RenderState`**：按脏行同步可见投影。DEC Mode 2026 期间收集变更，结束后一次发布；出错或跨越资源预算时明确报告投影失效。
3. **坐标与锚点**：用独立的 `Active`、`Viewport`、`Screen` 坐标表达当前网格、可视窗口与完整屏幕。`Pin` 绑定稳定页与逻辑位置，滚动时随内容移动，源页回收时显式失效。
4. **解析与过滤**：用编译期状态转移表处理控制边界；连续的普通可打印区间走借用切片与批处理快路径，按平台使用 `memchr` 的加速。跨帧保留 UTF-8 和控制序列状态，OSC 52 严格过滤，OSC 7501/7577 仅生成产品无关的元数据。
5. **统一导出与输入模式**：`Formatter` 共享逻辑行去换行、纯文本和 ANSI 快照导出的基础逻辑。压缩的 `Modes` 保存输入编码所需状态，由 `KeyEncoder`、`MouseEncoder` 消费。

---

## 4. 多客户端接入：四权分离 + 原子写入校验 + 三层增量接入调度

### 4.1 四种独立能力与单所有权裁决

明确拆分四种独立能力，并严格区分**授权角色（`Observer` / `Controller` / `Injector` / `Kill`）**与**时序代次（`attachment_gen` / `owner_epoch`）**：
1. **`Observer`（只读观察）**：仅接收画面与事件流，**永不触发 PTY resize、永不写 stdin、永不能自行升级为 `Controller`**。
2. **`Controller`（人类独占交互所有权）**：可发送人类键盘/鼠标输入并决定 PTY `(cols, rows)`。每次 `attach` 分配单调 **`attachment_gen: u64`**；每次所有权切换递增单调 **`owner_epoch: u64`**。
   - 切换所有权（`set_owner`）须由上层调用方显式授权（向更高权限 `Proc` 接管 PTY 须重新过 `Gate`）；原 `Controller` 自动平滑降级为 `Observer`（绝不断连）；
   - **`detach(viewer_id, attachment_gen)` 硬语义**：必须匹配当前连接代次 `attachment_gen`（防止同一 `ViewerId` 断线重连后，旧连接迟到的 `detach` 误踢新连接）；脱离**绝不杀进程**；若当前 `Controller` 脱离，Owner 静默归为 `None`（保持原尺寸后台运行），绝不自动抢交给被动 `Observer`。
3. **`Injector`（程序化投递，如 `proc.send`）**：独立于人类 `Controller`，必须携带经上层 `Gate` 授权的 `InjectorPrincipal`，走 `draft_wait` 礼让机制，不改变 PTY 尺寸。
4. **`Kill`（生命周期终止）**：独立控制权，与观察/输入解耦。

### 4.2 三层独立调度接入（首屏安全边界，历史不卡流）

1. **Stage 1 · Ground-State 首屏状态快照（同步立即返回）**：仅在权威 VT 解析器处于 **Ground State（绝不落在多字节字符或转义/控制序列中途）** 时生成首屏快照，返回完整可见单元格、光标、尺寸、alt screen、键盘/鼠标模式、过滤后对齐的 `stream_offset: u64` 与 `attachment_gen`（外部 Viewer 亦可直接消费已解析的画面变更帧）。
2. **Stage 2 · 实时渲染流（从 `stream_offset` 无缝续接）**：下发已解析的画面变更帧，或在安全边界对齐的**经策略过滤字节流**（过滤剥离未授权 OSC 52，并显式抑制外部 Viewer 对 `DA/DSR/OSC` 终端查询的重复应答；按过滤后源区间精确维护 `stream_offset`）；慢客户端落伍超出内存缓冲时明确下发 `AttachFrame::ResyncRequired`，客户端重拉 Stage 1 对齐，绝不静默花屏。
3. **Stage 3 · 后台 Scrollback 分页补齐**：通过 `fetch_scrollback(before_line, limit)` 按需反向补齐有界滚动历史，每个 Viewer 独立保有本地滚动位置与文本选区。

---

## 5. 单一输入仲裁队列、`draft_wait` 诚实边界与安全读屏

### 5.1 写入 PTY 瞬间的原子校验
- 每个终端由**单一串行输入队列**仲裁全部写入（人类 `send_keys`、程序 `Injector::send`、括号粘贴与延迟 `Enter`）。
- **最终写入点原子校验**：所有按键与分步投递（包括粘贴文本后等待 `paste_gap_ms` 再发的 `Enter`，以及从 `draft_wait` 唤醒后的投递）在 Engine 排队校验之外，**由 `octoii-term-holder` 在真正执行 `write(pty_fd)` 的那一刻再次校验 `(control_epoch, owner_epoch)`** 与目标进程存活态。
- **即刻取消条件**：一旦发生 **控制端接管**、**Owner 切换**、**终端进入密码/秘密输入态（如 echo off / `SecretSurface`）**、或 **目标进程退出**，Engine 与 holder 写通道中尚未写出的剩余按键与延迟 `Enter` **立即取消并向调用方返回确定状态（`Cancelled(Reason)`）**，彻底杜绝背压期间或粘贴后换主导致的误提交。

### 5.2 `draft_wait` 礼让的诚实语义
- 任意 TUI 并没有通用的“草稿已彻底清空”底层信号；因此 `draft_wait` 基于 `Controller` 最近交互击键活动窗口与显式提交键作尽力而为礼让；
- 若在 `draft_wait_timeout`（默认 60s，可配置）内人类仍处于活跃输入状态，**绝不强行硬插**，而是按策略明确返回 **`SendOutcome::PendingTimeout` 或 `SendOutcome::Cancelled`**，由上层决定提示或稍后重试。

### 5.3 结构化读屏（`read_screen`）
```rust
pub struct ScreenSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub alt_screen: bool,
    pub raw_offset: u64,
    pub visible_text: String,       // 剥离控制序列、去除行尾空白的干净纯文本可见屏
    pub history_tail: Option<String>,
    pub incomplete_reason: Option<IncompleteReason>, // AltScreen | ReplayGap | ScreenGap | Busy
}
```
- **安全读屏约束**：程序处于 `working`/`blocked`/`error` 或 alt screen 时只读内存可见屏，绝不发翻页键偷读历史。

---

## 6. 核心公共 Rust API 概览（`octoii-term` Crate）

```rust
/// 导出给独立 `octoii-term-holder` 二进制或宿主内嵌子命令（如 `octoii-daemon __term-holder`）共用的 holder 入口
pub fn run_holder_main(config: HolderLaunchConfig) -> Result<(), TermError>;

/// 选择权威 VT 后端，跟随宿主构建配置。
pub enum VtBackendKind { Rust, Ghostty }

pub struct TermManager { /* 持有 holder 能力密钥 + 管理所有权威 TermState */ }

impl TermManager {
    /// 启动或重连受能力令牌保护的 holder（协议兼容优先原位认领；需替换时走单接管者热升级）
    pub async fn connect_or_spawn_holder(
        socket: PathBuf,
        auth_token: HolderAuthToken,
    ) -> Result<Self, TermError>;

    pub async fn spawn(&self, spec: TermSpawnSpec) -> Result<TermId, TermError>;
    pub async fn list(&self) -> Vec<TermSummary>;
    pub async fn get(&self, id: TermId) -> Option<TermHandle>;
    pub async fn holder_stats(&self) -> Result<HolderStats, TermError>;
}

impl TermHandle {
    pub async fn attach(&self, viewer: ViewerId, role: ViewerRole)
        -> Result<TerminalAttachment, TermError>;
    /// 必须携带 attachment_gen，防止旧连接迟到 detach 误踢重连后的新连接
    pub async fn detach(&self, viewer: ViewerId, attachment_gen: u64)
        -> Result<(), TermError>;
    /// 显式授权转移控制所有权，返回递增后的新 owner_epoch
    pub async fn set_owner(&self, viewer: ViewerId, attachment_gen: u64)
        -> Result<u64, TermError>;
    pub async fn resize(
        &self,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        size: PtySize,
    ) -> Result<(), TermError>;

    /// 人类 Controller 按键写入（写入瞬间原子校验 attachment_gen + owner_epoch）
    pub async fn send_keys(
        &self,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        keys: &[KeyInput],
    ) -> Result<SendOutcome, TermError>;

    /// 程序化 Injector 投递（独立于 Controller，走 draft_wait 礼让与秘密态取消）
    pub async fn send_injected(
        &self,
        injector: InjectorPrincipal,
        text: &str,
        mode: DeliveryMode,
    ) -> Result<SendOutcome, TermError>;

    pub async fn interrupt(&self, caller: ControlPrincipal) -> Result<(), TermError>;
    pub async fn kill(&self, caller: ControlPrincipal, grace: Duration) -> Result<(), TermError>;

    pub async fn read_screen(&self, history_lines: usize) -> Result<ScreenSnapshot, TermError>;
    pub async fn fetch_scrollback(&self, before_line: u64, limit: usize)
        -> Result<ScrollbackPage, TermError>;
    pub fn subscribe_events(&self) -> TermEventStream;
}
```

---

## 7. 验证与验收标准

1. **真实双进程认领与写入点裁决验收（Slice 1 必过）**：将以下四项合并在同一真实双进程（daemon + holder）测试中验通——
   - 同 OS UID 下未持令牌连接 `octoii-term-holder` UDS 立即被拒；
   - 杀掉 daemon 后，新 daemon 仅凭宿主安全存储托管的 `HolderAuthToken` 成功认领活着的 holder（推进 `control_epoch`）；
   - 旧 daemon 连接的滞留写请求被 holder 立即拒绝；
   - PTY 背压期间触发 `Controller` 换主，holder 在写入点撤销原 `Controller` 尚未写出的剩余字节与延迟 `Enter`。
2. **跨帧控制序列中途 `attach` 验收（Slice 1 必过）**：在子进程持续输出跨帧转义/多字节序列与未授权 OSC 52 的中途发起外部 `attach`，验证 Stage 1 快照对齐 Ground State、无半截控制序列花屏、OSC 52 被过滤且外部 Viewer 不重复应答终端查询。
3. **分层故障恢复测试**：
   - **杀 Daemon 保留 Holder**：正常尾环范围内重启重连，验证子进程 PID 不变、字节连续补齐、VT 状态完好；
   - **超 1 MiB 尾环输出**：验证显式上报 `ReplayGap` / `ScreenGap`，绝不静默伪造连续；
   - **杀 Holder 本身**：验证上层独立识别并记录 `Lost`/`Unknown`；
   - **macOS `release_pty_exit` 强退**：验证不卡死且遵循尾部输出丢弃的诚实契约。
4. **热升级单接管者 Draining 测试**：并发启动两个新引擎尝试热升级，验证仅单一接管者拉起新 holder，旧 holder 拒绝新 `spawn` 且保持旧 socket 路由直到旧终端全部退出后自动清理。
5. **重连迟到 `detach`、秘密输入取消与 `draft_wait` 超时**：同一 `ViewerId` 重连取得新 `attachment_gen = 2` 后旧连接迟到发送 `detach(gen = 1)` 不影响新连接；进入无回显秘密输入态立即取消待决注入；人类持续输入超过超时时间返回 `PendingTimeout` 且不交错字符；验证 OSC 7577 绝不自动执行任意命令。
6. **跨平台基线与零闭源依赖**：Slice 1 通过 macOS (Apple Silicon) 与 Linux (x86_64/aarch64) 双进程和故障恢复测试，验证无 Siphon、Octara 或 Octoii 闭源依赖。Windows 收敛门禁包含默认后端与 `ghostty-vt` 的 `x86_64-pc-windows-gnu` 或 MSVC 交叉编译，以及真实 ConPTY、Job Object、Named Pipe ACL、认领、背压取消和崩溃恢复的 Windows 原生运行。交叉编译与原生运行分别记录。
7. **双 VT 后端门禁**：以 Ghostty 为差分参考验证共享语义，覆盖 Ground 快照、分片 UTF-8/CSI/OSC、OSC 52、查询唯一应答、滚动历史和 checkpoint 恢复。记录扩展模式、宽字素和重排的差异与支持边界。用相同输入、尺寸和候选构建分别实测 **100 MB 刷屏吞吐**、**高刷 TUI 脏行合批率**以及 **20 个终端中一个持续满速刷屏时其余 19 个的击键往返 p99**。三项结果均记录平台、构建配置与样本量。默认 Rust 后端、Ghostty 接入与对拍基准完成后再继续 WP1.3/WP1.4。
