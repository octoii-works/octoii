# RFC-0002：Octoii Agent OS 微内核规范（Microkernel Specification）

- **状态**：Approved（微内核定稿规范）
- **前置规范**：[RFC-0000：基础公开协议栈规范](0000-open-terminal-protocols.md) · [RFC-0001：自定义开放终端语义与签名消息协议](0001-terminal-semantics-and-message-protocol.md)
- **定位**：定义 Octoii Agent OS 最小不可再分的 **微内核（Microkernel）**——对象模型、安全与隔离边界、核心操作原语与 Durable 恢复契约。
- **边界声明**：本规范**不包含**任何具体终端渲染库、GUI 壳、大模型/外部 CLI 品牌、Git/VCS 逻辑、MCP/Tool 协议、工具聚合引擎或业务外设；上述全部属于用户态服务与客户端层，在后续 RFC 中独立定义。

---

## 0. 微内核设计宪法

### 0.1 L4 准入原则
> **一个概念只有在“搬出内核就无法保证身份不可伪造、物理隔离、进程保活或状态持久”时，才允许进入微内核；其余一切必须留在用户态（系统服务、CLI 或外部进程）。**

### 0.2 六条硬不变量
1. **零品牌与第三方库命名**：内核规范、模块目录与公开 API 绝不出现任何模型提供商、外部 CLI 或第三方终端库名称（终端抽象统一命名为 `TerminalEngine` / `TerminalPane` / `TerminalView` / `TerminalPool`，具体实现库仅作为可替换细节封装在内部适配层之后）。
2. **零 UI 耦合**：内核不知晓窗口、分屏、标签页、主题、富文本或端侧几何布局。
3. **零业务与 VCS 协议耦合**：内核不认识 Git/Worktree、Tool Schema、MCP 协议、LLM 接口或脚本虚拟机；内核只提供目录挂载沙箱、受控隔离执行、开放终端协议与凭证代注机制。
4. **密钥零出界**：身份私钥、主机凭证与用户 Secret 永远留在内核 Vault（OS Keychain），严禁暴露给调用方进程内存或明文日志，并对输出执行防密钥回显过滤。
5. **权限单调不放大**：整条委派链（`Owner → 成员/访客/桥接器 → Proc → 子 Proc`）中，任何下游的 `Capability`、`FsScope`、`Scope` 与 `Budget` 只能等于或严格窄于上游；静态越权由内核 O(1) 同步拒绝（`EPERM`），绝不依赖用户态自觉。
6. **逻辑微内核、单二进制部署**：内置用户态服务（调度、工具路由、Home 同步、逻辑布局等）在代码与模块边界上只能经内核原语与微内核交互，但可编译进单一 `octoii-daemon` 二进制运行以消除多守护进程运维复杂度；独立沙箱子进程（Agent、terminal holder、外设）按需物理隔离运行。

---

## 1. 三个不可再分的内核对象（Kernel Objects）

整个微内核仅存在 **3 个一等对象**。删去任意一个，Agent OS 不成立；增加第四个核心对象，则必定可归约至这三者之一。

```text
Node (机器节点 · E2EE/SSH 传输 · Vault 凭证代注 · 跨节点同步)
 └── Session (持久化上下文容器 · FsScope 多目录挂载 · 加密事件日志 · 投递队列)
      └── Proc (唯一活体执行对象 · Pty|Pipe · FsScope 沙箱 · 开放终端协议)
```

### 1.1 `Node`（机器节点）
- **身份与主人**：`NodeId`（由本地 Ed25519 公钥派生）唯一标识一台物理机或容器，默认绑定首次启动自动生成的本地主机主人 **`owner: ActorId`**（Ed25519 公钥身份，全程 Zero-Account、单人开箱零配置；支持导出加密离线恢复短语，或由已配对自有设备背书授权新机并吊销丢失设备的 `NodeId`）。
- **多传输接入与流控（同一套上层协议）**：
  - **连接握手能力协商**：任意传输建连时必须交换 `protocol_version` 与 `features[]` 能力位图，保证跨版本客户端与 daemon 平滑兼容；
  - **本地直连**：默认仅监听 **Unix Socket**（零网络暴露面），Linux 支持 `systemd` socket activation 按需唤醒；
  - **基于 `octoii-tunnel` 的纯用户态多路径跨网传输（与任意 VPN 和平共存）**：绝不抢占 OS VPN/TUN 槽位（兼容 iOS 单 VPN 槽位与 Surge/Clash/Shadowrocket/企业 VPN），原生 TLS 1.3 优先协商后量子混合密钥交换 **`X25519MLKEM768`**，32 字节 Ed25519 `NodeId` 与 `octoii-tunnel::PeerId` 按位等价：
    - **三层自适应路径调度（`PathScheduler` + `watch_path()` 实时 `Via/RTT` 遥测）**：**`Direct`**（mDNS 物理局域网直连 <1ms 绕过 Fake-IP `198.18.0.0/15`，并自动识别已有 Tailscale/WireGuard 等 Overlay 虚拟网卡 IP 作零跳直连）→ **`ICE`**（内置 `octoii-tunnel/ice/v1` QUIC 原生信令 NAT 穿透）→ **`Relay`**（`octoii-relay` 纯盲化中继，支持 WebSocket/HTTPS TCP 443 回落并遵循系统代理，封死 UDP 仍稳连，支持自托管或边缘部署）；监听 OS 路由与 `utun` 网卡变动，结合 QUIC 路径迁移实现 Wi-Fi ↔ 5G 与开关 VPN 零断连；
    - **单端点多 ALPN 复用（`Router`）**：单一 `Tunnel` 复用 **`octoii/v1`**（唯一主会话连接，采用长度前缀标准 **CBOR（RFC 8949）** 线编码以原生支持零转义二进制字节串与向前字段演进：在**同一条 QUIC 连接**内按流优先级复用内核控制 RPC、事件流、PTY 字节流与按需 `Artifact` 传输，避免跨连接丢失流优先级调度）、**`octoii/sync/v1`**（后台独立同步通道）、**`octoii-tunnel/tcp/v1`**（命名白名单转发）、可选 `h3`（预览）及内置 `octoii-tunnel/ice/v1`；
    - **连接级准入与微秒吊销**：`AdmissionPolicy`（对接 `Capability Grant` / `E2eeAuthorizer`）在 QUIC 握手完成即刻拦截未授权 Peer（绝不分配业务流或 ICE 状态）；吊销设备时直接调 `Tunnel::disconnect(peer)` 瞬间撕毁全部活跃会话与 ICE 通道；
  - **QUIC 原生流优先级、视口优先与自适应流压缩**：直接映射 `octoii-tunnel` 三档流优先级——**`Urgent(1)`**（`keys` / `Ctrl-C` / `stop` / `ask` / `events` / ICE 信令）> **`Interactive(0)`**（PTY 字节流）> **`Bulk(-1)`**（`Artifact` 传输 / 历史分页 / `node.sync`），高吞吐刷屏永不阻塞 `Ctrl-C`；
    - **Viewport-First 检查点**：附着或重同步时首帧（< 8 KiB，走 `Interactive(0)`）仅下发当前可见视口（Viewport）与必需 VT 模式位（颜色/光标/Alt-Screen/`Mode 2004`），20ms 级秒出画面，历史 scrollback 按需走 `Bulk(-1)` 懒分页；
    - **原子合批 + 8ms 微节流 + 自适应流压缩**：`DEC Mode 2026` 下按 `BSU..ESU` 原子合批（32ms 防卡死超时），非 `Mode 2026` 高速刷屏做 **8ms（120Hz）微合批**；小包（< 256B 按键回显/光标移动）绝不压缩保零延迟，大块（≥ 512B 日志/检查点/历史分页）启用轻量自适应流压缩；慢端缓冲超阈值时丢弃陈旧中间帧，直接下发 `Resync` + 权威视口检查点；
    - **0-RTT 极速恢复与 QUIC Datagram 通道**：重连时仅对只读检查点/`watch` 与带 `idempotency_key` 的幂等写启用 QUIC 0-RTT；复用 `octoii/v1` 原生无队头阻塞 **`QUIC Datagram`**（`send_datagram`），为未来超低延迟实时语音（Opus 20ms 音频帧）天然预留零额外媒体服务器通道；
  - **服务器零配对直连**：支持 **`ssh://` 隧道转发远端 UDS**（复用系统 SSH 配置与密钥；远端已安装但未启动时自动按需唤醒 `systemd --user` 或 `octoii daemon ensure`，未安装仅给出提示，绝不静默下载执行）。
- **Vault**：托管本机与用户密钥材料，管理权（写入/删除/列举）严格锁死在 **`ADMIN`（`Owner`）**；普通成员、访客与子进程永远不可读取或修改 Vault，仅在获授权的 `Session` 内通过两处内核边界受控消费：① **`vault.proxy`**（内核持有的本地凭证代注网络代理：强制 Secret 与目标域名绑定、**严禁跨站 `3xx` 重定向带走认证头**、**严格区分 `upstream_proxy` 出口代理与目标 Origin**——支持系统代理或显式 `http://` `CONNECT` / `socks5h://` 端到端 TLS 出网且复用 OS 原生 CA 信任库兼容企业代理，同时对目标 Origin 做 DNS 落地 IP 防内网/元数据 SSRF 校验仅显式 `allow_private` 放行本地模型、并对 SSE/分块流采用**零缓冲滑动窗口防密钥回显**）；② **`proc.spawn(secret_refs)`**（在隔离进程启动边界由内核直接注入）。
- **同步（`node.sync`）**：按 **`Session` 与纯文本命名空间划界**执行跨节点端到端加密同步（私有会话仅同步至本人设备，授权共享会话同步至对应成员设备），冲突可检测、绝不静默覆盖。
- **控制面保命与三级节点压力守卫（`PressureLevel`）**：
  - **控制面硬隔离**：Linux 拆分 `octoii-system.slice`（`octoii-daemon` + `terminal-holder`，设 `memory.min/low` 保护底线、高 `cpu/io.weight` 与 `oom_score_adj = -500`）与 `octoii-workloads.slice`（所有 `Proc` 共享整机安全天花板 `memory.high ≈ 85%`、`memory.max ≈ 92%`、`pids.max`，硬预留 8–15% OS/SSH/控制面余量）；macOS 保持控制面交互级 QoS、后台 `Proc` 降级 `nice`/QoS 并设 `RLIMIT_CORE = 0`；
  - **原生零轮询压力状态机**：汇聚 Linux **PSI（`/proc/pressure/{memory,cpu,io}`）**、macOS **`DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`** 与低频磁盘水位（`statvfs`），归一为 **`Normal | Elevated | Critical`** 并广播 `node.pressure`（同时附带 Top `Proc` 子树与 **Top 外部宿主机进程摘要**，一眼区分是 Agent 还是宿主机 Docker/IDE 吃满机器）；
  - **默认保命熔断（可配置为 `notify_only`）**：`Elevated` 时通知用户态服务退避低优后台触发并执行轻量 GC；`Critical` 时按资源类型精准止损——CPU/IO 过载优先**冻结**最重后台 `Proc` 保现场并发告警，内存顶破硬红线仅优先淘汰最重**非聚焦后台 `Proc`**（`ExitReason::HostPressureKilled`，绝不先杀人类正在聚焦的交互终端），磁盘红线暂停非关键落盘保 `octoii-storage` WAL 完整。

### 1.2 `Session`（持久化上下文容器）
- **身份、归属节点与生命周期**：`SessionId` 绑定唯一权威 **`home_node: NodeId`**（其 `FsScope` 路径、事件日志与 PTY 归属该节点，绝不混用跨机本地路径），生命周期**长于任意单个 `Proc`**，具备明确三态 **`Active | Archived | Deleted`**（`archive` 优雅停掉活体进程并保留 `OSC 7577` 恢复锚点与日志，重开可一键恢复；`delete` 彻底回收会话存储与孤立 `Artifact`）。
- **文件系统范围（`FsScope`）**：支持**零个、一个或多个目录挂载**（1:1 映射 Seatbelt / Landlock 沙箱规则，天然支撑多仓库联动、只读参考目录、非代码目录与用户态管理的 Worktree）：
  ```text
  FsScope {
      cwd: Path,                  // 默认工作目录（也是端侧默认展示/分组依据）
      mounts: Vec<Mount>,         // 允许访问的目录挂载表（每项绑定规范化路径与 inode 校验）
  }
  Mount {
      path: Path,
      mode: ReadOnly | ReadWrite, // 受 AccessMode 单调上限约束
  }
  ```
- **职责**：
  - 作为**权限隔离与 E2EE 同步边界**：默认仅对 `Owner` 可见，可按需向其他 `ActorId`（同事、家庭成员或外部 Bot 桥接器）签发仅限该 `Session` 的受限 `Capability Grant`，绝不泄露宿主机其他 `Session`、目录或 Vault；
  - 承载加密持久化日志（Append-only Event Log，单调递增 `u64 seq`，每条事件记录不可伪造的 `actor_id`）、**内容寻址二进制 `Artifact`（`blake3:<hash>`，事件流仅传轻量元数据指针、端侧按需延迟拉取）**与轻量不透明扩展元数据（通过单调 `rev` 与 **`expected_rev` 乐观 CAS** 更新，不依赖机器墙钟、不引入重型 CRDT）；
  - 承载跨重启保留的**持久化输入队列**（即使当前无活跃 `Proc`，消息仍可靠落盘）；
  - 关联从该 `Session` 派生的所有 `Proc` 树。

### 1.3 `Proc`（唯一活体执行对象）
全系统只有一种活体进程抽象，通过 `io: Pty | Pipe` 统一覆盖人类交互进程与机器间外设子进程：

- **精确身份与父退回收策略**：`ProcInstance = (ProcId, instance_gen)`，配合树形血缘 `spawned_by: Option<ProcId>`、嵌套深度 `depth: u8` 与显式 **`on_parent_exit: CascadeStop | Detached`**（人类创建的同级窗格默认 `Detached`；由 `Proc` 派生的子 Agent 默认 **`CascadeStop`**，父级崩溃或被停止时原子级连带清杀子树防后台空烧额度，显式 `--detach` 例外）。
- **两种 I/O 形态（共享同一沙箱、凭证代注与生命周期回收）**：
  - **`io: Pty`**：人可见可交互的持久化终端进程（内置/外部 Agent、交互 Shell、构建测试）。由独立受鉴权 terminal holder 进程保活，daemon 重启按 `(holder_gen, terminal_id)` 认领恢复；画面契约为**原始 PTY 字节流**（重连检查点 ANSI + 增量字节流 + 服务端**有界环形 scrollback 缓冲**分页，默认 10 MiB / 5 万行可配置），内核经无头 VT 状态机维护权威检查点与语义标记快照。
  - **`io: Pipe`**：机器对机器的无头管道/socketpair 子进程（如用户态托管的 Stdio MCP、浏览器外设等），不经 PTY 避免换行与控制序列污染结构化流。
- **物理挂载隔离（`FsScope` 单调衰减）**：
  - 每个 `Proc` 启动时绑定经 inode 校验的 `FsScope`；
  - 子 `Proc` 的 `mounts` 只能是父 `Proc`（或所属 `Session`）`mounts` 的**子集或子目录**，且权限只能降级（`ReadWrite → ReadOnly`）；
  - `AccessMode::ReadOnly` 时所有挂载强制降级为 `ReadOnly`；`AccessMode::Full` 允许显式放开沙箱（仍守住 Vault 密钥零出界）。
- **开放终端协议与 4 状态观测（适用于 `io: Pty`）**：
  - 生命周期态：`Starting | Running | Exited { reason: ExitReason } | Lost`，其中结构化 **`ExitReason`** 明确区分 `Code(i32) | Signal(i32) | OomKilled | HostPressureKilled | BudgetExceeded | StoppedByCaller | Lost`；
  - 运行中 4 状态：`Idle | Working { progress } | Blocked { kind: Permission | Question | Auth | ResourcePaused, summary } | Done | Error`（进程被 `proc.pause` 冻结时由内核直接投影为 `ResourcePaused`，无需进程自报）；
  - **OS × OSC 融合遥测（零时序库负担）**：内核按整棵进程树记账（Linux O(1) 读 cgroup `memory.current / cpu.stat / pids.current`，macOS 按需低频聚合进程树 RSS/CPU），与该 `Proc` 的 **`OSC 133`**（当前命令、耗时与退出码）、**`OSC 3008`**、**`OSC 7501`**、**`OSC 7900 badge`**（模型/上下文/token/成本）及 **`vault.proxy`** 调用统计自然融合；仅在内存中保留固定短窗口环形采样（如 5 分钟、宿主机休眠/空闲停采，零磁盘写放大），进程退出或 Session 归档时仅向加密日志落盘一份轻量 **`ProcSummary`** 汇总；
  - **终端输入态投影（`termios.ECHO` 1-bit）**：服务端随 PTY 附着流同步 `termios.ECHO` 状态变更（`false` 时移动端自动切换密码安全键盘并禁用本地回显预测；`true` 时客户端可启用低延迟本地回显预测）；
  - **首消息就绪门控、Alt-Screen 保护与安全文本注入**：新拉起 `Pty` 进程的持久化输入队列默认等待首次就绪信号（`Activity::Idle` / `OSC 133;A` / 声明式就绪规则，带安全超时兜底）后再注入；**当 PTY 处于 Alternate Screen（`DECSET 1049/47/1047`，如 `vim`/`less`/`htop`）且程序未显式发射 `OSC 7501 state=idle` 时，队列自动暂停投递**，防后台消息误当编辑按键破坏文件；**严格剥离不可信文本中的原始 ESC / CSI / OSC 控制序列**（原始控制键仅能经 `proc.attach` 的 `keys` 发送，防子进程或访客借消息伪造 `OSC` 注入）；服务端依据无头 VT 实时状态，**仅当目标已开启 `DEC Mode 2004` 时**才包裹 `\x1b[200~...\x1b[201~`（且剥离正文中的 `\x1b[201~` 防粘贴逃逸），未开启则按安全纯文本写入；
  - **开放终端协议四分桶处理与三级信任模型**：完整执行 [RFC-0000](0000-open-terminal-protocols.md)（`OSC 7501/7577/3008/133/7/0/2/8/66/9/52/777/99`、`DEC Mode 2026/2027/2031/2004`、`CSI u`、`XTVERSION`、`APC`、`BEL`）与 [RFC-0001](0001-terminal-semantics-and-message-protocol.md)（`OSC 7900` `badge/region/prompt` 与 `OSC 7901` `OSC7901_TOKEN` 验签消息流）；内核在解析完 `OSC 7577` 与 `OSC 7901` 后从原始 scrollback 剥离防回放重放，在 `OSC 133;A/D` 或退出时自动清理残留前景状态，并对 `prompt` 动作回传校验 `expected_prompt_id` 防弱网竞态；
  - **兜底匹配器**：当程序未发射 `OSC 7501` 时，内核按用户态传入的纯声明式屏幕特征规则对无头 VT 快照做节流匹配（内核本身不内置任何品牌特征）。

---

## 2. 两条贯穿机制（Security & Observation）

### 2.1 `Capability Grant / Token`（统一对象能力鉴权 + 预算）

安全硬边界在微内核严格收口为 **一套统一的静态无状态对象能力（Object-Capability）机制**，同时覆盖单人多端、团队结对、家庭共享、外部 Bot 桥接与子进程树，无需云端账号或 RBAC 角色表：

- **调用主体（`Principal`）**：
  - **`Actor(ActorId, Grant)`**：去中心化 Ed25519 公钥身份——本机自动生成的 `Owner`、本人的其他设备、同事、家庭成员、以及外部消息桥接器（Channel Bridge）全部统一抽象为 `Actor`；
  - **`NodePeer(NodeId, ActorId)`**：代表指定 `Actor` 接入的远端设备节点；
  - **`Proc(ProcClaims)`**：由 `Actor` 或父 `Proc` 派生的活体进程（启动时获得短期不可伪造的 `OCTOII_SOCK` 与 `OCTOII_TOKEN`，遵循 `Pending → Active → Revoked` 两阶段激活；`OCTOII_TOKEN` 自动纳入 PTY 输出脱敏防回显，且在本地 UDS 服务端强制校验 `SO_PEERCRED` UID 与归属 cgroup，防止环境泄露后被跨进程或跨机盗用）。
- **统一能力凭证（`Grant / Token`）**：支持基于 Ed25519 + **确定性 CBOR（RFC 8949 §4.2）** 签名的单调链式委派（配对与会话邀请统一采用紧凑 CBOR + Base64url 编码的 `octoii://pair` / `octoii://join` URI）、粒度精确至 `Node` 或单个 `Session`、支持 TTL 与即时吊销，表达 3 个正交维度：
  1. **能力位图 `Caps`（8 bit）**：`READ`、`SEND`、`SPAWN`、`CROSS_SESSION`、`REMOTE`、`VAULT`（受控消费代理/注入）、`APPROVE`（回复 `ask.request`）、`ADMIN`（仅 `Owner`：Vault 管理 / 节点配对 / 签发与吊销 Grant）；
  2. **物理范围 `Scope`**：允许访问的 `SessionId` 集合、`FsScope`、**`NetScope`**（单调阶梯 `None < ProxyOnly < Full`；默认 `Full` 保持高自治，设为 `ProxyOnly` 时经 Seatbelt / 网络命名空间或 Landlock 禁止直连公网、仅放行 `OCTOII_SOCK` 与 `vault.proxy` 防源码外泄）、`AccessMode` 单调阶梯（`ReadOnly < Ask < Auto < Full`）、`allowed_secrets` 白名单、`allowed_nodes` 白名单；
  3. **资源预算 `Budget`**：`max_depth`、`max_concurrent_children`、`max_total_spawns`、`idle_ttl_secs`。
- **判定语义与即时吊销**：O(1) 同步确定性校验（daemon 内存维护实时撤销表，吊销 Grant 或停机微秒级生效，不等 TTL 自然过期）——越权立即返回 **`EPERM`**，绝不弹窗阻塞（杜绝失控进程靠审批疲劳骚扰人类骗权）。

### 2.2 `Event Stream` + 极薄 `ask`

- **唯一事件总线**：所有状态迁移以有序事件流对外发布（每条事件携带不可伪造的 `actor_id` / `proc` 署名，支持按授权 `Session` 过滤与游标续传）：
  - `proc.started` / `proc.activity` / `proc.resume_updated` / `proc.exited`
  - `queue.enqueued` / `queue.delivered`
  - `ask.opened` / `ask.replied`
  - `session.updated` / `node.synced` / `node.pressure`
- **极薄 `ask`（机制与策略分离，仅用于无界面后台介入）**：
  - 交互式 `Pty` 进程需要确认或提问时，直接在终端内交互并发布 `Activity::Blocked`，不创建 `ask` 对象；
  - 仅当无交互界面的后台任务、用户态策略命中 `AccessMode::Ask` 或缺少必填 Secret 时，调用 `ask.request` 向事件流发布统一结构：
    ```text
    AskRequest {
        id: AskId,
        proc: ProcInstance,
        kind: Confirm | Text | Secret,
        summary: String,
        choices: Vec<String>,
        digest: [u8; 32],                    // 绑定待确认动作的精确内容哈希，防 TOCTOU 调包
        allowed_approvers: Vec<ActorId>,     // 空则默认该 Session 内所有持有 APPROVE 能力的 Actor
    }
    ```
  - 仅持有该 `Session` **`APPROVE`** 能力（且在 `allowed_approvers` 内）的在线操作端可通过 `ask.reply(id, digest, answer)` 提交结果；`Secret` 回复直接写入 Vault 并立即擦除缓冲，绝不落明文日志。

---

## 3. 微内核核心操作表（Core Kernel Primitives）

微内核对外（本地 UDS、跨机 E2EE Mesh、`ssh://`、CLI 与客户端 FFI）仅暴露以下正交原语，彻底零用户态业务协议泄露。所有写操作原语（`proc.spawn`、`proc.send`、`ask.reply`、`artifact.put`）统一支持客户端生成 **`idempotency_key`（ULID / UUID v7）**，所有失败响应统一归约至 **9 个规范错误码**（`EPERM | ENOENT | EEXIST | EBUSY | EDEADLK | ENOSPC | ETIMEDOUT | EREV_CONFLICT | EINTERNAL`）：

| 归属 | 原语 | 语义与关键约束 |
|---|---|---|
| **`node`** | `node.pair / grant` | 配对、列举或吊销远端 E2EE `Node` 身份，以及签发/吊销 `Actor` 级或单 `Session` 级 `Capability Grant`（含 TTL） |
| **`node`** | `node.sync` | 按 `Session` 与命名空间划界的跨节点端到端加密同步，CLI 映射为 `octoii sync` |
| **`node`** | `node.metrics` | 读取宿主机实时资源（CPU/RAM/Swap/Disk）、压力等级（`Normal \| Elevated \| Critical`）、`octoii-tunnel` 实时路径与延迟（`Direct \| ICE \| Relay` + RTT）、短窗口趋势、Top `Proc` 子树（OS × OSC 融合指标）与 Top 外部宿主机进程摘要 |
| **`node`** | `vault.proxy` | 内核持有的本地凭证代注网络代理：校验 `Capability` 与目标白名单域名后注入 Secret 并转发 HTTPS，防响应回显（统一服务模型 API 与远端受控 HTTP 服务） |
| **`session`** | `session.open / list / update / archive / delete` | 管理绑定 `FsScope` 的持久 `Session` 完整生命周期（`Active \| Archived \| Deleted`）、列举调用方获授权的 `Session`、或由具备权限的 `Actor` 更新挂载表与不透明扩展元数据（支持 `expected_rev` 乐观 CAS） |
| **`session`** | `fs.read` / `artifact.put / get` | 在 `Session` `FsScope` 边界内按行/字节范围只读切片读取文件（供端侧安全预览远端 `OSC 8 file://` 链接，绝不越出挂载目录）；流式内容寻址上传与按 `blake3:<hash>` 延迟拉取二进制 `Artifact`（受单对象与 Session 配额约束，支持安全物化至目标 `Proc` 只读 `$OCTOII_ATTACHMENTS/`） |
| **`proc`** | `proc.spawn` | 在指定 `Session` + `Node`（本机/远端）+ `io: Pty \| Pipe` + `FsScope` + `Capability/Scope/Budget` + 可选内核 `secret_refs` 下拉起隔离进程；支持 `idempotency_key`，返回精确 `ProcInstance` |
| **`proc`** | `proc.send` / `queue.*` | 向目标 `Proc` 或 `Session` 的持久化队列投递带不可伪造署名（`[from: <actor_or_proc>]`）消息（支持 `idempotency_key`），并支持 `queue.list / cancel / clear` 与同发信人 `coalesce` 合并模式；默认**异步入队**（等待首次就绪并在目标 `Idle` 且非未声明 Alt-Screen 时按序注入）；支持可选 `steer`（插队纠偏）与 `wait`（**内置 O(depth) 等待环路死锁检测，成环立返 `EDEADLK`**） |
| **`proc`** | `proc.attach` | 附着 `Pty` 原始字节流与 `termios.ECHO` 状态，支持历史分页与背压 `Resync`；**「输入权」与「尺寸权」按单 `Proc` 粒度彻底解耦**：① 具备 `SEND` 能力的 `writable` 端可零摩擦直接发 `keys`（仅 `READ` 成员强制 `read_only`，既不可输入也不可抢尺寸；`active_client` 仅仲裁 `OSC 52` 与主题色回包）；② 尺寸由唯一 `size_owner`（单调 `size_epoch`）控制，支持 `claim_size(Request \| Take)`（`Request` 无主即占、有主则排队不抢屏；`Take` 显式接管且原主退让防 `SIGWINCH` 乒乓风暴）与 `release_size`（切窗/退后台/断连自动释放并顺延队首） |
| **`proc`** | `proc.read` | 读取目标 `Proc` 当前状态（含 `in_alt_screen`）、恢复记录（`OSC 7577`）、无头 VT 文本快照/历史（`plain \| vt`）、基于 `OSC 133` / `OSC 7900` 的**语义切片读取**（`last_cmd` 含退出码、`last_block`），以及**服务端滚动区检索（`grep`）**（仅回传命中行号与上下文） |
| **`proc`** | `proc.pause / resume` | 原子冻结/恢复单个 `Proc` 整棵进程树（Linux `cgroup.freeze` / macOS 进程组 `SIGSTOP`/`SIGCONT`），同步投影/解除 `Blocked(ResourcePaused)`，兼用于过载保现场熔断与人类一键暂停 |
| **`proc`** | `proc.stop` | 严格区分信号语义：**`SIGINT`**（仅打断当前生成/命令，保留活体进程以支持紧接 `steer`）vs **`SIGTERM`**（优雅退出窗口，供程序落盘并发射最新 `OSC 7577`）→ 超时后 **`SIGKILL` / `cgroup.kill`**（原子级清杀单个 `Proc`、子树、整 `Session` 或整节点紧急刹车） |
| **横切** | `events.watch` | 按过滤条件订阅单调 `seq` 有序事件流（支持断线游标续传）；`wait` 与外部脚本自动化均基于此构建 |
| **横切** | `ask.request / reply` | 无界面后台通用人工介入通道（`Confirm / Text / Secret` + `digest` 校验 + `idempotency_key`） |

---

## 4. 三层 Durable 契约与平台级硬保障

### 4.1 三层 Durable 契约与有界存储铁律
1. **进程 Durable（Process · Holder 冻结 ABI）**：`io: Pty` 由独立 `terminal-holder` 托底，其内部控制协议极简且**长期 ABI 冻结**（仅管 `pty_fd` / `resize` / `signal` / 环形缓冲 / 字节流，Linux 配合 `systemd` `FDSTORE`），保证 `octoii-daemon` 热升级或崩溃重启后按 `(holder_gen, terminal_id)` 零中断认领全部活体终端；整机重启后依据验签持久化的 `OSC 7577` 恢复契约重建会话。
2. **队列与操作 Durable（Execution）**：`proc.send` 投递队列、`ask` 挂起记录与幂等状态检查点均原子落盘 `octoii-storage`；休眠、断网或 daemon 重启后恢复执行，绝不丢消息，绝不重复触发已结算副作用。
3. **状态 Durable 与有界存储 GC（State）**：所有内核状态变迁经加密 Append-only 日志提交，支持跨节点增量同步、离线重放与审计追溯；强制执行**三项防撑爆底线**——单 PTY 有界环形 scrollback 缓冲、Event Log 检查点定期压缩（保留单调 `seq` 下界）、内容寻址 `Artifact` 引用计数 + TTL 自动 GC。

### 4.2 Unix / Linux / macOS 平台硬保障（不增加上层概念负担）
- **跨平台进程卫生与休眠感知（Linux & macOS 共同遵守）**：
  - 所有内核内部 FD 严格设置 **`O_CLOEXEC`**，严禁向沙箱子进程泄露 daemon 句柄；
  - 严格执行**宿主环境变量白名单**（默认仅透传 `PATH`/`HOME`/`LANG`/`TERM` 等基础项，绝不将宿主壳中残留的 `OPENAI_API_KEY`、`AWS_SECRET_ACCESS_KEY` 等敏感变量带入子进程；在 `NetScope::Full` 下允许透传 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` 并强制追加 `localhost,127.0.0.1,::1` 到 `NO_PROXY` 防止 `vault.proxy` 环回死循环；在 `NetScope::ProxyOnly / None` 下剥离全部 `*_PROXY` 并在沙箱封死本地代理端口，杜绝借 `127.0.0.1` 代理逃逸）；
  - **宿主休眠/唤醒感知（Sleep-Aware Timers）**：笔记本合盖或系统休眠期间暂停 `idle_ttl` 与连接心跳倒计时，绝不因墙钟跳变误杀活体进程或批量作废活跃 Token；唤醒后主动触发 QUIC 重探与 `node.sync`。
- **Linux（基线 6.12 LTS+）**：
  - **`pidfd` + `cgroups v2`（`PR_SET_CHILD_SUBREAPER` 兜底）**：每个 `Proc` 绑定独立 cgroup 子组，`ProcBudget` 直接落盘为 `memory.max` / `cpu.max` / `pids.max` 硬配额，终止时写 `cgroup.kill = 1` 原子清杀全部逃逸子孙进程；在无 `cgroups v2` 权限的受限容器中自动启用 `PR_SET_CHILD_SUBREAPER` 防止孤儿进程逃逸；
  - **Capability-by-FD**：`FsScope` 经 `openat2(RESOLVE_BENEATH)` 校验并直接以目录 FD 授权 `Landlock`；受控 `Pipe` / `socketpair` 通过 Unix Socket `SCM_RIGHTS` 递入沙箱进程；
  - **零落盘临时对象**：临时上下文与配置优先使用 `memfd_create`（经 `/proc/self/fd/N` 传递，进程退出内核自动销毁）；
  - **服务自愈**：支持 `systemd` socket activation（按需唤醒零空闲占用）与 `sd_notify` / Watchdog。
- **macOS**：
  - 使用 Seatbelt 强制执行 `FsScope` 与网络边界、OS Keychain 托管 Vault、process group + `rlimit` 管控子进程树，临时文件使用 `0700` 目录配合 RAII 自动清理；
  - 桌面端内置按需拉起/附着本机 `octoii-daemon`（Zero-Account、Zero-Telemetry、Local-First）。

---

## 5. 完整 RFC 序列导航

- **[RFC-0000](0000-open-terminal-protocols.md)**：基础公开协议栈（开放终端协议四分桶、三级信任模型与生态标准）。
- **[RFC-0001](0001-terminal-semantics-and-message-protocol.md)**：自定义开放终端语义与签名消息协议（`OSC 7900` & `OSC 7901`）。
- **[RFC-0002](0002-microkernel.md)**（本规范）：微内核规范（Microkernel）。
- **[RFC-0003](0003-userland-cli-and-agents.md)**（用户态 CLI 与 Agent）：管道友好 `octoii` CLI、服务端逻辑布局、极简托管、零污染 Shell 集成与内置 `octoii agent`。
- **[RFC-0004](0004-services-and-extensibility.md)**（系统服务与零 SDK 扩展）：托管 MCP + `CodeMode`、`octoii-browser`、`Schedule`、`Home` 纯文本同步目录 + 零 SDK 扩展、`octoii forward`、`octoii share` 与 Telegram/Discord/Slack Channel Bridge。
- **[RFC-0005](0005-clients-and-native-shells.md)**（客户端与原生端壳）：跨平台无头 `octoii-client`、`octoii-ffi` 4 对象契约（`Client / Node / Session / Terminal`）、`TerminalEngine/Pane/View/Pool` 抽象、Apple 共享 `OctoiiKit` 全原生 `Octoii` 端壳（macOS / iOS / iPadOS，天然预留 Android / Windows 原生接入）与盲化 E2EE 推送。
