# RFC-0016：Octoii 移动端 UI 与 `octara 0.8` 原生跨端架构

- **状态**：Approved（按 Phase U1–U4 分阶段落地；二期 Browser Handoff 排在 U4）
- **日期**：2026-12-09
- **前置基线**：
  - [RFC-0011](0011-non-ui-architecture-overhaul.md)（`octoii-host` 无头控制器分层）
  - [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md)（去窗口化无头内核与全协议 `v1`）
  - [RFC-0012](0012-three-layer-extensibility-and-plugins.md)（`ToolRegistry` / CodeMode 审批 / 声明式 `Trigger`）
  - [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md)（多 Agent `Proc` 树 / `Mailbox` / `WorktreeDelivery`）
  - [RFC-0014](0014-synced-home-and-userland-memory.md)（`Synced Home` / `session.search` / 用户态记忆）
  - `octara 0.8.0`（四原语核心 `Surface` / `Scene` / `NativeView` / `HostEffect`、`octara-native`、`octara-markdown`、`octara-modules`、`octara-bridge-build`）
- **取代范围**：彻底取代 [RFC-0008 §3](0008-memory-mesh-mobile-and-extensibility.md) 与 [RFC-0009 §6](0009-apple-native-glass-ui-and-settings.md) 中基于 `octara 0.7.0` 纯自绘与“拍平桌面 `SplitTree` 横滑”的旧移动端设计方案。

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
   - **P2**：面向 `WorktreeDelivery` 与 Agent 改动的移动端代码 Diff 阅读、语音/文字引用批注与交付决策；
   - **二期预留**：`octoii-browser v0.0.4+` 移动端 Browser Handoff（实时 Screencast 接管、Face ID `SecretFill` / `PasskeyAssert(External)`）保留清晰扩展位，不阻塞一期交付。
4. **安全与协议铁律（不可降级）**：
   - 移动端永远是轻量 `Client` + Siphon 加密同步节点，不在手机本地运行重开发进程；
   - 严禁滑动手势直接批准高危审批（必须显式操作 + 可选 Face ID `octara-modules::biometrics`，遵守 `SecuritySurface` `.sensitive()` 语义脱敏）；
   - APNs 推送与 Live Activity 载荷严格零明文敏感数据；大体积 `Artifact` 按 BLAKE3 按需拉取受本地 LRU 限制。

---

## 1. 信息架构与导航拓扑

### 1.1 自适应断点（一套 `octoii-ui` 覆盖全端）
- **`Compact`（iPhone / Android 竖屏）**：单首页 `Host → Workspace` 分组 Session 列表 → 原生导航栈推入 Session 详情（支持原生边缘右滑返回 `BackNavigation`）→ 次级能力统一以原生档位 Sheet（`FitContent` / `Medium` / `Large`）承接。
- **`Regular`（iPad / 折叠屏展开 / macOS）**：复用 `octara_ui::split_pane`（`align_to_fold(true)`、`follow_fold_orientation(true)`），左侧栏即为同款 `Host → Workspace` 分组列表，右侧展开多窗格与外接键盘快捷键。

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
  - 行内最多呈现 3 个元素：左图标（多子 Proc 时带微堆叠轮廓，未读/需关注时右上角 `6pt` 圆点）、中两行文案（标题 + 1 行实时摘要）、右状态信号（`⋯ 1m` / `[Blocked]` / `+142 -38`）+ `>`；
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
     - **`🔍`**：唤起全局检索（原生搜索栏），同时匹配 Session 标题与 **`session.search`**（RFC-0014 已提交 `User + Assistant` 跨会话全文搜索，点结果直达对应 `session_id` / `proc_id` / `seq`）；
     - **`≡`**：弹出原生 `UIMenu` 精细筛选（按状态 `待审批 / 运行中 / 有代码改动` 或按指定 `Host` 过滤）。
  3. **最右圆钮 `[ 👁 ]`（关注快筛开关）**：
     - **单击**：在 `全部` ↔ `关注` 间一键切换（开启态为实心系统蓝底 + 白色图标）；
     - **语义**：仅保留满足任一条件的 Session——① 存在待审批阻塞（`Blocked`）；② 有运行中 `Proc`；③ 有未审阅的 `Worktree` 代码改动；④ 未读完成进展或已置顶；
     - **关键约束**：过滤后**严格保持原有 `Host → Workspace` 分组层级**（空分组自动隐藏），不打散空间记忆。

---

## 2. 核心页面与交互规格

### 2.1 Session 详情页（结构化流 + 多 Agent `Proc` 树 + P0 文字/语音 Composer）
- **顶栏悬浮 3 件套（`octara_native::navigation_bar` + `BackNavigation`）**：
  - 左：`[ < ]` 返回首页（支持原生边缘右滑返回）；
  - 中：图标 + Session 标题 + 副标题（如 `Studio · octoii · 1+2 Procs`，点按拉起 `Proc` 树 Sheet）；
  - 右：有代码改动时静默显示 **`[+142/-38]`** 胶囊（直开 P2 Diff Sheet）+ 原生 **`[ ⋯ ]` `menu_button`**（`Proc 树与 Mailbox`、`搜索本会话`、`刷新上下文 Epoch`、`切 PTY 视图`、`Worktree 交付`）。
- **结构化阅读流（`octara-markdown`）**：
  - 渲染所有 `ProcEntry` 类型（`User` / `Assistant` Markdown、折叠式思考与工具调用/CodeMode 摘要、内联指令卡片 `:::diff` / `:::metrics` / `:::choice`）；
  - 支持长按/选区触发原生 `context_menu` **`引用到输入框（Cite）`**；
  - 当切换到 PTY 类型 `Proc` 时，切换为 `octara-tui` 等宽终端视口，并在键盘上方按需挂载极薄附加键条（`Esc / Tab / Ctrl / ↑↓←→ / ^C`，外接蓝牙键盘时自动隐藏）。
- **流内防误触审批卡片（SecuritySurface）**：
  - 当当前 Session 存在待审批 Ticket（CodeMode 工具审批、Workspace `octoii.jsonc` 审阅、`peer.request`）时，以柔和琥珀高光缘卡片固定呈现在消息流末尾；
  - 展示精确操作摘要与 Review Digest，标 `.sensitive()` 禁止未授权截屏捕获；
  - 操作区左 `[拒绝]`、右 **`[Face ID / 确认批准]`**（配置开启生物识别时调 `octara-modules::biometrics`，否则要求显式按钮确认，永不响应误触或裸回车）。
- **多 Agent `Proc` 树切换（`UpThrough` 半屏 Sheet + 2×2 卡片总览）**：
  - 点顶栏副标题打开 `octara_native::sheet`，配置 **`detents: [Medium, Large]` + `BackgroundInteraction::UpThrough(Medium)`**——半屏浏览父子 `Proc` 树（`NativeList` `expanded` 树形展开）、查看 `Mailbox` 投递状态、执行 `proc.stop(cascade)` 的同时，上半屏对话流仍可正常滚动阅读；
  - Sheet 顶栏提供切换按钮，可一键进入 **2×2 实时进程卡片网格总览**，直观在多个并行子 Agent / Worktree / PTY 间跳转。
- **P0 文字 + 语音双一等 Composer**：
  - 紧贴底部安全区（系统软键盘弹出时通过 `viewport.unobscured_size()` 逐帧平滑贴合键盘上沿 `8pt`）；
  - **结构**：
    - 顶托盘（按需显现）：已附着的 `Cite` 引用胶囊、图片 `Artifact` 缩略图；新建会话时显示 1 枚目标胶囊 **`[ Studio · octoii · Worktree ▾ ]`**（默认沿 3 级路由：主力 Mac → `24×7` VPS → 本地加密 Outbox `Queued`，原子提交 `CreateSession + SpawnProc + FirstMessage`）；
    - 左 **`[ + ]`**（`menu_button`）：相机拍照（`camera`）、相册/文件（`picker`）、切换目标/模式；
    - 中 **真原生 `octara_native::text_area`**：多行自适应，吃满系统输入法、预测词、光标放大镜与外接键盘快捷键；
    - 右 **双模语音按钮 `[ 🎙 ]`** 与 **`[ ↑ 发送 ]`**（运行中切换为 `[ ■ 停止本轮 ]`）：
      - **短按 `🎙`（听写进草稿）**：启动流式语音转写，输入框上方浮现低矮 GPU 声纹波形条，文字实时流式填入 `TextArea`，说完可任意改字后再点发送；
      - **长按 `🎙`（对讲机直发）**：触发 `haptics` 轻震，按住说话、上滑取消、松手自动转写并伴随 `1.5s` `toast_viewport` 撤销条直接发出（单手通勤最高频模式）。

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

### 2.3 [P2] 移动端代码 Diff 审查 Sheet
- **定位**：窄屏代码阅读、精准批注与 `WorktreeDelivery` 决策器（不做手机代码编辑器）。
- **入口**：首页行内 `+142 -38` 胶囊、Session 顶栏 `+142/-38` 按钮、或对话内 `:::diff` 卡片。
- **交互细节**（`octara_native::sheet`，`Medium` / `Large` 双档）：
  - **顶栏**：左文件切换 `octara_native::menu_button`（`agent_context.rs (+40 -12)` 等）+ 中间文件统计 + 右 `octara_native::segmented` 一键切 **`横滑 | 换行`**（代码默认单 hunk 横滑保缩进对齐，Markdown/长注释切软换行）；
  - **Diff 画布**：GPU 虚拟化单列 Unified Diff，大段未改上下文默认折叠为 `[··· 28 行未变更]`（点击原地展开），省略冗余 `@@` 噪声，以低饱和红/绿底色区分增删行；
  - **语音/文字精准批注闭环**：点击或长按任意行/hunk 弹原生 `context_menu` **`引用到输入框`**，自动在 Session Composer 写入精确文件+行号引用胶囊，用户直接语音或打字交代修改意见；
  - **底部决策条**（仅 `WorktreeDelivery` 场景显示）：左 `[继续修改]`、右 **`[合入交付]`**（经原生 `alert` / Face ID 二次确认）。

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

- **Phase U1（`octoii-host` 移动端投影 + `octoii-ui` 首页骨架与 Settings）**：
  - 在 `octoii-host` 补齐 `Host → Workspace` 分组视图模型、`Focused` 关注过滤谓词、`Offline Outbox` 状态机与 `LiveActivitySnapshot`；
  - 基于 `octara 0.8.0` 建立 `crates/octoii-ui` 与 `apps/octoii-ios`，跑通首页 `NativeList(InsetGrouped)`、底部三件悬浮玻璃（`[⚙]`、`[🔍|≡]`、`[👁]`）、`session.search` 全局搜索、QR 扫码配对与 `Synced Home` 只读/速记。
- **Phase U2（Session 详情、P0 双一等文字/语音 Composer 与 `Proc` 树 Sheet）**：
  - 落地 `octara-markdown` 结构化流、内联 Face ID 审批卡片、`UpThrough` 半屏 `Proc` 树 Sheet + 2×2 卡片总览、原生 `TextArea` + 双模语音（短按听写 / 长按对讲机直发）与按需 PTY 附加键条。
- **Phase U3（P1 灵动岛 Live Activity + P2 代码 Diff 审查 Sheet + 真机验收）**：
  - 落地 `OctoiiLiveActivityExtension` + `OctoiiNotificationServiceExtension` + `on_open_url` 深链闭环；
  - 落地 `Medium`/`Large` Diff 审查 Sheet（`横滑/换行`、折叠未改行、`Cite` 语音批注、Worktree 交付确认）；
  - 完成 iPhone / iPad 模拟器与真机亮/暗双色视觉核验。
- **Phase U4（二期扩展）**：接入 `octoii-browser v0.0.4+` 移动端 Browser Handoff、Face ID `SecretFill` 与 `PasskeyAssert(External)`。

### 强制验收门禁
- `python3 tools/check_layers.py --slice3-exit`（严守 `octoii-ui` 零 OS/PTY/私钥依赖、零 `octoii-browser-*` 依赖、零内核 `memory` CRUD）；
- `cargo check -p octoii-ui -p octoii-host --target aarch64-apple-ios`；
- `octara audit --json`（零无障碍缺失、零焦点异常、零裁切）与亮/暗双色 `octara-inspect` / 模拟器视觉回归。
