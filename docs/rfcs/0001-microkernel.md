# RFC-0001：Octoii Agent OS 微内核规范（Microkernel Specification）

- **状态**：Approved（Ring 0 微内核定稿规范）
- **定位**：定义 Octoii Agent OS 最小不可再分的 **Ring 0 微内核**——对象模型、安全与隔离边界、核心操作原语与 Durable 恢复契约。
- **边界声明**：本规范**不包含**任何具体终端渲染库、GUI 壳、大模型/外部 CLI 品牌、MCP/Tool 协议、工具聚合引擎或业务外设；上述全部属于 Ring 3，在后续 RFC 中独立定义。

---

## 0. 微内核设计宪法

### 0.1 L4 准入原则
> **一个概念只有在“搬出内核就无法保证身份不可伪造、物理隔离、进程保活或状态持久”时，才允许进入 Ring 0；其余一切必须留在 Ring 3（用户态服务、CLI 或外部进程）。**

### 0.2 六条硬不变量
1. **零品牌与第三方库命名**：内核规范、模块目录与公开 API 绝不出现任何模型提供商、外部 CLI 或第三方终端库名称（终端抽象统一命名为 `TerminalEngine` / `TerminalSurface` / `TerminalView`，具体实现库仅作为可替换细节封装在内部适配层之后）。
2. **零 UI 耦合**：内核不知晓窗口、分屏、标签页、主题、富文本或端侧布局。
3. **零业务协议耦合**：内核不认识 Tool Schema、MCP 协议、LLM 接口或脚本虚拟机；内核只提供受控隔离执行与凭证代注机制。
4. **密钥零出界**：身份私钥、主机凭证与用户 Secret 永远留在 Ring 0 Vault（OS Keychain），严禁暴露给调用方进程内存或明文日志，并对输出执行防密钥回显过滤。
5. **权限单调不放大**：任何子 `Proc` 的 `Capability`、`Scope` 与 `Budget` 只能等于或严格窄于父级；静态越权由内核 O(1) 同步拒绝（`EPERM`），绝不依赖用户态自觉。
6. **逻辑微内核、单二进制部署**：Ring 3 内置服务（调度、工具路由、文本同步等）在代码与模块边界上只能经 Ring 0 原语与内核交互，但可编译进单一 `octoii-daemon` 二进制运行以消除多守护进程运维复杂度；独立沙箱子进程（Agent、terminal holder、外设）按需物理隔离运行。

---

## 1. 三个不可再分的内核对象（Ring 0 Objects）

整个微内核仅存在 **3 个一等对象**。删去任意一个，Agent OS 不成立；增加第四个核心对象，则必定可归约至这三者之一。

```text
Node (机器节点 · E2EE 身份 · Vault 凭证代注 · 跨节点同步)
 └── Session (持久化上下文容器 · Workspace · 加密事件日志 · 投递队列)
      └── Proc (唯一活体执行对象 · Pty|Pipe · 沙箱/Worktree · 4 状态观测)
```

### 1.1 `Node`（机器节点）
- **身份**：`NodeId`（由本地 Ed25519 公钥派生），在 `Peer Mesh` 中唯一标识一台物理机或容器（桌面机、远端服务器、移动端设备）。
- **传输**：节点间通信基于端到端加密传输（E2EE QUIC / 双向认证），使远端 `Node` 上的 `Proc` 与本机在原语层面完全透明同构。
- **Vault**：托管本机与用户密钥材料，仅通过两处内核边界受控使用：① **`vault.proxy`**（内核持有的本地凭证代注网络代理，供模型 API 与远端受控 HTTP 请求使用）；② **`proc.spawn(secret_refs)`**（在隔离进程启动边界由内核直接注入）。
- **同步（`node.sync`）**：负责在已配对节点间执行端到端加密同步（纯文本用户目录与加密 `Session` 状态），冲突可检测、绝不静默覆盖。

### 1.2 `Session`（持久化上下文容器）
- **身份**：`SessionId`，生命周期**长于任意单个 `Proc`**。
- **绑定**：关联一个经 inode 与 generation 校验的 `Workspace` 根目录（防止路径替换攻击）。
- **职责**：
  - 承载该工作上下文的加密持久化日志（Append-only Event Log）与二进制 `Artifact`；
  - 承载跨重启保留的**持久化输入队列**（即使当前无活跃 `Proc`，消息仍可靠落盘）；
  - 关联从该 `Session` 派生的所有 `Proc` 树及隔离 Worktree 产出。

### 1.3 `Proc`（唯一活体执行对象）
全系统只有一种活体进程抽象，通过 `io: Pty | Pipe` 统一覆盖人类交互进程与机器间外设子进程：

- **精确身份**：`ProcInstance = (ProcId, instance_gen)`，配合树形血缘 `spawned_by: Option<ProcId>` 与嵌套深度 `depth: u8`。
- **两种 I/O 形态（共享同一沙箱、凭证代注与生命周期回收）**：
  - **`io: Pty`**：人可见可交互的持久化终端进程（内置/外部 Agent、交互 Shell、构建测试）。由独立受鉴权 terminal holder 进程保活，daemon 重启按 `(holder_gen, terminal_id)` 认领恢复；画面契约为**原始 PTY 字节流**（重连检查点 ANSI + 增量字节流 + 持久 scrollback 分页），内核经无头 VT 状态机维护权威检查点与文本快照。
  - **`io: Pipe`**：机器对机器的无头管道/socketpair 子进程（如 Ring 3 托管的 Stdio MCP、浏览器外设等），不经 PTY 避免换行与控制序列污染结构化流。
- **物理隔离（挂载即边界）**：
  - `Isolation::Shared`：共享 `Workspace` 根目录（仍受 `AccessMode` 与沙箱约束）；
  - `Isolation::Worktree { base_ref }`：内核为其准备独立 Git Worktree 并将进程 `$PWD` 与沙箱可写根目录**物理锁定至该 Worktree**（主工作树不可写）。
- **4 状态活动观测（`Activity`，适用于 `io: Pty`）**：
  - 生命周期态：`Starting | Running | Exited { code } | Lost`；
  - 运行中 4 状态：`Idle | Working | Blocked | Done`（附短文本 `summary`）；
  - 来源按优先级解耦：① 标准终端逃逸序列（`OSC 7501` 状态 / `OSC 133` Shell 边界 / `OSC 9;4` 进度）；② 无 `OSC 7501` 时，内核按 Ring 3 提供的纯声明式屏幕特征规则对无头 VT 快照做节流匹配（内核本身不内置任何品牌特征）。

---

## 2. 两条贯穿机制（Security & Observation）

### 2.1 `Capability Token`（静态无状态鉴权 + 预算）

安全硬边界在 Ring 0 严格收口为 **静态无状态能力检查**（取代集中式重型审批网关）：

- **调用主体（`Principal`）**：`Human`（本机或已配对操作者）｜ `NodePeer(NodeId)` ｜ `Proc(ProcClaims)`。
- **进程凭证**：每个 `Proc` 启动时获得短期不可伪造的 `OCTOII_SOCK` 与 `OCTOII_TOKEN`（绑定精确 `ProcInstance`、`SessionId` 与过期时间），只表达 3 个正交维度：
  1. **能力位图 `Caps`（6 bit）**：`SPAWN`、`SEND`、`CROSS_SESSION`、`READ`、`REMOTE`、`VAULT`；
  2. **物理范围 `Scope`**：`AccessMode` 单调阶梯（`ReadOnly < Ask < Auto < Full`）、`allowed_secrets` 白名单、`allowed_nodes` 白名单；
  3. **资源预算 `Budget`**：`max_depth`、`max_concurrent_children`、`max_total_spawns`、`idle_ttl_secs`。
- **判定语义**：O(1) 同步确定性校验——越权立即返回 **`EPERM`**，绝不弹窗阻塞（防止失控进程靠疯狂弹窗骚扰人类骗取权限）。

### 2.2 `Event Stream` + 极薄 `ask`

- **唯一事件总线**：所有状态迁移以有序事件流对外发布（支持 NDJSON 订阅与游标续传）：
  - `proc.started` / `proc.activity` / `proc.exited`
  - `queue.enqueued` / `queue.delivered`
  - `ask.opened` / `ask.replied`
  - `node.synced`
- **极薄 `ask`（机制与策略分离，仅用于无界面后台介入）**：
  - 交互式 `Pty` 进程需要确认或提问时，直接在终端内交互并发布 `Activity::Blocked`，不创建 `ask` 对象；
  - 仅当无交互界面的后台任务、Ring 3 策略命中 `AccessMode::Ask` 或缺少必填 Secret 时，调用 `ask.request` 向事件流发布统一结构：
    ```text
    AskRequest {
        id: AskId,
        proc: ProcInstance,
        kind: Confirm | Text | Secret,
        summary: String,
        choices: Vec<String>,
        digest: [u8; 32],   // 绑定待确认动作的精确内容哈希，防 TOCTOU 调包
    }
    ```
  - 任一在线操作端通过 `ask.reply(id, digest, answer)` 提交结果；`Secret` 回复直接写入 Vault 并立即擦除缓冲，绝不落明文日志。

---

## 3. 微内核核心操作表（Pure Ring 0 Primitives）

Ring 0 对外（本地 UDS、跨机 E2EE Mesh、CLI 与客户端 FFI）仅暴露以下正交原语，彻底零 Ring 3 业务协议泄露：

| 归属 | 原语 | 语义与关键约束 |
|---|---|---|
| **`node`** | `node.pair` | 配对、列举或吊销远端 E2EE `Node` 身份与访问授权 |
| **`node`** | `node.sync` | 跨节点端到端加密同步（纯文本用户目录与加密 `Session` 状态），CLI 映射为 `octoii sync` |
| **`node`** | `vault.proxy` | 内核持有的本地凭证代注网络代理：校验 `Capability` 与目标白名单域名后注入 Secret 并转发 HTTPS，防响应回显（统一服务模型 API 与远端受控 HTTP 服务） |
| **`session`** | `session.open / list` | 打开/创建绑定 `Workspace` 的持久 `Session`，或列举可见 `Session` 与摘要 |
| **`proc`** | `proc.spawn` | 在指定 `Session` + `Node`（本机/远端）+ `io: Pty \| Pipe` + `Isolation` + `Capability/Scope/Budget` + 可选内核 `secret_refs` 下拉起隔离进程；返回精确 `ProcInstance` |
| **`proc`** | `proc.send` | 向目标 `Proc` 或 `Session` 的持久化队列投递带署名（`[from: <sender>]`）消息；默认**异步入队**（目标 `Idle` 时按序自动注入，休眠则持久化保留）；支持可选 `steer`（运行中插队纠偏）与 `wait`（基于事件流等待目标回到 `Idle/Done`） |
| **`proc`** | `proc.attach` | 附着 `Pty` 原始字节流与控制席位：默认只读 `Observer`（不改变远端尺寸）；显式升级为唯一独占 `Controller`（校验 `owner_epoch`）后允许 `keys` 输入与 `resize`；支持分页读取历史 `history` |
| **`proc`** | `proc.read` | 读取目标 `Proc` 当前状态、无头 VT 文本快照/尾屏、或独立 Worktree 的变更 Diff |
| **`proc`** | `proc.stop` | 按标准信号语义（`SIGINT` / `SIGTERM` / `SIGKILL`）停止单个 `Proc` 或级联停止其子树，并按策略保留或回收 Worktree |
| **横切** | `events.watch` | 按过滤条件订阅有序事件流（支持断线游标续传）；`wait` 与外部脚本自动化均基于此构建 |
| **横切** | `ask.request / reply` | 无界面后台通用人工介入通道（`Confirm / Text / Secret` + `digest` 校验） |

---

## 4. 三层 Durable 契约（崩溃恢复与幂等保证）

1. **进程 Durable（Process）**：`io: Pty` 由独立 holder 托底，daemon 重启后自动认领活体终端、重挂 `Activity` 追踪并恢复事件流，客户端重连即获取最新 VT 检查点。
2. **队列与操作 Durable（Execution）**：`proc.send` 投递队列、`ask` 挂起记录与幂等状态检查点均原子落盘 `octoii-storage`；休眠、断网或 daemon 重启后恢复执行，绝不丢消息，绝不重复触发已结算副作用。
3. **状态 Durable（State）**：所有内核状态变迁经加密 Append-only 日志提交（`octoii-storage` + 底层加密卷），支持跨节点增量同步、离线重放与审计追溯。

---

## 5. Ring 3 分层规划（后续 RFC）

以下能力**明确位于 Ring 3**，只消费本规范定义的内核原语：

- **RFC-0002（用户态 CLI 与 Agent 托管）**：管道友好 `octoii` CLI（`stdin`/`stdout`/退出码）、`AgentProfile` 与本地可覆盖 `ScreenManifest`、内置 `octoii agent`（PTY TUI，通过 `vault.proxy` 隔离模型密钥）与模型/推理强度/权限映射。
- **RFC-0003（Ring 3 系统服务与零 SDK 扩展）**：`CodeMode`（解决外部/MCP 工具数量爆炸）、托管 MCP 与受控浏览器外设（经 `proc.spawn(io: Pipe, secret_refs)` 与 `vault.proxy` 运行）、`Schedule` 定时/事件触发器、纯文本同步目录与零 SDK 扩展包。
- **RFC-0004（客户端抽象与原生端壳）**：无头 `octoii-host`（原始字节流直通）、`octoii-ffi` 4 对象契约与全原生双端（`OctoiiMac` / `OctoiiIOS` 及抽象 `TerminalView` / `TerminalEngine` 适配层）。
