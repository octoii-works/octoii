# RFC-0008：跨 Agent 记忆、零心智多机网状互联、移动端与统一扩展面规格（Phase 5B–5C）

> 内核专用 Memory CRUD 已按 [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md) 移除。Schedule 与无头宿主的底座见 [RFC-0011](0011-non-ui-architecture-overhaul.md)。

- **状态**：Accepted（Phase 5B–5C 架构总纲）
- **日期**：2026-12-06
- **前置基线**：`main` `ede80a8`（PQC-3 + M3A `octara 0.7.0` 单壳 + RFC-0006 + RFC-0007）
- **关联文档**：[RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0002](0002-siphon-slimming-and-state-store.md) · [RFC-0006](0006-unified-shell-and-directives.md) · [RFC-0007](0007-browser-and-headless-operations.md)

---

## 0. 核心原则

1. **零兼容、零遗留、零垫片**：所有新能力直接建在现有 `Volume::Memory`、`Volume::Catalog`、`octoii-tunnel`（`X25519MLKEM768`）、`octoii-script`（QuickJS-NG + `swc_ts_fast_strip`）、`octoii-ui::model` 与 `Gate` 之上，不引入平行存储引擎、向量数据库或重型插件框架。
2. **默认零打扰、零云端强依赖**：Memory 写入默认免人工审批；局域网与 Tailscale/WireGuard 场景默认 100% 点对点直连不经过 Cloud；移动端默认沿用轻量非生物识别确认。

---

## 1. 跨 Agent 记忆与知识共享（`Memory`）

基于现有 Siphon E2EE 加密卷 **`Volume::Memory`**（`LastWriteWins`，天然跨 Mac / Windows / Linux VPS / iOS 同步），采用 **“可审计结构化条目 + 两阶段目录索引 + 零向量库”** 模型。

### 1.1 唯一数据结构：`MemoryNote`
```rust
pub struct MemoryNote {
    pub id: String,              // 语义短键，如 "rule.zero-compat" / "pitfall.siphon-lock"
    pub scope: MemoryScope,      // Global | Repo(git_fingerprint) | Workspace(WorkspaceId)
    pub pinned: bool,            // true = 启动自动内联正文；false = 仅进 1 行目录按需读取
    pub title: String,           // 一句话标题
    pub body: String,            // 精炼 Markdown 正文（单条硬上限 2 KiB）
    pub tags: Vec<String>,       // 自由分类标签（不设僵硬 NoteKind 枚举）
    pub updated_by: NoteAuthor,  // Human | Proc(ProcInstance)
    pub updated_at_ms: u64,
    pub last_hit_at_ms: u64,
}
```
- **3 层正交作用域**：
  - `Global`：跨项目个人偏好与通用原则；
  - `Repo(git_fingerprint)`：按规范化 Git 远端/首提交指纹绑定，确保 Mac、Windows 与 VPS 哪怕磁盘路径不同也自动共享同一份仓库知识；
  - `Workspace(WorkspaceId)`：绑定单机局部环境约定；
  - Session 内临时草稿走现有 `StoreKey::Scratch` / `Artifact`，绝不污染长期 `Volume::Memory`。

### 1.2 两阶段检索与零打扰自治理
1. **两阶段注入（零 Embedding / 零向量库）**：
   - 启动任意驱动（`Builtin` / `Direct` / `Acp`，严守零 Hook 不修改外部代理配置文件）时，仅注入当前 `Global + Repo/Workspace` 中 `pinned == true` 的正文（硬上限如 Global ≤ 10 条）+ 其余条目的 1 行目录 `- [id] title (tags)`（总索引预算 < 800 tokens）；
   - 按需使用 `octoii memory get <id>` 或纯本地轻量关键词/BM25 检索 `octoii memory search <query>`，100% 离线、微秒级、可审计；不同厂商模型跨机无缝共享同一份记忆。
2. **默认免人工审批 + 4 条静默自治理机制**：
   - 授权 Agent 直接 `octoii memory set <id>` 立即生效（`Gate` 区分 `ReadMemory` 与 `WriteMemory`，只读子 Proc 不可写）；
   - **语义 `id` 幂等覆盖**防重复；
   - **硬预算倒逼精炼**（单条 ≤ 2 KiB、Global ≤ 64 条、单 Repo ≤ 128 条、`pinned` 硬上限防撑爆首屏 token）；
   - **凭证自动绝缘**（写入前扫描私钥头、`sk-`、`ghp_`、`Bearer` 等疑似凭据，命中即拒写并引导存入 `Volume::Secrets`）；
   - 记录 `updated_by` 与 `last_hit_at_ms`，支持事后一眼审阅/回滚，长期零命中条目自动沉底归档。
3. **极简命令面**：`octoii memory list / search / get / set / rm`（桌面与移动端亦可直接以 `DocBlock` 浏览编辑）。

---

## 2. 零心智多机网状互联（Host Mesh、自动安装与跨机调度）

### 2.1 极简入网（10–30 秒）与一键热升级
1. **Linux VPS 本地一行引导安装 + 入网**：
   ```bash
   octoii peer bootstrap ssh://ubuntu@1.2.3.4 --name vps-tokyo --ceiling auto
   ```
   - 探测远端 OS/架构 → 拉取静态编译**无头单二进制 `octoii`**（零桌面 GUI/WebKit 依赖、零 Rust/Node 运行时，强制校验内置 Ed25519 发布签名与 SHA-256，绝不裸跑 `curl | sh`；远端无公网时由本地经 SSH 推送已验签二进制）→ 自动执行 `octoii init` + `octoii daemon install`（`systemd --user` + `linger` + `systemd-creds`）→ 下发一次性短 `invite` 完成 X-Wing Roster 与 `ExecPeerGrant` 登记 → 切入 `octoii-tunnel` 验证通过后彻底不再依赖 SSH。
2. **其他个人 PC（Mac / Windows / Linux）与 iOS**：
   - `octoii peer invite` 生成 5 分钟过期一次性短码（iOS 扫二维码；未装 `octoii` 的 PC 一键复制验签安装+`join` 单行命令），双端核对 6 位 SAS 短码即入网；
   - 面向用户的常用命令收口为 `bootstrap / invite / join / list / status / upgrade / revoke`；
   - **只读访问**：具备授权的 Agent 可查询 `peer list`、`peer status` 和在线 `HostProfile`。
   - **变更授权**：本机人类可直接发起变更，配对保留 6 位 SAS，安装与升级校验发布签名和 SHA-256。具备管理资格的 Agent 发起 `bootstrap / invite / join / grant / route / upgrade / revoke` 时，Gate 返回带 `ticket_id` 的 `Blocked`（CLI 退出码 2）。`ApprovalTicket.review_digest` 绑定操作、目标和全部授权参数。`Auto` 与 `Full` 也需要审批，只读和无管理资格的 Proc 直接拒绝。
   - **审批主体**：仅人类通过宿主 `SecuritySurface` 或独立终端 `octoii proc approve <ticket>` 签发 `ApprovalReceipt`。宿主默认使用显式确认，开启生物识别时按 [RFC-0007 §2](0007-browser-and-headless-operations.md#2-轻量分层授权模型默认关闭生物识别) 验证。Agent 无签批权限。
3. **显式一键热升级 & 原子吊销**：
   - `octoii peer upgrade [host | --all]` 经已认证隧道验签替换二进制并优雅重启 `octoii-daemon`（依赖独立 `__term-holder`，活 PTY 任务不断；默认绝不后台静默偷升）；
   - `octoii peer revoke <host>` 原子撤销全部 `ExecPeerGrant`、切断活跃连接，并从 Siphon Roster 移除触发卷 `epoch` 轮换（前向保密）。

### 2.2 局域网 0 Cloud、Tailscale 原生支持与签名动态名片
每个 Host 在加密 `Volume::Catalog` 中发布经本机 Ed25519 签名的 `HostContact`：
```rust
pub struct HostContact {
    pub host_id: HostId,
    pub endpoints: Vec<EndpointCandidate>, // 自动含 LAN IP、Tailscale/WireGuard IP、公网候选、可选 Relay
    pub pinned_endpoint: Option<String>,   // 可选显式锁定如 "vps.tailnet.ts.net:41642"
    pub allow_relay: bool,                 // false = 100% 纯局域网/自组网，零 Cloud 通信
}
```
- **3 级并发竞速优先直连**：① 局域网 IP（含 mDNS/Bonjour 零配置发现）与 Tailscale / WireGuard 虚拟网卡直连（**0 Cloud、断外网仍完全可用**）→ ② 公网直连 / ICE 打洞 → ③ 官方或自托管 `octoii-relay` 加密兜底；
- 全链路维持应用层 `X25519MLKEM768` + `HostId` + `ExecPeerGrant` 零信任校验。

### 2.3 主 Agent 能力感知式跨机调度与 Windows 一等适配
- 每个入网 Host 同步极简 `HostProfile { host_id, name, os, arch, tags, repos, online, ceiling }`（含 `24x7 / gpu / docker / chromium` 等能力标签）；
- 个人 PC（Mac / Windows / Linux）上的主 Agent 可见在线设备能力清单，按需自动 `Lazy Auto-Connect` 并透明调度 `host/proc`、`host:port` 与 `host/artifact:<blake3>`；
- **轻重分离与未提交代码同步**：
  - 小日志/`ProcEntry` 走 Siphon 卷自动同步，大体积 `Artifact` 经 `octoii-tunnel` 按需拉取并按 BLAKE3 本地缓存；
  - 跨机派活支持 `--isolation worktree --sync-dirty`，将本机未提交 diff 打成轻量 Git Patch 经 PQC 隧道应用到目标机临时 Worktree，跑完再拉回 diff 审阅；
- **安全边界**：按设备设独立 `ceiling`（如 VPS 设为 `Auto`、家用台式机设为 `Ask`），且远端仅暴露受控工作区根目录，绝不暴露个人私密目录；
- **Windows 一等适配**：仅隔离 2 处极薄 OS 层（Named Pipe 替代 UDS、ConPTY + Windows 服务替代 POSIX PTY + `launchd/systemd`），上层全协议 100% 同构。

---

## 3. 移动端（iOS / iPadOS 随身控制台）

定位为 **口袋里的远程指挥台、随身审批器与真机预览器**（纯 `Client` + 轻量 Siphon 同步节点，绝不本地跑重开发进程），100% 复用 `octoii-ui` 的 `model / surface(doc·browser·scene) / picker / approval` 与 `octara 0.7.0` 默认主题行为。

### 3.1 紧凑克制的拇指热区布局与手势
1. **超薄无字纯图标底部栏（最大化主内容区与单手热区）**：
   - 摒弃传统高 83pt 带字不透明 Tab Bar，采用紧贴底部安全区、无文字、无硬分割线的**超薄单行纯图标栏**（3–4 个极简图标：`Radar / Sessions(主对话) / Hosts` + 可选快捷面板，选中项以柔和胶囊底托轻托）；
   - 底部栏紧挨悬浮大圆角 Composer 胶囊（左 `+` 拍照/相册/引用、中简洁占位、右语音麦克风），将高频切换与输入统一收进同一片低矮拇指热区（拉起软键盘时底部栏自动让位）；
   - 顶部仅保留极简悬浮圆钮（左抽屉 `Host → Workspace → Session`、中当前 Session 胶囊点击弹 `QuickPicker` 底部 `.sheet`、右快捷操作），正文通顶滚动并柔化渐隐，将 85%+ 屏幕空间完整留给主内容流。
2. **同一 `SplitTree` 的响应式投影**：
   - **iPhone 窄屏**：将当前 Session 的 `SplitTree` 自动拍平为**单全屏 Pane + 左右横滑切换**；
   - **iPad 宽屏**：自动恢复侧栏 + 桌面同款多窗格分屏 + 蓝牙外接键盘完整快捷键。
3. **移动端高频细节**：
   - **拍照 / 相册附图**：直传 `Artifact` 给 Mac / VPS 任意 Agent；
   - **PTY 按需极薄键盘附加条**：默认保持大屏只读视野，点进 PTY 才拉起附带 `Esc / Tab / Ctrl / 方向键 / Ctrl+C` 的薄条（接蓝牙键盘自动隐藏）；
   - **原生 `WKWebView` 端口预览**：直接经 `octoii-tunnel` 真机预览 VPS 上的 Web App；
   - **跨设备活跃接力（Handoff）**：同步各设备最近聚焦的 `(host, session)`，一键续看。

### 3.2 移动端系统工程红线
- **按需拉取**：Siphon 仅自动同步元数据、`Volume::Memory` 与活跃 `ProcEntry` 文本；大体积 `Artifact` 点开时再按需经隧道拉取并受本地 LRU 缓存上限约束；
- **零明文推送（APNs）**：VPS / Hub 仅向 APNs 发不含明文的加密唤醒载荷，由本地 `Notification Service Extension` 解密展示标题；无云/局域网模式关闭推送不影响开 App 秒同步。

### 3.3 移动端发起 Session 流程（零表单直发 × 3 级主 Host 路由）
1. **默认零表单直发（80% 场景）**：
   - 点底部主入口或 `+` 直接聚焦底部悬浮 Composer（打字 / 语音听写 / `+` 拍照附图），**不弹多栏配置表单**；
   - 默认路由遵循符合直觉的 **3 级优先级**：
     1. **首选**：用户指定的个人主力 PC / Mac（在线时直接落在该机，充分利用本地代码与工作环境）；
     2. **自动接棒**：在线 `24x7` VPS（当主力 PC 合盖离线时自动顶上；若任务强依赖主力机私有本地目录，则轻提示一键“暂存等主力机上线”）；
     3. **离线保底**：手机本地加密 Outbox（地铁断网或全机离线绝不丢话，列表立即标 `Queued`，一恢复网络自动投递）。
2. **一枚轻胶囊按需精准选目标（20% 场景）**：
   - 新建页 Composer 上方仅浮 1 行可点胶囊 `[ host · workspace ] [ mode ]`（从某 Workspace 点 `+` 自动继承，否则记忆上次）；点左侧弹底部 `QuickPicker` `.sheet`（含轻开关 `New worktree`），点右侧一步切 `RunMode` / 模型。
3. **原子提交，零空壳会话**：
   - 未发送即划走不创建远端 Session；点发送时以单次原子请求完成 `CreateSession + SpawnProc + FirstMessage`，弱网绝不留半残空会话；发起后在桌面端对应 Host 分组立即可见、无缝接盘。

---

## 4. 统一可编程扩展面（3 分层结构 + 模块化 `scripts/` + `Schedule`）

全系统按“谁读写、是否跨设备同步”切为极简 **3 层**，普通用户甚至无需编写一行 TS；所有编程扩展统一跑在现有 `octoii-script`（QuickJS-NG + `swc_ts_fast_strip`）有界沙箱内，绝不引入多套配置 DSL 或重型插件市场：

### 4.1 极简 3 分层（告别千行单文件 `init.ts`）
| 层级 | 内容 | 存储位置 | 变更与同步方式 |
|---|---|---|---|
| **1. 数据与状态（默认 95% 场景）** | 基础偏好（默认模型、默认 `ProcBudget`、`require_biometrics`）、**日常动态 `Schedule`**、Host Mesh、`Memory` | **`StateStore`（Siphon 加密卷）** | 桌面 UI / iOS 手机 / CLI 随时安全读写，**自动跨设备 E2EE 同步** |
| **2. 声明式角色（一角色一文件）** | 可复用 Agent 人设（Frontmatter 含 `driver / model / access_mode / budget / isolation / tags`，正文为 Markdown 指令） | `~/.octoii/agents/*.md`（及仓库内 `.octoii/agents/*.md` 只读角色） | 人类 / Git 团队共享，经 `octoii proc spawn --profile <name>` 调用 |
| **3. 编程式扩展（模块化按需拆分）** | 自定义 `ActionMeta`（带 `BindingSource::UserConfig { line }`）、自定义 `QuickPicker`、复杂快捷键编排、复杂 0-Token 预检脚本 | **`~/.octoii/scripts/init.ts`** + 自动生成 `octoii.d.ts` | 支持标准相对路径 ES `import './*.ts'`（严格限定在 `scripts/` 内，逐个过 `swc_ts_fast_strip`，零 npm / 零打包器） |

### 4.2 Agent 自主维护脚本与热重载安全闭环
- **Octoii Agent 可以自己编写和修改 `~/.octoii/scripts/*.ts`**（如用户口头要求“帮我加个快捷键”或“写个夜间 VPS 巡检预检脚本”）；
- **双保险安全闭环**：
  1. **轻量 Diff 显式确认**：修改 `~/.octoii/scripts/*.ts` 走标准轻量 `ApprovalAuth::Confirm`（展示红绿 Diff 后人类一键/⌘↩放行，既让用户指挥 Agent 改配置无比顺滑，又彻底挡住恶意仓库 Prompt Injection 静默埋持久化后门）；
  2. **Check-then-Swap Last-Known-Good**：任何修改生效前先经 `octoii config check`（`swc_ts_fast_strip` + 沙箱干跑校验），失败则保留上一份可用配置运行并展示非阻断诊断条，绝不使壳子或 daemon 失效。

### 4.3 定时与事件触发器（`Schedule`）
依托现有事务型闹钟底座（`StoreKey::Alarm → Outbox → ReadyDelivery` + `Capability::Schedule`），将日常提醒、周期巡检、Agent 自动等待与 Webhook 统一为单一模型：

```rust
pub struct Schedule {
    pub id: ScheduleId,
    pub title: String,
    pub enabled: bool,
    pub host: HostId,           // 执行机（不依赖本机目录的 24x7 任务默认路由至在线 24x7 VPS）
    pub trigger: Trigger,       // Once | Interval | Calendar(含时区/兼容5段Cron) | Event(ProcDone/Blocked/Webhook)
    pub target: ScheduleTarget, // Notify(0-Token) | Wake(ProcRef, fresh) | Spawn / Script(ts_source)
    pub policy: SchedulePolicy, // Misfire + Overlap + max_runs/TTL 配额
}
```
1. **3 档轻重目标（拒绝简单提醒烧 Token）**：
   - **`Notify { title, body }`（0 Token）**：纯日程提醒直推本地通知与手机零明文 APNs，零 LLM 成本；
   - **`Wake { target: ProcRef, message, fresh }`**：唤醒已有 `Proc`（或加 `fresh: true` 原地清上下文复用槽位）；
   - **`Spawn / Script`**：支持先跑 **0 Token 的 Stripped TS 预检脚本**检查健康/接口/diff，**仅在真发现异常时才在脚本内调 `proc.spawn` 唤醒 LLM**。
2. **`SchedulePolicy` 工程护栏**：
   - **合盖/离线补发（`MisfirePolicy`）**：`Interval` 默认 `Skip`（不积压连发）、`Calendar` 默认 `CoalesceOnce { max_age_ms }`、`Once` 提醒默认 `FireImmediately`；若 Mesh 内有 `24x7` VPS，默认托管至 VPS 执行以彻底免疫笔记本合盖；
   - **防叠罗汉（`OverlapPolicy`）**：默认 `SkipIfRunning`，可选 `QueueOne` / `CancelPrevious`；
   - **防 AI 永动机失控**：子 Proc 默认禁止创建周期定时任务；根 Agent 创建的周期任务默认受最小间隔地板（≥ 60s）、`max_runs / TTL` 与 `ProcBudget` 约束；Webhook 载荷强标为不可信输入并配去重/合并窗口；
   - **静态与动态统一管理**：无论存放在 `StateStore`（经对话/CLI `octoii schedule create`）还是声明在 `scripts/`（带 `source: Script` 标记），均在同一 `octoii-daemon` 调度循环运行，并统一支持 `octoii schedule list / pause / run / rm`。

### 4.4 定时任务入口、管理 UI 与触发呈现
坚持“平时隐身零打扰、用时一步直达、绝不新增顶栏按钮或手机一级 Tab”的克制原则，全部复用 `DocBlock / Peek / QuickPicker / Radar`：
1. **创建入口**：
   - **主入口**：任意对话中自然语言直说或 `/schedule`，创建后在消息流内联呈现紧凑状态卡（`时间 · 类型 · Host · [立即试跑] [管理]`，点管理直接右侧滑出 `Peek`）；
   - **手动表单**：`⇧⌘P`（`schedule.new`）或列表 `+` 弹出极简 4 行表单（类型 / 频率胶囊 `一次·每天·工作日·每 N 分钟`，Cron 折叠隐藏 / 执行 Host 自动预填 / 内容）；`scripts/schedules/*.ts` 中声明的任务自动纳管并带 `script` 轻标。
2. **管理入口**：
   - **桌面端**：`⇧⌘P` 打开 `Schedules`（默认右侧 `Peek` 抽屉，可提升为 Pane）；仅当存在 ≥ 1 条任务时，在 `Sidebar` 最底端收口一行极轻锚点 `⏰ Schedules · N`，绝不破坏顶栏 3 按钮与侧栏三层骨架；
   - **移动端**：收口在 `Hosts / 工具` 页顶部与 `Radar` 顶部轻量胶囊，进入单屏高密度列表（状态点 + 标题 + 下次触发与 Host + 一键开关 Toggle + 详情含 `Run Now` 与最近 10 次运行记录）。
3. **触发后呈现（零刷屏、零轰炸）**：
   - `Notify`（0-Token 提醒）仅弹本地/手机通知并在来源会话记一条轻回执，绝不新建空 Session；
   - `Wake / Spawn` 周期任务默认 **1 条 `Schedule` 复用 1 个专属 Session**，每次触发按 `--fresh` 起干净上下文，绝不每天刷出几十个同名标签页；
   - 0-Token 预检脚本返回正常时仅静默写入运行历史，零红点零弹窗；仅当真正产出报告（`Done`）、异常（`Error`）或需确认（`Blocked`）时才点亮 `Radar` 与推送通知。
