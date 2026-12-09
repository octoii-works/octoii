# RFC-0016：Octoii 移动端 UI 与 `octara 0.8` 原生跨端架构

- **状态**：Approved（按 Phase U1–U4 分阶段落地；二期 Browser Handoff 排在 U4）
- **日期**：2026-12-09
- **前置基线**：
  - [RFC-0011](0011-non-ui-architecture-overhaul.md)（`octoii-host` 无头控制器分层）
  - [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md)（去窗口化无头内核与全协议 `v1`）
  - [RFC-0012](0012-three-layer-extensibility-and-plugins.md)（`ToolRegistry` / CodeMode 审批 / 声明式 `Trigger`）
  - [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md)（多 Agent `Proc` 树 / `Mailbox` / `WorktreeDelivery`）
  - [RFC-0014](0014-synced-home-and-userland-memory.md)（`Synced Home` / `session.search` / 用户态记忆）
  - [RFC-0017](0017-headless-ui-host-model-and-protocol-deltas.md)（全端无头 `octoii-host::app` 模型、底层瘦身与最小协议增量）
  - `octara 0.8.0`（四原语核心 `Surface` / `Scene` / `NativeView` / `HostEffect`、`octara-native`、`octara-markdown`、`octara-modules`、`octara-bridge-build`）
- **取代范围**：彻底取代已归档至 [`archive/`](archive/README.md) 的 `RFC-0008 §3` 与 `RFC-0009 §6` 中基于 `octara 0.7.0` 纯自绘与“拍平桌面 `SplitTree` 横滑”的旧移动端设计方案。

---

## 0. 核心原则与设计铁律

1. **原生骨架 + GPU 内容画布（`octara 0.8` 混合一等架构）**：
   - 系统导航、列表、Sheet、弹出菜单与输入法控件 **100% 交由 `octara-native`** 映射至平台原生控件（iOS 18.4+/26 UIKit Liquid Glass、Android 14+ Vulkan）；
   - 高密度内容流（`octara-markdown` 结构化对话、虚拟化代码 Diff、实时语音波形、按需 `octara-tui` PTY）由 GPU 统一渲染，保持跨端单一代码真源（`crates/octoii-ui`）与 `octara.semantic/1` 可审计性。
2. **零 Tab Bar、零冗余看板、与桌面侧边栏完全同构**：
   - 不设独立 `Radar` 首页、不设 `Needs You` 聚合看板、不设厚重底部 Tab Bar；
   - **移动端首页就是 `Host → Workspace` 两级分组的 Session 列表**，通过底部拇指热区悬浮玻璃开关一键原地筛选「关注」会话，保持分组结构稳定、零心智切换成本。
3. **一期聚焦优先级（明确取舍）**：
   - **P0**：文字 + 语音双一等输入（同等流畅的原生输入法打字、连续听写进草稿、长按对讲机直发）+ 会话流内联防误触审批 + 多 Agent `Proc` 树切换；
   - **P1**：灵动岛 & 锁屏 Live Activity 长任务/待审批异步监工；
   - **P2**：面向 `WorktreeDelivery` 与 Agent 改动的轻量只读代码 Diff 浏览（`PatchView`）与手选 `Cite` 语音/文字批注；
   - **二期预留**：`octoii-browser v0.0.4+` 移动端 Browser Handoff（实时 Screencast 接管、Face ID `SecretFill` / `PasskeyAssert(External)`）保留清晰扩展位，不阻塞一期交付。
4. **安全与协议铁律（不可降级）**：
   - 移动端永远是轻量 `Client` + Siphon 加密同步节点，不在手机本地运行重开发进程；
   - 严禁滑动手势直接批准高危审批（必须显式操作 + 可选 Face ID `octara-modules::biometrics`，遵守 `SecuritySurface` `.sensitive()` 语义脱敏）；
   - APNs 推送与 Live Activity 载荷严格零明文敏感数据；大体积 `Artifact` 按 BLAKE3 按需拉取受本地 LRU 限制。

### 0.1 设计语言：`Quiet Instrument v1`（全端统一视觉与交互宪法）
确立 **「静谧精密仪器」** 为 Octoii 在 `octara 0.8.0`（iOS / iPadOS / macOS）的唯一设计语言，已拍板审美基调为 **冷靛灰双色温体系（统一 `~215°` 极低饱和度靛墨轴）+ 极致克制单色墨水 CTA + 底部纯 Proc 微胶囊簇**：

1. **无框通透（Zero-Line Glass Bleed）**：顶栏与底部 Dock **禁止绘制 `1px` 硬横线**，统一采用柔和边缘渐隐遮罩 + 原生 Liquid Glass 浮层，让正文与卡片在玻璃下方自然贯通；严格遵守真机硬件安全区（顶 `59pt` / 底 `34pt`）。
2. **严格材质三层律（无第 4 层）与校准色板（OKLCH 统一靛灰轴）**：
   - **`S0 · Canvas`（拒绝刺眼纯白/死黑）**：
     - **Light · Ice Merino**：正文画布 `#FAFBFC` / 分组底板 `#ECEEF2`；
     - **Dark · Abyssal Ink**：正文画布 `#0B1117` / 分组底板 `#080E15`（2×2 总览背板 `#000000`）。
   - **`S1 · Recessed Well`（零阴影、零粗描边）**：
     - 仅承接静态内容（用户 Prompt 气泡、代码块、行内 Diff、分组卡片、搜索框）：Light `#F2F4F8` / `#ECEEF2`（卡片 `#FAFBFC`），Dark `#12171D`（代码 `#0F141A`）。
   - **`S2 · Floating Glass`（悬浮液态玻璃）**：
     - 仅用于随时可交互的悬浮件（顶栏圆钮、Composer、底部拇指微胶囊、首页底部三件套、`[ Cite | Copy ]`、`Action Dock`）：Light `#F1F3F7`（`rgba(241, 243, 247, 0.88)`，激活内片 `#FAFBFC`，`0.5px` 描边 `rgba(34, 37, 42, 0.085)`）；Dark `#2C3137` / `#2C3139`（`rgba(44, 49, 57, 0.82)`，激活内片 `#44494F`，`0.5px` 顶部高光 `rgba(205, 211, 218, 0.12)`）+ 同心圆角（外圆角 = 内圆角 + 内边距）。
3. **95% 消色差墨水 + 5% 赚来的信号色与状态点律（零彩虹灯）**：
   - **墨水阶梯**：Light 主墨 `#22252A` / 次墨 `#6C7074` / 副标题 `#898C8F` / 时间戳 `#A2A3A4`；Dark 柔银主墨 `#CDD3DA` / 次墨 `#757B82` / 微墨 `#525962`。常态 UI（含空闲态 Composer 麦克风、引用胶囊、首页 `Blocked` 胶囊 `BG #DCDDDE · FG #49494A` / Dark `BG #232A33 · FG #CDD3DA`）一律保持冷静中性色；
   - **首页状态点单一色律（严禁在列表上铺红黄绿蓝彩虹点）**：
     - **未读 / 需关注角标圆点（唯一列表角标色）**：钴蓝 **`#086BEC`**（Dark `#2F81F7`），带与卡片同色微描边环，用于 `Blocked` 与未读 `Done` 行；
     - **运行中（Running）**：图标上**不加彩点**，仅在行右时间上方展示静默 **`···`**（`#898C8F` / `#757B82`）。
   - **会话内 / 灵动岛状态与 Diff 信号色**：
     - **Focus 蓝**（Light `#015EF1` / Dark `#2F81F7`）：关注快筛激活态、正在听写录音、Face ID 批准主操作、运行中脉冲与文本选区；
     - **Healthy / Tool Done 绿**（Light `#1A7F37` / Dark `#00C020`）：仅用于会话内工具完成点、已结算 `Proc` 健康点与测试通过；
     - **Attention 暖琥珀**（Light `#B45D09` / Dark `#FFAB01`）：仅用于会话内 `Action Dock` 审批卡、子 `Proc` 审批条与灵动岛待批态；
     - **Delta Diff 增删底色**：Dark 增删底色采用深苔绿 `#193020`（字 `#00C020` / `#3FB950`）与深酒褐 `#3E2326`（字 `#F85149`），Light 采用低饱和透色（字 `#1A7F37` / `#CF222E`）。
4. **排版即架构（4 档字阶 + 等宽数字）**：`Title (15–17pt Semibold)` / `Editorial Prose (15pt Regular, 1.55 行高)` / `Operational Micro (11.5pt Medium)` / `Code Mono (11–12pt)`；全部计时、行号、Diff 统计与步骤进度强制 `tabular-nums`。
5. **视觉精巧、热区慷慨 & 底部双层铁律**：
   - 全量使用统一线宽（`1.75px`）单色矢量 / SF Symbols，**零 Emoji 进 UI**；
   - 悬浮微胶囊视觉高度压至 `24pt`，通过透明 hit-slop 保障 `>= 36–40pt` 点击容错；
   - 底部拇指区**永不叠三层**（软键盘弹出或 `Action Dock` 显现时，底部悬浮拇指微胶囊平滑自动收起）。
6. **克制触觉与阻尼动效**：短促临界阻尼弹簧（`~220ms`，无卡通回弹）；触觉仅绑定物理状态跃迁（切 Proc 轻选、长按对讲机轻震、Face ID 审批成功确认）。

---

## 1. 信息架构与导航拓扑

### 1.1 自适应断点（一套 `octoii-ui` 覆盖全端）
- **`Compact`（iPhone / Android 竖屏）**：单首页分组 Session 列表（底层扁平 `hosts/workspaces/sessions/procs`，支持切换 `By Host` / `By Workspace`）→ 原生导航栈推入 Session 详情（支持原生边缘右滑返回 `BackNavigation`）→ 次级能力统一以原生档位 Sheet（`FitContent` / `Medium` / `Large`）承接。
- **`Regular`（iPad / 折叠屏展开 / macOS）**：左侧栏即为同款 `OverviewStore` 分组列表（支持 `By Host` / `By Workspace` + `[👁]` + 0ms 本地过滤），右侧遵循 **Ghostty / Rex 桌面端无限制自由布局**（任意横纵分屏 + Pane Zoom + 标签页 + 可选多窗口，每个叶子窗格可放 `Thread` / `Terminal` / `Diff` / `ProcTree`），全部作为纯客户端 `octoii-ui` 状态，共享 `octoii-host::app` 引用计数句柄池（详见 [RFC-0017](0017-headless-ui-host-model-and-protocol-deltas.md)）。

### 1.2 首页：分组 Session 列表 + 底部三件悬浮毛玻璃

```text
┌─────────────────────────────────────┐
│ 🖥 Studio                       ··· │  ← Host 组头（状态/延迟/操作菜单）
│ storefront                  ⊕   ⌄   │  ← Workspace 子头（⊕ 直建 / ⌄ 折叠）
│ ┌─────────────────────────────────┐ │
│ │ [AI] Agent · octoii        ··· 1m >│ │  ← NativeList(InsetGrouped)
│ │      Phase B1.1 实测验证中         │ │
│ │ ─────────────────────────────── │ │
│ │ [AI]• Review · octoii  [Blocked] >│ │  ← 琥珀/蓝微点 + 状态胶囊
│ │      Allow proc.spawn?       3m   │ │
│ │ ─────────────────────────────── │ │
│ │ [WT] Refactor · octoii  +142 -38 >│ │  ← Worktree Diff 变更胶囊
│ │      Worktree ready          6m   │ │
│ └─────────────────────────────────┘ │
│                                     │
│ ☰ staging-vps                   ··· │
│ octoii-browser              ⊕   ⌄   │
│ ┌─────────────────────────────────┐ │
│ │ [AI]• Release v0.0.4        18m > │ │
│ │      Done · 132 tests passed      │ │
│ └─────────────────────────────────┘ │
│                                     │
│  (⚙)                   ( 🔍 | ≡ ) (👁)│  ← 底部拇指区三件悬浮 Liquid Glass
└─────────────────────────────────────┘
```

- **零顶部大标题栏**：正文直接从安全区下方开始，把 90%+ 纵向面积留给会话内容。
- **Host → Workspace 两级分组（`octara_native::list` `InsetGrouped`）**：
  - 每个 Workspace 右侧自带 **`⊕`**（零表单直接在该工作区新建 Session）与 **`⌄`**（折叠/展开）；
  - 行内最多呈现 3 个元素：左图标（多子 Proc 时带微堆叠轮廓；未读/阻塞时右上角**统一单一钴蓝 `#086BEC` 圆点**，运行中不加彩点）、中两行文案（标题 + 1 行实时摘要）、右状态信号（运行中 `··· 1m` / 冷静中性灰 `[Blocked]` / `+142 -38`）+ `>`；
  - 支持下拉刷新与安全左滑动作（`置顶` / `停止` / `归档`），**严禁左滑直接批准审批**。
- **底部拇指热区（三件悬浮毛玻璃，无不透明 Tab Bar）**：
  1. **左圆钮 `[ ⚙ ]`**：拉起原生 Settings Sheet（`Large` 档位，底部内嵌 `Search Settings` 拇指搜索框），收纳：
     - `General`
     - `Remote Hosts`（在线/离线延迟、QR 扫码配对 `octara-modules::camera` + 6 位 SAS 核对、3 级默认路由设置）
     - `Synced Home`（RFC-0014 E2EE 随身大脑：离线直读/速记 `MEMORY.md`、`topics/`、`daily/` 含冲突副本高亮、`skills/`、`agents/`、`triggers` 与 Auto-Dream 状态）
     - `Interface & Themes`（Auto / Light / Dark、字体与阅读密度）
     - `Voice & Live Activity`（默认语音模式、语言、灵动岛开关）
     - `Security & Approvals`（Face ID 审批策略、通知零明文设置）
  2. **右中双联胶囊 `[ 🔍 | ≡ ]`**：
     - **`🔍`**：**0ms 纯内存本地列表快速过滤**（按 Host 名 / Workspace 名 / Session 标题原地筛选当前分组树，离线可用、零网络扇出；首页不做跨机全文检索，`session.search` 留在 Agent 工具与 CLI 本位）；
     - **`≡`**：弹出原生 `UIMenu` 精细筛选（支持切换 **`By Host` / `By Workspace`** 分组视角，以及按状态 `Blocked / Running / Has Changes` 或指定 `Host` 过滤）。
  3. **最右圆钮 `[ 👁 ]`（关注快筛开关）**：
     - **单击**：在 `全部` ↔ `关注` 间一键切换（开启态为实心系统蓝底 + 白色图标）；
     - **语义**：仅保留满足任一条件的 Session——① 存在待审批阻塞（`Blocked`）；② 有运行中 `Proc`；③ 有未审阅的 `Worktree` 代码改动；④ 未读完成进展或已置顶；
     - **关键约束**：过滤后**严格保持原有 `Host → Workspace` 分组层级**（空分组自动隐藏），不打散空间记忆。

---

## 2. 核心页面与交互规格

### 2.1 Session 详情页（Timeline Typography 消息流 + 统一 Action Dock + 多 Agent `Proc` 树 + P0 Composer）
- **极简顶栏悬浮 3 件套（`octara_native::navigation_bar` + `BackNavigation`）**：
  - 左：`[ ‹ ]` 返回首页（支持原生边缘右滑返回）；
  - 中（严格水平居中，与标准 iOS `UINavigationBar` 内联标题对齐）：Session 标题 + 单行副标题（如 `Studio · octoii · 1+2 Procs ▾`，点按拉起 `Proc` 树 Sheet）；
  - 右：单一原生 **`[ ⋯ ]` `menu_button`**。**顶栏标题区绝不塞入 `+N −M` Diff 胶囊**；当存在代码改动时，在 `⋯` 更多菜单首项展示 **`Review Changes (+N −M)`**（直开 P2 Diff Sheet），同菜单收纳 `Proc Tree & Mailbox`、`Search in Session`、`Refresh Context Epoch`、`Switch to PTY`、`Worktree Delivery`。
- **消息流排版与回合模型（0-to-1 Timeline Typography，全英文 UI 文案）**：
  - 消息流以轻量时间线（`Timeline`）串联语义回合（`Turn`），零桌面级多层方框嵌套，最大限度释放窄屏阅读密度：
  - **用户 Prompt（已锁：`Right Bubble`）**：右对齐柔和圆角气泡（`pl: 56pt / pr: 16pt`，圆角 `20pt`，零边框，`> 6` 行自动底部渐隐折叠、点击原地展开）；图片/视频附件独立立于气泡上方；纯文件发送直接呈紧凑文件行，不渲染空气泡；下方挂极轻 `time · Copy` 元信息行。
  - **已结算回合（已锁：`1-Line RunFold`）**：回合完成后，全部中间过程（`Reasoning`、`Explore`、`Command`、`FileEdit`、`ToolCall`、`SubProc`）自动折叠为 **单行 `RunFold`**（如 `Worked 18s · 6 steps · +48 −12 ›`，`40pt` 触控高度，`1px` 极细底线）；点按展开为扁平时间序 `32pt` 过程行（`Thought`、`Explored`、`Edited <file> +N −M` 点开原地展示轻量线性 `StepInlineDiff` 并附 `Open Diff` 直入 P2 Diff Sheet、`Ran <cmd>` 严格截断展示 **tail 40 行** 等宽输出与红色非零退出码、`Subagent` 透明归属行）；历史延迟拉取过程以三段式骨架屏过渡。
  - **进行中回合（Live Turn）**：展示 `● Working · Ns` 实时计时 + `WorkingShimmerLine`（仅 1–2 行当前活跃动作与弱化思考摘录）+ 无气泡全宽（`full-bleed`）`octara-markdown` 流式正文（复用 `StreamingDocumentStore` / `StreamingPacer` / `DocumentCache`，可选 `320ms` 节流流式微触觉反馈）。
  - **手选片段引用（Manual Selection Cite，无整段 Quote 弹窗）**：在 Assistant 正文、代码块或行内 Diff 上手动拖选任意精确文本片段，即刻弹出原生悬浮 **`Cite | Copy`** 动作条（经 `octara-markdown` `ContextMenuHandler` + iOS `text_actions.rs` 桥接），将精确摘录胶囊写入 Composer 顶托盘；Assistant 段落底部仅保留极简 **`Copy · Fork · time`**，不设整段 `Quote` 按钮或整段引用弹窗。
  - **Checkpoint 与智能跟滚（Smart Autoscroll）**：上下文压缩或 Epoch 刷新渲染为居中轻量时间线分割 **`── Context compacted · New cache epoch ──`**；流式输出期间用户上滑 `>= 16pt` 立即解除自动跟滚，并在底部浮现 `Jump to latest` 悬浮胶囊。
  - **PTY 按需切换**：切换到 PTY 类型 `Proc` 时，视口切为 `octara-tui` 等宽终端，并在键盘上方按需挂载极薄附加键条（`Esc / Tab / Ctrl / ↑↓←→ / ^C`，外接蓝牙键盘时自动隐藏）。
- **底部统一 Dock 栈（`Composer.accessory` / `Action Dock`，永不滚走）**：
  - 固定贴靠在 P0 Composer 正上方，承接持续状态与阻塞交互，确保不会在长消息流中被滚走：
    1. **粘性 1 行 `Plan` 进度条**：存在活跃计划时展示当前步骤与完成进度，点击展开完整步骤清单；
    2. **子 `Proc` 审批透传条**：后台并行子 Agent 触发审批阻塞时直接在父会话显现，一键跳至目标 `Proc` 或展开审批详情；
    3. **防误触 `Action Dock`（`SecuritySurface`）**：统一承接 `Approval`（CodeMode 工具审批、Workspace `octoii.jsonc` 审阅、`peer.request`）、`Question` 与 `SecretRequest`，以柔和琥珀高光缘呈现精确操作摘要与可展开 `Details`（含 Review Digest），标 `.sensitive()` 禁止未授权截屏捕获；支持多条待批分页切换，操作区左 `Deny`、右 **`Approve with Face ID`**（开启生物识别时调 `octara-modules::biometrics`，否则显式确认，永不响应误触或裸回车）；
    4. **只读子 `Proc` 底部条（`SubProcBar`）**：当查看正在自主运行的子 `Proc` 时，底部 Composer 自动切换为紧凑只读条（实时状态 + `[Stop]` `[Open parent]`）。
- **多 Agent `Proc` 树切换（`UpThrough` 半屏 Sheet + 2×2 卡片总览）**：
  - 点顶栏副标题打开 `octara_native::sheet`，配置 **`detents: [Medium, Large]` + `BackgroundInteraction::UpThrough(Medium)`**——半屏浏览父子 `Proc` 树（`NativeList` `expanded` 树形展开）、查看 `Mailbox` 投递状态、执行 `proc.stop(cascade)` 的同时，上半屏对话流仍可正常滚动阅读；
  - Sheet 顶栏提供切换按钮，可一键进入 **2×2 实时进程卡片网格总览**，直观在多个并行子 Agent / Worktree / PTY 间跳转。
- **P0 文字 + 语音双一等 Composer**：
  - 紧贴底部安全区（系统软键盘弹出时通过 `viewport.unobscured_size()` 逐帧平滑贴合键盘上沿 `8pt`）；
  - **结构**：
    - 顶托盘（按需显现）：手选生成的 `Cite` 摘录胶囊、图片 `Artifact` 缩略图；新建会话时显示 1 枚目标胶囊 **`[ Studio · octoii · Worktree ▾ ]`**（默认沿 3 级路由：主力 Mac → `24×7` VPS → 本地加密 Outbox `Queued`，原子提交 `CreateSession + SpawnProc + FirstMessage`）；
    - 左 **`[ + ]`**（`menu_button`）：相机拍照（`camera`）、相册/文件（`picker`）、切换目标/模式；
    - 中 **真原生 `octara_native::text_area`**：多行自适应，吃满系统输入法、预测词、光标放大镜与外接键盘快捷键；
    - 右 **单色墨水双模语音圆钮（SF 风格麦克风图标；空闲态为纯墨色，点击开始听写/录音时才点亮 Focus 蓝）** 与 **`[ ↑ 发送 ]`**（运行中切换为 `[ ■ Stop ]`）：
      - **短按麦克风（听写进草稿）**：麦克风点亮 Focus 蓝，输入框内原地平滑切换为实时声纹波形 + 流式转写预览，说完可任意改字后再点发送；
      - **长按麦克风（对讲机直发）**：触发 `haptics` 轻震，按住说话、上滑取消、松手自动转写并伴随 `1.5s` `toast_viewport` 撤销条直接发出（单手通勤最高频模式）。
- **底部居中精巧悬浮拇指条（方案 A · 3A 纯 Proc 微胶囊簇，位于 Composer 正下方、贴真机 `34pt` 安全区上沿）**：
  - **常态阅读 / 监工（软键盘收起且无 `Action Dock` 阻塞）**：在 Composer 下方居中悬浮一组 `24pt` 级 `S2 Floating Glass` 微胶囊（外扩 `>= 36pt` 透明触控热区），与首页底部悬浮玻璃保持全端一致的极简手感：
    - **Proc 秒切微胶囊**：仅当前活跃 `Proc` 展开短名（如 `● Main`），同 Session 其余并行子 `Proc` / `PTY` 收敛为微缩状态点/符号（如 `●`、`›_`），单手轻点原地秒切并展开名称；
    - **微缩圆钮 `[ ⊞ ]`**：单手直开 `UpThrough` 半屏 `Proc` 树 / 2×2 实时卡片总览；
    - Diff 入口不占底部微胶囊位置，保持收口在顶栏 `···` 菜单首项 `Review Changes (+N −M)`、展开时间线 `Edited` 行内与首页行内胶囊。
  - **状态驱动自动收起（底部双层铁律）**：系统软键盘弹出或底部出现 `Action Dock` 审批卡时，该悬浮拇指微胶囊**平滑自动收起**，确保底部永远最多只占两层，不侵占阅读视口。

### 2.2 [P1] 灵动岛 & 锁屏 Live Activity
- **触发条件**：仅当存在运行超过 `10s` 的活跃 Agent 任务，或出现 `[Blocked]` 待审批阻塞时自动启动；全部任务结项后保持完成态最多 `5 分钟` 自动退场。
- **隐私红线**：载荷严禁包含代码原文、对话内容、密钥或路径明文，仅携带非敏感状态摘要：
  ```rust
  pub struct LiveActivitySnapshot {
      pub state: ActivityPhase,       // Working | ApprovalNeeded | Ready
      pub active_procs: u16,
      pub blocked_count: u16,
      pub host_label: String,         // e.g. "Studio"
      pub session_title: String,      // 截断 <= 32 字符，可由用户设置隐藏标题
      pub status_tag: String,         // 枚举化短语，如 "Running · 2 sub-agents" / "Approval needed"
      pub deep_link: String,          // "octoii://session/<id>" 或 "octoii://approval/<ticket>"
      pub updated_at_ms: u64,
  }
  ```
- **三态展示**：
  - **灵动岛紧凑态**：左状态呼吸点（蓝=运行中 / 琥珀脉冲=待审批 / 绿=就绪），右极简数字（`2` / `!1`）；
  - **灵动岛展开态（长按）**：Host + Session 名 + 状态短语 + 直达按钮（待批态一键跳该 Session 审批卡）；
  - **锁屏横幅**：2 行玻璃卡片，与系统通知同级克制，点击经 `build.on_open_url` 路由至目标 Session。

### 2.3 [P2] 移动端轻代码 Diff 浏览 Sheet（只读 `PatchView`）
- **定位**：窄屏代码改动快速浏览与精准批注器（**不做手机代码编辑器、不做全文件上下文拉取、不做内置 Git Merge 弹窗**，详见 [RFC-0017 §0 & §3.5](0017-headless-ui-host-model-and-protocol-deltas.md)）。
- **入口**：Session 顶栏 `[ ⋯ ]` 更多菜单首项 `View Changes (+N −M)`、展开时间线中的 `Edited <file>` 行、或首页行内已产出的变更胶囊。
- **交互细节**（`octara_native::sheet`，`Medium` / `Large` 双档，按需一次性拉取现有 `ReadWorktreeDiff` / `WorktreeDelivery.patch_artifact`）：
  - **顶栏**：左文件切换 `octara_native::menu_button`（`agent_context.rs (+40 -12)` 等）+ 中间文件统计 + 右 `octara_native::segmented` 一键切 **`Scroll | Wrap`**（代码默认单 hunk 横滑保缩进对齐，Markdown/长注释切软换行）；
  - **Diff 画布**：GPU 单列 Unified Patch，直接消费纯函数 `parse_unified_patch` 输出，以低饱和红/绿底色区分增删行，零后台 Git 轮询、零全文件上下文展开请求；
  - **语音/文字精准批注闭环**：在任意代码片段上手动拖选或行选弹出悬浮 **`Cite | Copy`**，自动在 Session Composer 顶托盘写入精确 `file:line` 摘录胶囊，用户直接语音或打字交代修改意见；
  - **Worktree 元信息条**（仅存在 `WorktreeDelivery` 时显示）：极轻只读展示 `branch` 名与一键复制（合并或提 PR 直接吩咐 Agent 或切本地 Git，零额外内核交付 RPC）。

### 2.4 [二期预留] Browser Handoff（`octoii-browser v0.0.4+`）
- 二期接入时不新增首页 Tab 或独立页面：
  - 当托管 `octoii-browser` 触发登录/验证码/Passkey Handoff 时，对应 Session 自动标为 `[Blocked]` 并进入 `[ 👁 ]` 关注筛选与灵动岛提醒；
  - 点进 Session 后在流底展示 Handoff 卡片：点击弹出 `Large` Sheet 承接实时 `HandoffScreencast` 触控交互，或通过 `InspectForms` + Face ID 一键触发 `SecretFill` / `PasskeyAssert(External)` 完成无明文代填后交还 Agent。

---

## 3. 系统架构分层与工程映射（`octara 0.8.0`）

```text
┌──────────────────────────────────────────────────────────────────────┐
│  apps/octoii-ios（极薄 Apple 启动壳 + 系统硬要求 Extension）           │
│  • octara.toml / entitlements / Info.plist                           │
│  • OctoiiLiveActivityExtension（~150L Swift WidgetKit 灵动岛/锁屏）   │
│  • OctoiiNotificationServiceExtension（~100L Swift 零明文 APNs 解密） │
│  • octoii-ios-bridge（octara-bridge-build: LiveActivity + Speech）    │
├──────────────────────────────────────────────────────────────────────┤
│  crates/octoii-ui（全新 octara 0.8 跨端 UI：macOS / iPadOS / iOS）     │
│  • design/    OKLCH 语义色板 + SF Symbols 映射 + 间距/圆角常量         │
│  • shell/     Compact(单首页分组 + 底部三件套) / Regular(split_pane)   │
│  • session/   octara-markdown 流 + Composer + Proc Sheet + Diff Sheet │
│  • settings/  InsetGrouped 设置 + Remote Hosts + Synced Home 浏览     │
├──────────────────────────────────────────────────────────────────────┤
│  crates/octoii-host（已有 Layer 2 无头控制器，100% UI 无关）            │
│  • Session/Proc 状态投影、关注过滤谓词、Offline Outbox、session.search  │
│  • LiveActivitySnapshot 投影、WorktreeDiffSummary、Synced Home 读写    │
├──────────────────────────────────────────────────────────────────────┤
│  crates/octoii-client + octoii-runtime + octoii-storage + siphon-sdk │
│  （零变更内核边界，静态链接 iOS Siphon Archive，FRAME_REVISION = 1）    │
└──────────────────────────────────────────────────────────────────────┘
```

### `octara 0.8` 能力复用与极简上游协同清单
- **直接复用 `octara 0.8.0` 现成能力（零额外等待）**：
  - `octara_native::{navigation_bar, list, sheet, text_area, search_field, menu_button, context_menu, alert, segmented, switch, picker_view}`
  - `octara_ui::{split_pane, toast_viewport}`、`octara_markdown`、`octara_tui`
  - `octara_modules::{audio, biometrics, camera, haptics, notifications, picker, quick_look, secure_store, share, webview}`
  - `octara_core::bridge`（`octara-bridge-build`、`#[derive(HostEffect)]`、`#[derive(NativeProps)]`）与 `build.on_open_url`
- **面向 `octara 0.8.1+` 的 2 项轻量协同建议**：
  1. **`octara-modules::speech`**（已位于 Octara RFC-0001 Track C）：优先推进 iOS `SFSpeechRecognizer` / `AVAudioEngine` 流式转写与音量电平接口；一期前 Octoii 先用 `octara-bridge-build` 的 `HostEffect` 在应用层验证，成熟后反哺上游。
  2. **原生浮动玻璃圆钮 / 胶囊容器增强**：确认 `octara_native::button` / `control_group` 在 iOS 26 上支持标准 Liquid Glass 浮动圆形与双联胶囊外观（用于首页底部 `[⚙]`、`[🔍|≡]`、`[👁]`），其余宿主无缝回退 `octara-ui` 胶囊样式。

---

## 4. 分阶段实施路线图与验收门禁

> 底层瘦身、最小协议增量与 `octoii-host::app` 无头模型的精细分步（Stage H1–H5）以 [RFC-0017 §5](0017-headless-ui-host-model-and-protocol-deltas.md) 为准；下述 U1–U4 对应 UI 侧里程碑：

- **Phase U1（接驳 RFC-0017 Stage H1–H3 + 首页与 Settings）**：
  - 接驳 `octoii-host::app` 扁平 `OverviewStore`（`By Host / By Workspace` + `Focused` + 0ms 本地过滤）、Detached Inbox 离线状态与 `LiveActivityProjector`；
  - 基于 `octara 0.8.0` 落地 `crates/octoii-ui`、`apps/octoii-ios` 与 `apps/octoii-desktop`，跑通首页 `NativeList(InsetGrouped)`、底部三件悬浮玻璃（`[⚙]`、`[🔍|≡]`、`[👁]`）、QR 扫码配对与 `Synced Home` 浏览/速记。
- **Phase U2（Session 详情 Timeline Typography、统一 Action Dock、P0 双一等文字/语音 Composer 与 `Proc` 树 Sheet）**：
  - 落地 0-to-1 Timeline Typography 消息流（`Right Bubble` Prompt、`1-Line RunFold` + `32pt` 过程展开 + `StepInlineDiff` + `Ran` tail-40 行输出、`WorkingShimmerLine` + `octara-markdown` 流式正文、手动选区 `Cite | Copy`、`Checkpoint` 分割与 `Jump to latest` 智能跟滚）；
  - 落地底部统一 Dock 栈（粘性 `Plan` 条、子 `Proc` 审批透传、`.sensitive()` Face ID `Action Dock`、只读 `SubProcBar`）、`UpThrough` 半屏 `Proc` 树 Sheet + 2×2 卡片总览、原生 `TextArea` + 双模语音（短按听写 / 长按对讲机直发）与按需 PTY 附加键条。
- **Phase U3（P1 灵动岛 Live Activity + P2 代码 Diff 审查 Sheet + 真机验收）**：
  - 落地 `OctoiiLiveActivityExtension` + `OctoiiNotificationServiceExtension` + `on_open_url` 深链闭环；
  - 落地 `Medium`/`Large` Diff 审查 Sheet（`横滑/换行`、折叠未改行、`Cite` 语音批注、Worktree 交付确认）；
  - 完成 iPhone / iPad 模拟器与真机亮/暗双色视觉核验。
- **Phase U4（二期扩展）**：接入 `octoii-browser v0.0.4+` 移动端 Browser Handoff、Face ID `SecretFill` 与 `PasskeyAssert(External)`。

### 强制验收门禁
- `python3 tools/check_layers.py --slice3-exit`（严守 `octoii-ui` 零 OS/PTY/私钥依赖、零 `octoii-browser-*` 依赖、零内核 `memory` CRUD）；
- `cargo check -p octoii-ui -p octoii-host --target aarch64-apple-ios`；
- `octara audit --json`（零无障碍缺失、零焦点异常、零裁切）与亮/暗双色 `octara-inspect` / 模拟器视觉回归。
