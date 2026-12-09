# RFC-0017：全端无头 UI 应用模型（`octoii-host::app`）、底层瘦身与最小协议增量

- **状态**：Approved（作为 `octoii-host::app`、后端最小增量与全端 `octara 0.8.0` UI 落地的前置权威契约）
- **日期**：2026-12-09
- **前置基线**：
  - [RFC-0011](0011-non-ui-architecture-overhaul.md)（四层零倒挂 DAG、`octoii-host` Layer 2 边界、`RecordEnvelope`）
  - [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md)（去窗口化无头内核、`FRAME_REVISION = 1`、零内核 `memory` CRUD）
  - [RFC-0012](0012-three-layer-extensibility-and-plugins.md)（`ToolRegistry` / `octoii.jsonc` 审批 / `Trigger`）
  - [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md)（多 Agent `Proc` 树 / `Mailbox` / `WorktreeDelivery`）
  - [RFC-0014](0014-synced-home-and-userland-memory.md)（`Synced Home` / `session.search` / 用户态记忆）
  - [RFC-0016](0016-mobile-ui-and-octara-08-architecture.md)（`Quiet Instrument v1` 设计语言与 `octara 0.8.0` 混合原生架构）

---

## 0. 核心公理与边界切线

本 RFC 从**全端全局视角（macOS 桌面端 × iPadOS × iOS 移动端 × 未来 Android）**设计 `octoii-host::app` 无头应用模型，避免被单一屏幕形态牵着走，同时顺手清理底层历史残留。

1. **三层硬切线（绝不跨层污染）**：
   - **内核 / 协议层（`octoii-core` / `octoii-protocol` / `octoii-daemon`）**：永远零窗口、零分屏、零 UI 瞬态，只认 `Host / Workspace / Session / Proc / Mailbox / Artifact / SyncedFile`。
   - **无头应用层（`crates/octoii-host::app`）**：**100% 布局无关、100% UI 框架无关**，只负责：① 跨端领域投影与规范化缓存；② 按引用计数复用的并发句柄池（支持同时开 1 个或 N 个 Session / Proc / PTY）；③ `Live` 与 `SyncedOffline` 双平面连接和 Detached Inbox 降级；④ 副作用编排与权限校验透传。
   - **表现与布局层（`crates/octoii-ui`）**：独占全部布局形态与本设备瞬态状态——包括 iPhone 导航栈/Sheet/2×2、macOS **Ghostty/Rex 式不受限自由分屏 + Pane Zoom + 标签页 + 可选多窗口**、以及 `RunFold` 展开布尔、滚动偏移、代码 `Scroll | Wrap`、手选 `Cite` 区间、Composer 草稿、键盘高度与底部微胶囊自动收起。
2. **扁平关系真源 + 视图投影**：
   - `SessionRecord` 绑定 `WorkspaceId` 而不硬绑单个 `HostId`，`ProcRecord` 才带 `host: HostId`。因此 `OverviewStore` 底层保持扁平规范化集合（`hosts`、`workspaces`、`sessions`、`procs`），**通过纯函数投影支持一键切换 `By Host` / `By Workspace`**，从根源消除跨机子 `Proc` 归属矛盾。
3. **无首页全局全文检索**：
   - `session.search`（RFC-0014）是各 Daemon 本机一次性索引，服务于 Agent 工具与 CLI；移动端与桌面侧栏的 `🔍` 统一为 **0ms 纯内存本地过滤**（匹配 Host 名 / Workspace 名 / Session 标题），离线可用、零网络扇出。
4. **轻 Diff（不做迷你 IDE / GitHub PR 系统）**：
   - 不设独立 `DiffHandle` 订阅状态机、不做全文件上下文拉取、不新增 `DeliverWorktree` 内核合并 RPC、不在首页后台轮询 `git diff`；
   - 整会话/Worktree 改动统一为**按需一次性只读 `PatchDocument` 拉取**（直调现有 `Syscall::ReadWorktreeDiff` 或读取 `WorktreeDelivery.patch_artifact`）+ 纯函数 `parse_unified_patch`。
5. **双平面为一等公民（`Live` + `SyncedOffline`）**：
   - 不在 UI 层另造平行 Outbox；离线只读复用 Siphon 已验证卷快照，离线发送与离线审批直接复用内核已有的 **Detached `InboxEntry` + `PendingIntent` + `ApprovalReceipt`**。

---

## 1. 前置底层顺手瘦身（3 项历史残留清理）

在接入 `octoii-host::app` 之前，先清理 3 处已核实的零生产使用残留，保持 `0.0.1` 预发布期架构极简：

### 1.1 `octoii-core::entry`：收敛 `FileEdit`
- **现状问题**：`FileEdit` 同时包含 `diff: Option<DiffRef>`（全仓 0 处构造）、`lines: Vec<DiffLine>`（生产 0 处构造，仅 1 条单测）和 `patch: Option<FilePatch>`，外层 `ProcAction::FileEdit` 还另有一份 `unified_patch: Option<String>`。
- **瘦身动作**：
  - 删除 `DiffRef`、`DiffLine`、`DiffLineKind` 三个死类型；
  - 收敛为：
    ```rust
    pub struct FileEdit {
        pub path: String,
        pub previous_path: Option<String>,
        pub patch: Option<FilePatch>, // { before: Option<String>, after: String }
    }
    ```
  - 保留外层 `ProcAction::FileEdit { files, state, unified_patch }`，上层通过统一纯函数解析器消费 `unified_patch` 或由 `FilePatch` 生成轻量增删行。

### 1.2 `octoii-protocol` / `octoii-daemon`：删除旧搜索孤岛 `SearchEntries`
- **现状问题**：RFC-0014 已落地带 `ReadProc` 权限校验、`snippet` 与 `timestamp_ms` 的 `Syscall::SessionSearch`；老的 `Syscall::SearchEntries { query }` 与 `SyscallReply::EntryMatches(Vec<EntryMatch>)` 在 CLI/Tools 均 0 处调用。
- **瘦身动作**：删除 `EntryMatch`、`Syscall::SearchEntries`、`SyscallReply::EntryMatches` 及 `hub/search.rs` 中仅服务于它的旧分支，保持 `SessionSearch` 为唯一搜索真源。

### 1.3 `octoii-host`：卸除 `octara 0.7` 遗留 `PlatformAdapter` UI 胶水
- **现状问题**：`crates/octoii-host/src/platform.rs` 的 `PlatformAdapter`（`system_appearance` / `subscribe_appearance` / `open_external_url` / `pick_files` / `show_notification`）是 `octara 0.7` 时代手桥 UI 平台能力的遗留，全仓生产代码 0 处实现；在 `octara 0.8.0` 中这些能力均由 `octara` 与 `octara-modules` 原生提供。
- **瘦身动作**：
  - 移除 `PlatformAdapter`、`SystemAppearance`、`FilePickerRequest`、`HostNotification`、`SubscriptionGuard`；
  - `HostRuntime` 瘦身为纯粹的共享 Tokio 执行器所有者（`HostRuntime::new() -> Result<Self>`）；
  - `CredentialStore` 仅在构造本地 UDS 后端（`LocalDaemonBackend` / `OperatorSlot`）时显式注入，不再挂在全局 UI 平台 trait 上。

---

## 2. 源头最小协议与 Core 增量（4 处，严守 `FRAME_REVISION = 1`）

为避免 `octoii-host::app` 用高频轮询或脆弱正则硬凑，在源头补齐 4 处极小、零破坏的契约（`FRAME_REVISION` 维持 `1`，冻结文件零触碰）：

### 2.1 总览真源与事件推送流（消灭首页/侧栏轮询）
- **`Syscall::WorkspaceList`** → **`SyscallReply::Workspaces(Vec<WorkspaceRegistration>)`**：
  - 返回当前已认证调用方有权读取的已注册 Workspace 列表（含 `id`、`root`、`generation`、`identity`），按与 `SessionList` 一致的 Gate 范围过滤。
- **`RpcCall::ObserveOverview`** → 初始 `SyscallReply::Ack`，随后持续推送 **`RpcFrame::Overview(Box<OverviewEvent>)`**：
  ```rust
  #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
  pub enum OverviewEvent {
      Snapshot(OverviewSnapshot),
      WorkspaceUpdated(WorkspaceRegistration),
      WorkspaceRemoved(WorkspaceId),
      SessionUpdated(SessionRecord),
      ProcUpdated(ProcRecord),
      HostUpdated(HostProfile),
      ResyncRequired,
  }

  #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
  pub struct OverviewSnapshot {
      pub local_host: HostId,
      pub hosts: Vec<HostProfile>,
      pub workspaces: Vec<WorkspaceRegistration>,
      pub sessions: Vec<SessionRecord>,
      pub procs: Vec<ProcRecord>,
  }
  ```
  - 首次建连即发一份一致的 `OverviewEvent::Snapshot`，后续增量事件经有界通道扇出，慢消费者收到 `ResyncRequired` 后自动重连刷新。

### 2.2 `ProcAction::Command` 有界截尾输出
- 在 `octoii_core::ProcAction::Command` 增补两个可选字段（预发布零历史包袱，保持 `PROC_ENTRY` `0x0003` v1）：
  ```rust
  Command {
      label: String,
      command: Option<String>,
      state: ExecState,
      exit_code: Option<i32>,
      #[serde(default)]
      output_tail: Option<String>,           // 写端强制截尾：<= 40 行且 <= 4 KiB（UTF-8 边界）
      #[serde(default)]
      output_artifact: Option<ArtifactLink>, // 完整日志按需 BLAKE3 拉取
  }
  ```

### 2.3 `EntryBody::Message` 附件显式关联
- 在 `octoii_core::EntryBody::Message` 增补 `attachments: Vec<ArtifactLink>`（`#[serde(default)]`）：
  ```rust
  Message {
      role: MessageRole,
      markdown: String,
      #[serde(default)]
      attachments: Vec<ArtifactLink>,
  }
  ```
  - 用户通过 `SendAttachments` 发送图片/文件时，落盘的 User `ProcEntry` 直接携带对应的 `ArtifactLink`（图片可由 `ArtifactLink` 渲染于气泡上方，纯文件且 `markdown.is_empty()` 直接呈紧凑文件行，零 Markdown 正则解析）。

### 2.4 `Synced Home` 客户端控制面读写 & 统一交互响应
- **`Syscall::SyncedHome(SyncedHomeRequest)`** → **`SyscallReply::SyncedHome(SyncedHomeReply)`**：
  - 复刻 RFC-0014 `files/v1/*` 路径合法性、`MAX_SYNCED_FILE_BYTES`（256 KiB）纯 UTF-8 校验与 32 MiB 配额：
    ```rust
    pub enum SyncedHomeRequest {
        List { prefix: Option<String> },
        Read { path: String },
        Write { path: String, content: String, expected_rev: Option<u64> }, // CAS 防覆盖
        Delete { path: String, expected_rev: u64 },
    }
    pub enum SyncedHomeReply {
        Entries(Vec<SyncedHomeEntry>), // { path, rev, updated_at_ms, updated_by, size_bytes, is_conflict }
        File(SyncedHomeFile),          // { entry, content }
        Written(SyncedHomeEntry),
        Deleted,
    }
    ```
  - 仅限已认证人类操作员调用（Agent 继续通过本地 `~/.octoii/home/` 文件工具访问，不新增 Agent 专用 Syscall）。
- **统一交互响应 `Syscall::RespondInteraction`**（覆盖 `Question` 与 `SecretRequest`，与现有 `ReviewApproval / DecideApproval` 互补）：
  - `Question` 回传纯文本/选项答案；
  - `SecretRequest` 载荷必须用 `ZeroizeOnDrop` 类型（`Debug` 打印 `[redacted]`），严格限定人类已认证边界，绝不落盘进 `ProcEntry` 日志或事件索引。

---

## 3. `octoii-host::app` 无头应用模型契约

`crates/octoii-host` 新增 `pub mod app`，作为全端 UI（macOS / iPadOS / iOS / Android）唯一消费入口；既有底层模块（`live_entries`、`terminal`、`config_watcher`、`settings_backend`）收敛为其内部构建块。

### 3.1 模块拓扑

```text
crates/octoii-host/src/
├── runtime.rs              # 纯共享 Tokio 执行器（已卸除 PlatformAdapter）
├── live_entries.rs         # 单 Proc 有界 EntryTimeline（复用）
├── terminal/               # VT100 TerminalPresentation + Observer/Control（复用）
├── config_watcher.rs       # 配置订阅（复用）
├── session_host.rs         # 低层 UDS RPC 适配（复用，供 LocalDaemonBackend 使用）
├── settings_backend.rs     # 低层 Settings/Service 适配（复用，供 LocalDaemonBackend 使用）
└── app/
    ├── mod.rs              # AppHost 统一门面 + 引用计数句柄池
    ├── backend.rs          # AppBackend trait + ConnectivityState + BoxFuture
    ├── local_backend.rs    # LocalDaemonBackend（macOS/Linux UDS）
    ├── fixture_backend.rs  # FixtureBackend（纯内存确定性驱动，供 UI 精雕与 octara-inspect）
    ├── overview.rs         # OverviewStore（扁平关系 + By Host / By Workspace + Focused + 0ms Filter）
    ├── session.rs          # SessionHandle（Proc 树 + Mailbox + ActionDock + 轻 read_worktree_diff）
    ├── timeline.rs         # ProcTimelineHandle（dispatch_id 确定性折叠 Turn / RunFold / Steps）
    ├── diff.rs             # 纯函数 PatchDocument / parse_unified_patch（无状态、零订阅）
    ├── settings.rs         # SettingsStore（Hosts / Peers / Preferences / Synced Home）
    ├── local_state.rs      # 本机轻状态（last_read_seq / pinned / collapsed_workspaces）
    └── live_activity.rs    # LiveActivityProjector（纯函数、显式 now_ms、严格零明文）
```

### 3.2 `AppBackend` trait（传输无关抽象）

所有上层 Store 与 Handle 只面向 `Arc<dyn AppBackend>`，彻底解耦桌面 UDS、iOS 远端同步与研发测试 Fixture：

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectivityState {
    Live,
    SyncedOffline,
    Degraded { retry_in_ms: Option<u64> },
}

pub trait AppBackend: Send + Sync + 'static {
    fn connectivity(&self) -> watch::Receiver<ConnectivityState>;

    // 1. Overview & Navigation
    fn observe_overview(&self) -> HostFuture<OverviewFeed>;
    fn create_session(&self, workspace: WorkspaceId, title: String) -> HostFuture<SessionRecord>;
    fn spawn_proc(&self, session: SessionId, spec: SpawnRequest) -> HostFuture<ProcRecord>;
    fn stop_proc(&self, target: ProcRef, cascade: Cascade) -> HostFuture<Vec<ProcInstance>>;

    // 2. Proc Transcript, Input & Detached Inbox Fallback
    fn observe_entries(&self, target: ProcInstance, after: Option<u64>) -> HostFuture<EntryStream>;
    fn read_entries_before(&self, target: ProcInstance, before_seq: u64, limit: u16) -> HostFuture<EntryPage>;
    fn send_message(&self, target: ProcInstance, text: String, attachments: Vec<ComposerAttachment>) -> HostFuture<SendOutcome>;
    fn cancel_turn(&self, target: ProcInstance, dispatch: DispatchId) -> HostFuture<()>;
    fn fork_session(&self, session: SessionId, title: String, spec: SpawnRequest) -> HostFuture<SessionRecord>;
    fn configure_proc(&self, target: ProcInstance, work: WorkMode, access: AccessMode) -> HostFuture<()>;
    fn proc_model(&self, target: ProcInstance, selection: Option<ModelSelection>) -> HostFuture<Option<ModelInfo>>;

    // 3. Approvals, Interactions & Config Review
    fn review_approval(&self, ticket: String) -> HostFuture<ApprovalRequest>;
    fn decide_approval(&self, ticket: String, approved: bool, review_digest: [u8; 32]) -> HostFuture<()>;
    fn respond_interaction(&self, request_id: String, response: InteractionReply) -> HostFuture<()>;
    fn observe_config(&self, workspace: Option<WorkspaceId>) -> HostFuture<ConfigStream>;
    fn approve_workspace_config(&self, workspace: WorkspaceId, digest: [u8; 32]) -> HostFuture<ConfigSnapshot>;

    // 4. Artifacts, Mailbox, Light Diff & PTY
    fn read_artifact(&self, session: SessionId, pointer: ArtifactPointer) -> HostFuture<Vec<u8>>;
    fn read_mailbox(&self, target: ProcInstance, include_mailbox: bool) -> HostFuture<ProcReadReply>;
    fn read_worktree_diff(&self, target: ProcRef) -> HostFuture<WorktreeDiff>;
    fn observe_session_health(&self, session: SessionId) -> HostFuture<SessionHealthStream>;
    fn observe_terminal(&self, target: ProcInstance) -> HostFuture<TerminalObserverHandle>;
    fn control_terminal(&self, target: ProcInstance) -> HostFuture<TerminalControlHandle>;

    // 5. Settings & Synced Home
    fn settings_request(&self, request: SettingsRequest) -> HostFuture<SettingsReply>;
    fn synced_home(&self, request: SyncedHomeRequest) -> HostFuture<SyncedHomeReply>;
}

/// 统一表示在线直发与离线 Detached Inbox 入队，UI 无需区分两种发送链路。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SendOutcome {
    Live(SendReceipt),
    QueuedOffline { dispatch_id: DispatchId },
}
```

> **三种实现定位**：
> - `LocalDaemonBackend`（Stage H2）：直接基于现有 `OctoiiClient` UDS 落地，供 macOS / Linux 桌面端真机联调；
> - `FixtureBackend`（Stage H2）：纯内存确定性状态机，支持一键切换 Light/Dark 演示数据、模拟流式吐字、`Blocked` 审批、多子 `Proc`、PTY 输出与 `SyncedOffline` 态，供 `octoii-ui` 开发与 `octara-inspect` 回归测试；
> - `RemoteSyncBackend`（Stage H5）：iOS 移动端通过 Siphon 本地加密只读卷提供 0ms 离线快照 + 远端认证控制通道提供实时流，断网时 `send_message` / `decide_approval` 自动降级写入 Session 的 Detached `InboxEntry` 并返回 `QueuedOffline`。

### 3.3 `AppHost` 统一门面与并发句柄池

`AppHost` 是 `octoii-ui` 唯一持有的根控制器，采用 **按 key 弱引用计数（`Weak`）复用句柄**：

```rust
pub struct AppHost {
    runtime: Arc<HostRuntime>,
    backend: Arc<dyn AppBackend>,
    overview: Arc<OverviewStore>,
    settings: Arc<SettingsStore>,
    sessions: Mutex<BTreeMap<SessionId, Weak<SessionHandle>>>,
    timelines: Mutex<BTreeMap<ProcInstance, Weak<ProcTimelineHandle>>>,
    terminals: Mutex<BTreeMap<ProcInstance, Weak<TerminalHandle>>>,
}
```

- **零布局限制**：无论 iPhone 打开 1 个 Session，还是 macOS 桌面通过 Ghostty/Rex 式自由分屏同时展示 6 个窗格（甚至多个窗格同时观察同一 Session 的对话流 + Diff + PTY），同一资源只建 1 条底层订阅流；最后一个引用释放后自动退订清理。

### 3.4 `OverviewStore`：扁平关系真源 + 纯函数视图投影

```rust
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OverviewState {
    pub local_host: Option<HostId>,
    pub connectivity: ConnectivityState,
    pub hosts: BTreeMap<HostId, HostProfile>,
    pub workspaces: BTreeMap<WorkspaceId, WorkspaceRegistration>,
    pub sessions: BTreeMap<SessionId, SessionRecord>,
    pub procs: BTreeMap<ProcId, ProcRecord>,
    pub local: LocalUiState, // 本机轻状态：pinned, last_read_seq, collapsed_groups
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GroupBy {
    #[default]
    Host,
    Workspace,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OverviewQuery {
    pub group_by: GroupBy,
    pub focused_only: bool,
    pub filter_text: String,       // 0ms 纯内存匹配 Host / Workspace / Session 标题
    pub host_filter: Option<HostId>,
    pub status_filter: Option<SessionFilterKind>, // Blocked | Running | HasChanges
}
```

- **纯函数投影 `project_overview(&OverviewState, &OverviewQuery) -> Vec<OverviewGroup>`**：
  - **`By Host` 归属规则**：每个 Session 取其根/主活跃 `Proc` 所在 `HostId`（若无 Proc 则归入 `local_host`）；若 Session 内存在跨机子 `Proc`，行模型携带 `remote_hosts: Vec<HostId>` 供微徽标提示。
  - **`By Workspace` 归属规则**：严格按 `SessionRecord.workspace` 一级分组，行内附 `primary_host_label`。
  - **`Focused` 关注谓词**（与 RFC-0016 §1.2 一致）：保留满足任一条件的 Session——① 任一 `Proc` 处于 `Blocked` / `NeedsHandoff`；② 存在 `Starting` / `Running` `Proc`；③ 存在未审阅代码改动标记；④ 未读完成进展或 `pinned`；过滤后保持当前 `GroupBy` 分组层级并自动隐藏空组。
  - **单钴蓝角标规则（`needs_attention_dot: bool`）**：仅在 `Blocked` 或未读完成态为 `true`；运行中为 `false`（行右静默 `···`）。
  - **本地轻状态（`LocalUiState`）**：一期本地持久化 `pinned_sessions: BTreeSet<SessionId>`、`last_read_seq: BTreeMap<ProcId, u64>`、`collapsed_groups: BTreeSet<String>`，预留未来平滑升入 `Preferences` 跨端同步的接口。

### 3.5 `SessionHandle`（单 Session 协调与轻 Diff）

对任意打开的 `SessionId`，聚合：
- **`procs: Vec<ProcRecord>`** 及派生树结构 `ProcTreeView`（父子层级、`depth`、自治子 Proc 判定 `is_autonomous_child`）；
- **`action_dock: ActionDockSnapshot`**：
  - `sticky_plan: Option<PlanSummary>`（从活跃 Proc 最新 `EntryBody::Plan` 投影）；
  - `child_approvals: Vec<ChildApprovalItem>`（自动收集同 Session 内处于 `Blocked` 的非当前焦点子 `Proc`）；
  - `prompts: Vec<DockPrompt>`（按序分页承接当前焦点 Proc 的 `Approval` / `WorkspaceConfigReview` / `Question` / `SecretRequest`，携带 `review_digest` 与 `requires_biometrics`）；
  - `read_only_subproc: Option<SubProcBarInfo>`（焦点为运行中的自治子 `Proc` 时非空）。
- **`health: SessionHealthView`**（`Healthy` / `Degraded` / `FenceLost`）与 `recover_writer()` 动作；
- **轻 Diff（无状态按需调用）**：
  - `async fn read_worktree_diff(&self, target: ProcRef) -> Result<PatchDocument>`：直调 `backend.read_worktree_diff`，经纯函数 `parse_unified_patch` 输出 `PatchDocument { base, branch_hint, files: Vec<PatchFile>, total_additions, total_deletions }`；
  - `async fn read_delivery_patch(&self, delivery: &WorktreeDelivery) -> Result<PatchDocument>`：按需拉取 `delivery.patch_artifact` 并走同一解析器。

### 3.6 `ProcTimelineHandle`（确定性 `Turn / RunFold` 折叠器）

直接包装既有 `EntryTimeline`，向 UI 暴露纯值快照 `TimelineSnapshot`：

```rust
pub struct TimelineSnapshot {
    pub target: ProcInstance,
    pub connection: EntryConnection,
    pub active_turn: Option<DispatchId>,
    pub has_older_entries: bool,
    pub turns: Vec<TimelineTurn>,
    pub queued_offline: Vec<QueuedOfflineItem>, // 来自 Detached Inbox PendingIntent
}

pub struct TimelineTurn {
    pub id: TurnKey,                    // DispatchId 或 RunId
    pub user: Option<UserPromptView>,   // { markdown, attachments, timestamp_ms }
    pub work: Option<TurnWorkView>,     // Working { started_ms, active_steps } | Settled(RunFoldView)
    pub assistant_markdown: String,     // 供 octara-markdown 直接流式渲染
    pub assistant_timestamp_ms: Option<u64>,
    pub artifacts: Vec<ArtifactLink>,
    pub checkpoint: Option<String>,
}

pub struct RunFoldView {
    pub duration_ms: Option<u64>,
    pub step_count: usize,
    pub additions: u32,
    pub deletions: u32,
    pub steps: Vec<TimelineStep>, // Thought | Explored | Edited(PatchFile) | Command(tail<=40) | ToolCall | Subagent
}
```

- **确定性规则**：按 `dispatch_id`（无 `dispatch_id` 时按 `EntryKey.run_id`）聚合同一回合的 User Prompt、中间工作项与 Assistant 回复；`Command.output_tail` 在投影层再做一次 `<= 40` 行安全截尾兜底，确保长日志绝不撑爆渲染视口。

### 3.7 `SettingsStore` & `LiveActivityProjector`
- **`SettingsStore`**：统一管理 `SettingsStatus`（含 `PeerSettings` / `PeerPath(rtt_ms)` / `Models` / `Providers`）、配对 Review/Decide 状态机、`Preferences`，以及 `Synced Home` 目录树与 `MEMORY.md` 预算统计（实时计算当前行数 / 150 行上限与字节数 / 8 KiB 上限，高亮冲突副本 `*.conflict-*`）。
- **`LiveActivityProjector`**：纯函数 `project_live_activity(&OverviewState, now_ms: u64, hide_titles: bool) -> Option<LiveActivitySnapshot>`：
  - 仅在存在运行 `> 10_000 ms` 的活跃 `Proc` 或任意 `Blocked` 时激活；全部结项后保留 `Ready` 态最多 `300_000 ms`（5 分钟）自动返回 `None`；
  - 严格零明文敏感信息，仅包含非敏感枚举状态、截断 `<= 32` 字符标题（可隐藏）与 `octoii://` 深链。

---

## 4. 全端布局映射（`octoii-ui` 如何消费同一套 Headless 模型）

| 形态 | 导航与布局（纯 `octoii-ui` 状态） | 消费的 `octoii-host::app` 句柄 |
| :--- | :--- | :--- |
| **iPhone (`Compact`)** | 单首页（`By Host / By Workspace` + 底部 `[⚙]` `[🔍\|≡]` `[👁]`）→ 推入单 Session（Timeline + Action Dock + P0 Composer + 方案 A 微胶囊）→ 原生 Sheet（`Proc` 树 / 2×2 / 轻 `PatchView` / Settings） | `OverviewStore` + 1× `SessionHandle` + 1× `ProcTimelineHandle`（或 `TerminalHandle`）+ `LiveActivityProjector` |
| **iPadOS (`Regular`)** | 原生分栏侧边栏 + 主舞台 + 可选双栏 / Sheet / 2×2 | 同上（支持多句柄并发） |
| **macOS Desktop (`Regular`)** | 可折叠毛玻璃侧边栏（同构 `OverviewStore` + `⌘K` 0ms 模糊跳转）+ **Ghostty/Rex 式不受限任意横纵分屏 + Pane Zoom (`⌘⇧⏎`) + 标签页 (`⌘T`) + 可选多窗口 (`⌘N`)** + 独立原生 Settings 窗口 (`⌘,`)；每个叶子窗格持轻量 `PaneContent::{Thread, Terminal, Diff, ProcTree}` | `OverviewStore` + N× `SessionHandle` / `ProcTimelineHandle` / `TerminalHandle`（引用计数自动去重复用）+ `SettingsStore` |

---

## 5. 分阶段实施顺序与验收门禁

明确切分「底座/搭壳子」与「UI 视觉精雕」的边界，避免互相阻塞：

- **Stage H1（底层瘦身 + 最小协议增量，无 UI 依赖）**：
  - 执行 §1 三项瘦身（`FileEdit` 瘦身、删 `SearchEntries`、卸 `PlatformAdapter`）；
  - 落地 §2 四处最小增量（`WorkspaceList` + `ObserveOverview`、`Command.output_tail`、`Message.attachments`、`SyncedHome` 读写 + `RespondInteraction`）；
  - 补全 Daemon / Protocol / Client 单元测试。
- **Stage H2（`octoii-host::app` 完整无头模型）**：
  - 落地 `AppBackend`、`AppHost` 句柄池、`OverviewStore`、`SessionHandle`、`ProcTimelineHandle`、`parse_unified_patch`、`SettingsStore`、`LiveActivityProjector`；
  - 落地 `LocalDaemonBackend` 与 `FixtureBackend`（附全链路确定性单测）。
- **Stage H3（`octara 0.8.0` 工程壳与门禁升级）**：
  - 引入 crates.io `octara 0.8.0` 家族，建立 `crates/octoii-ui` 极简模块骨架、`apps/octoii-ios` 与 `apps/octoii-desktop` 极薄启动壳；
  - 升级 `tools/check_layers.py`（放行 `octoii-ui` / `octoii-ios` / `octoii-desktop`，继续严守所有无头层零 `octara`、零 OS FFI、零 `octoii-browser-*`、零内核 `memory` CRUD 与 `--slice3-exit`）。
- **Stage H4（全端 UI 与交互精雕，由主线程主导）**：
  - 基于 `FixtureBackend` + `LocalDaemonBackend` 逐屏落地 `Quiet Instrument v1`（iOS 首页 / Thread / 语音 Composer / 轻 Diff / Proc 树 / Settings，以及 macOS 无限制分屏工作台），通过 `octara audit --json` 与亮/暗双色视觉回归验收。
- **Stage H5（移动端远端通道与系统扩展）**：
  - 落地 `RemoteSyncBackend`（Siphon 本地只读卷 + 远端认证控制通道 + Detached Inbox 离线降级）、iOS `OctoiiLiveActivityExtension` / `OctoiiNotificationServiceExtension` 与真机验收。

### 强制验收门禁
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --locked`
- `cargo check -p octoii-host --target aarch64-apple-ios`（Stage H3 起加入 `-p octoii-ui`）
- `python3 tools/check_layers.py --slice3-exit`
- `FRAME_REVISION = 1`，严禁触碰冻结文件与引入任何 `octoii-browser-*` 依赖。
