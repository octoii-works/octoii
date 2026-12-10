# RFC-0018：Octoii 移动端 Expo（React Native）+ Rust `octoii-ffi` 架构

- **状态**：Proposed（待拍板后按 Stage E1–E3 落地并彻底替换旧移动端）
- **日期**：2026-12-10
- **前置基线**：
  - [RFC-0011](0011-non-ui-architecture-overhaul.md) / [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md)（无头服务分层与全协议 `v1`）
  - [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md)（多 Agent `Proc` 树 / `Mailbox` / `WorktreeDelivery`）
  - [RFC-0014](0014-synced-home-and-userland-memory.md)（`Synced Home` / `session.search` / 用户态记忆）
  - [RFC-0017](0017-headless-ui-host-model-and-protocol-deltas.md)（与 UI 框架无关的 `crates/octoii-host::app` 无头应用模型）
  - [UI Design](../UI_DESIGN.md)（`Quiet Instrument v1` / `Paper & Instrument` 视觉语言与交互规范）
- **取代与替换范围**：
  - **彻底取代** [RFC-0016](0016-mobile-ui-and-octara-08-architecture.md) 中“基于 `octara 0.8` 承载移动端 UI”的渲染方案；
  - **完全替换并移除** 现有 `apps/octoii-ios/` 与 `crates/octoii-ui/src/mobile/`（同步将 `crates/octoii-ui` 收敛为纯桌面端 UI crate）；
  - **保留不变**：`apps/octoii-desktop/` 与桌面端 `octara` 多窗格工作台保持现状不变；`RFC-0016` / `UI_DESIGN.md` 中的视觉语言、信息架构、安全铁律与 `RFC-0017` 的无头 `octoii-host::app` 契约 100% 沿用。

---

## 0. 动机与不可降级铁律

### 0.1 为什么切换移动端渲染层至 Expo（React Native New Architecture）
1. **移动端系统集成面极广**：真机日用依赖原生导航手势（边缘右滑返回）、交互式软键盘跟随与下拉收起、原生档位 Sheet、Apple Liquid Glass、SF Symbols、Face ID、Keychain、推送通知（APNs/FCM）、灵动岛 Live Activity、语音听写、扫码配对以及 TestFlight / Play Store 打包分发。继续在年轻的自研引擎上同步补齐这些平台件，会产生高昂的框架成熟度税。
2. **`octoii-host::app` 已完全无头解耦**：RFC-0017 已将网络传输（`octoii-tunnel` E2EE QUIC）、Siphon 加密同步、Overview 聚合、Session 审批摘要校验、Timeline 轮次折叠、Unified Diff 解析、VT100 终端状态机、Settings 与 Live Activity 隐私投影全部收敛进纯 Rust 的 `crates/octoii-host`，更换移动端 UI 层的沉没成本极低、Rust 核心资产复用率接近 100%。
3. **2026 年 RN 新架构开源阅读器已成熟**：借助 Software Mansion 的 `react-native-enriched-markdown`（Fabric 纯原生文本 + `md4c` + Tree-sitter + 内置 AI 流式模式）与 `@legendapp/list`（原生 AI 流式锚定列表），React Native 过去在流式 Markdown 阅读与聊天列表上的最大短板已被补齐，**全程零 WebView**。

### 0.2 六条不可降级铁律
1. **零 WebView 渲染核心内容**：Thread Markdown、代码高亮、表格、Diff `PatchView` 与按需 PTY 终端均使用原生视图或原生 GPU 渲染，严禁套壳 WebView。
2. **手机端零多窗格分屏**：移动端永远不引入桌面 `WorkspaceLayout`、横纵分屏按钮、Pane Zoom 或 Tab 栏；仅提供 **Phone Stack**（单栏）与 **Wide Mobile Master-Detail**（宽折叠屏横屏 / iPad 双栏）两种版式。
3. **显式全出血 Region 盒模型**：严禁在全局根节点套统一安全区 padding 或写死单一背景色；每个页面与区域独立拥有全出血背景与安全区消费权，杜绝 Status Bar / Home Indicator 色差断层与横屏上下边距不对称。
4. **Rust 是唯一业务与状态真源**：JS/TS 层只做声明式渲染与本地瞬时交互态（输入草稿、展开态、Sheet 开关），禁止在 JS 中重写协议解析、Diff 解析、审批摘要计算、Siphon 同步或加密传输。
5. **安全与隐私铁律零妥协**：
   - 移动端永远是轻量远程客户端 + Siphon 同步节点，不在手机端启动本地重开发进程；
   - **严禁滑动手势直接批准高危操作**；审批必须显式点击确认并支持 Face ID（`expo-local-authentication`）；
   - Secret 输入强制系统安全掩码输入（`secureTextEntry`），严禁写入日志或 JS 持久化状态；
   - APNs 推送与灵动岛 Live Activity 严格零明文敏感标题/代码，复用 `octoii_host::app::live_activity::project_live_activity` 显式白名单标签投影。
6. **零兼容包袱，彻底替换**：E1 验收达标后，直接删除 `apps/octoii-ios/` 与 `crates/octoii-ui/src/mobile/`，不在仓库内长期维护两套并行的移动端 UI。

---

## 1. 总体分层架构与仓库拓扑

### 1.1 四层调用链（零跨层倒挂）

```mermaid
flowchart TD
    UI["apps/octoii-mobile (Expo Router + RN New Arch / Fabric)"]
    READER["Native Reader Stack: enriched-markdown · LegendList · keyboard-controller · glass-effect · Skia"]
    MOD["modules/octoii-host-native (Expo Modules API: Swift / Kotlin, JSI)"]
    XCFW["OctoiiHostFFI.xcframework / liboctoii_ffi.so (UniFFI Generated Bindings)"]
    FFI["crates/octoii-ffi (Layer 3 Headless UniFFI Facade)"]
    HOST["crates/octoii-host::app (Layer 2 Headless AppHost, Tokio, Watch Pools)"]
    CORE["Layer 0-1: octoii-core · octoii-protocol · octoii-client · octoii-runtime · octoii-storage"]

    UI --> READER
    UI --> MOD
    MOD --> XCFW
    XCFW --> FFI
    FFI --> HOST
    HOST --> CORE
```

### 1.2 仓库目录规划

```text
octoii/
├── crates/
│   ├── octoii-host/                 # 既有无头应用模型（零 UI 依赖，零改动或极小增量）
│   ├── octoii-ffi/                  # [新增] Layer 3 便携 UniFFI 绑定层（staticlib + cdylib + uniffi-bindgen）
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs               # UniFFI scaffolding & OctoiiHost 根入口
│   │       ├── types.rs             # 扁平、Sendable、零内部耦合的 FFI Record / Enum DTO
│   │       ├── overview.rs          # OverviewHandle + 订阅回调
│   │       ├── session.rs           # SessionHandle + ActionDock / ProcTree / Diff 桥接
│   │       ├── timeline.rs          # TimelineHandle + 流式防抖合并推送
│   │       ├── terminal.rs          # TerminalHandle + 结构化行格网快照
│   │       └── settings.rs          # SettingsHandle + Synced Home / Peer 配对
│   └── octoii-ui/                   # [瘦身] 清理 mobile/ 后回归纯桌面端 Octara UI
├── apps/
│   ├── octoii-desktop/              # 保持现状不动
│   └── octoii-mobile/               # [新增，完全取代 apps/octoii-ios]
│       ├── package.json             # pnpm 管理，Expo New Architecture (CNG)
│       ├── app.config.ts            # Expo 配置 + iOS/Android 权限 + WidgetKit Config Plugin
│       ├── modules/
│       │   └── octoii-host-native/  # 本地 Expo Module（Swift / Kotlin 包装 UniFFI + ActivityKit）
│       │       ├── expo-module.config.json
│       │       ├── ios/             # OctoiiHostNativeModule.swift + OctoiiHostFFI.xcframework
│       │       ├── android/         # 预留 Kotlin + JNI 路径
│       │       └── src/             # 强类型 TS 接口与 EventEmitter 封装
│       ├── plugins/
│       │   └── with-live-activity.ts# Expo Config Plugin：自动注入 WidgetKit 灵动岛扩展目标
│       ├── app/                     # Expo Router 原生路由（Home / Session Detail / formSheet 弹窗）
│       └── src/
│           ├── design/              # Quiet Instrument v1 / Paper & Instrument token（Light & Dark）
│           ├── store/               # 基于 useSyncExternalStore 的细粒度订阅 store
│           ├── home/                # Phone InsetGrouped Home + Glass Dock + Wide Master-Detail Sidebar
│           ├── thread/              # Thread 详情、EnrichedMarkdown、RunFold、ActionDock、Bottom Island
│           ├── sheets/              # 只读 PatchView Diff、ProcTree、Terminal(Skia)、Settings
│           └── security/            # Face ID 确认门禁、Keychain 桥接、QR/SAS 配对
├── scripts/
│   └── build-mobile-ffi.sh          # 一键编译 Rust iOS (device + sim) → UniFFI Swift → XCFramework
└── tools/
    └── check_layers.py              # 架构门禁升级（纳入 octoii-ffi，移除 octoii-ios）
```

### 1.3 `tools/check_layers.py` 分层门禁更新规范
替换完成后，[tools/check_layers.py](/Users/devxiyang/code/devxiyang/octoii/tools/check_layers.py) 同步做如下精确调整：
1. `WORKSPACE_EDGES`：
   - **新增** `"octoii-ffi": {"octoii-core", "octoii-protocol", "octoii-host"}`；
   - **移除** `"octoii-ios"`。
2. `IOS_LIBRARIES`：
   - 调整为 `("octoii-core", "octoii-protocol", "octoii-storage", "octoii-client", "octoii-runtime", "octoii-host", "octoii-ffi")`；
   - **硬收益**：`aarch64-apple-ios` 编译图中彻底实现 **零 `octara` / 零 `naga` / 零桌面渲染器依赖**！
3. `HEADLESS_PACKAGES` 与 `UI_PACKAGES`：
   - `octoii-ffi` 归入无 UI 框架依赖的便携层，明确禁止拉入任何 `UI_FRAMEWORKS`（含 `octara`、`uikit`、`appkit`、`wgpu`）、`octoii-daemon`、`octoii-cli` 或 `octoii-script`。
4. `NATIVE_LAUNCHERS`：收敛为 `("octoii-desktop",)`。

---

## 2. `crates/octoii-ffi`（UniFFI）契约设计

### 2.1 设计原则（避免 FFI 成为性能或维护黑洞）
1. **使用 `uniffi` proc-macro（`#[derive(uniffi::Object / Record / Enum / Error)]`、`#[uniffi::export]`）**：零手写 `.udl`，Rust 类型即单一真源，直接生成 Swift 6 `Sendable` + `async/await` 绑定（以及未来 Kotlin 协程绑定）。
2. **粗粒度对象句柄 + 推模式订阅**：
   - 每个订阅返回 `Arc<FfiSubscription>`，内部持有 Tokio `AbortHandle`；当 React 组件卸载或调用 `cancel()` 时立即中止后台监听任务并丢弃 `watch::Receiver`，从而精确复用 `AppHost` 的弱引用池自动退订语义。
3. **流式防抖合并留在 Rust 侧**：
   - `TimelineHandle` 在监听 `watch::Receiver<Arc<TimelineSnapshot>>` 时，使用最小 `33ms`（约 30Hz）合并窗口推给回调；高速 token 流绝不会逐字跨桥，主线程和 JS 线程保持丝滑 60/120fps。
4. **类型规范**：
   - 所有强类型 ID（`HostId`、`WorkspaceId`、`SessionId`、`ProcId`、`DispatchId`）在 FFI 边界统一为规范字符串（UUID / `Display` 格式），内部在 Rust 侧严格反序列化校验；
   - `ProcInstance` 映射为 `{ proc_id: String, instance_gen: u64 }`；
   - 哈希摘要 `[u8; 32]` 统一为小写 64 字符 hex `String`（或 `Vec<u8>`，审批提交时校验长度 32 字节）；
   - 时间戳统一 `u64` 毫秒（仍严守内核/核心层禁止 ambient clock 铁律）。

### 2.2 导出对象与核心接口清单

| UniFFI 对象 | 对应 `octoii-host::app` | 暴露给移动端的精简操作 |
| :--- | :--- | :--- |
| **`FfiHost`** | `AppHost` | `new_fixture()`（确定性演示/测试夹具）、`connect_remote(config)`（E3 远程隧道）、`overview()`、`session(session_id)`、`timeline(proc)`、`terminal(proc)`、`settings()`、`create_session(workspace_id, title)`、`project_live_activity(now_ms, hide_titles)` |
| **`FfiOverviewHandle`** | `OverviewStore` | `snapshot()`、`project_groups(query)`（0ms 本地过滤/分组，含去噪副标题）、`subscribe(listener)`、`set_pinned(session_id, pinned)` |
| **`FfiSessionHandle`** | `SessionHandle` | `snapshot()`、`subscribe(listener)`、`action_dock(focus_proc, timeline_target)`、`proc_tree()`、`review_approval(ticket)`、`decide_approval(ticket, approved, review_digest_hex)`、`approve_workspace_config(digest_hex)`、`respond_text(request_id, text)`、`respond_secret(request_id, secret)`、`recover_writer()`、`load_worktree_patch(artifact_or_delivery)` |
| **`FfiTimelineHandle`** | `ProcTimelineHandle` | `snapshot()`、`subscribe(listener)`、`load_older(limit)`、`send_prompt(text, attachments)`、`cancel_turn(dispatch_id)` |
| **`FfiTerminalHandle`** | `TerminalHandle` | `snapshot()`（结构化行列单元格 + 样式）、`subscribe(listener)`、`write_input(bytes)`、`resize(cols, rows)` |
| **`FfiSettingsHandle`** | `SettingsStore` | `snapshot()`、`subscribe(listener)`、`update_preferences(patch)`、`list_synced_home()`、`read_synced_home(path)`、`write_synced_home(path, content, expected_rev)`、`pair_remote_host(uri, sas_confirmed)` |
| **`FfiSubscription`** | `AbortOnDrop` | `cancel()`（幂等；Drop 时自动取消后台订阅任务） |

### 2.3 关键数据模型（与现有 `octoii-host` 1:1 对齐，零 Plan / WorkMode 残留）
- `FfiOverviewGroup` / `FfiSessionRow`：保留 `needs_attention_dot`（单钴蓝点规则）、去噪后的 `subtitle`（有 `summary` 时不重复 `"Blocked · "` 前缀）、`blocked`、`running`、`has_changes`、`unread_done`、`pinned`。
- `FfiTimelineSnapshot` / `FfiTimelineTurn`：
  - `user: Option<FfiUserPrompt>`（正文、附件、时间戳）
  - `work: Option<FfiTurnWork>`（`Working { started_ms, active_steps }` 或 `Settled(FfiRunFold)`）
  - `assistant_markdown: String`（直接交给 `react-native-enriched-markdown`）
  - `is_streaming: bool`（驱动 `EnrichedMarkdownText` 的 `streaming` 尾部柔显模式）
  - `checkpoint: Option<String>`
- `FfiActionDockSnapshot`：`child_approvals`、`prompts`（`Approval` / `WorkspaceConfigReview` / `Question` / `SecretRequest`，均带 `requires_biometrics` 与 `review_digest_hex`）、`read_only_subproc`。
- `FfiPatchDocument` / `FfiPatchFile` / `FfiPatchHunk` / `FfiPatchLine`：直接透传 `octoii_host::app::diff` 解析结果，JS 侧零 diff 解析。

---

## 3. 本地 Expo Module（`modules/octoii-host-native`）设计

采用官方 **Expo Modules API**（基于 React Native New Architecture JSI，不使用旧版 RCTBridge）：

1. **宿主生命周期与句柄表（Swift / Kotlin）**：
   - Native Module 内部维护轻量 `handles` 字典（`handleId -> FfiSessionHandle / FfiTimelineHandle / FfiTerminalHandle / FfiSubscription`），避免把裸指针暴露给 JS；
   - `openSession(sessionId) -> sessionHandleId`、`closeHandle(handleId)` 配合 React `useEffect` cleanup 精准释放 Rust 侧订阅；
   - Rust 回调在后台线程触发，Native Module 将序列化后的强类型字典/payload 通过 Expo `sendEvent("onOverview" | "onSession" | "onTimeline" | "onTerminal", ...)` 发往 JS，JS 侧用 `useSyncExternalStore` 按 `handleId` 局部更新订阅组件。
2. **一等原生扩展能力同模块收敛**：
   - `OctoiiLiveActivityModule`：封装 iOS `ActivityKit`（启动、更新、结束灵动岛与锁屏活动），直接消费 `FfiHost.project_live_activity(...)` 输出的零明文 `LiveActivitySnapshot`；
   - 预留原生选区菜单扩展点（针对 `Cite | Copy`）。
3. **构建体验（Prebuild / CNG）**：
   - 因包含 Rust `XCFramework` 与 WidgetKit 扩展，项目采用 **Expo Prebuild + Custom Dev Client**（不走 Expo Go）；
   - `scripts/build-mobile-ffi.sh` 负责 `cargo build --release --target aarch64-apple-ios-sim`（开发）或双架构（真机发布）+ `uniffi-bindgen generate --language swift` + `xcodebuild -create-xcframework`，产物输出至 `apps/octoii-mobile/modules/octoii-host-native/ios/Frameworks/OctoiiHostFFI.xcframework`（纳入 `.gitignore`，CI/本地脚本可复现构建）。

---

## 4. Expo 移动端 UI 技术栈与阅读器选型

| 能力域 | 选定组件 | 选型理由 |
| :--- | :--- | :--- |
| **应用框架** | Expo SDK（最新稳定版，`newArchEnabled: true`，`pnpm`） | CNG / Prebuild、原生模块生态完整、EAS 构建与未来 Android 路径平滑 |
| **原生导航 & Sheet** | `expo-router` + `react-native-screens` | 真 `UINavigationController` 边缘右滑返回、原生 `formSheet` 档位弹窗（`sheetAllowedDetents`），零 JS 手势冲突 |
| **Thread Markdown 阅读器** | **`react-native-enriched-markdown`**（Software Mansion） | Fabric 纯原生文本（零 WebView）、C++ `md4c`、Tree-sitter 代码高亮 + Copy/折行顶栏、GFM 表格、内置 `streaming` 尾部柔显、真原生拖选 |
| **Thread 虚拟列表** | **`@legendapp/list`**（LegendList） | 专为 AI 流式对话设计：`initialScrollAtEnd`、`maintainScrollAtEnd`、非倒置双向历史分页（直连 `load_older`）、悬浮 Composer 适配极佳 |
| **键盘跟随与安全区** | **`react-native-keyboard-controller`** + `react-native-safe-area-context` | 原生级交互下拉收起软键盘 + Bottom Island 零抖动跟手抬升 |
| **iOS 27 原生质感** | **`expo-glass-effect`** + **`expo-symbols`** + `expo-haptics` | 真 `UIGlassEffect` 液态玻璃、真 SF Symbols（含 `stop.fill` 统一字形）与物理状态跃迁轻触觉 |
| **安全与系统能力** | `expo-local-authentication`、`expo-secure-store`、`expo-camera`、`expo-speech-recognition`、`expo-notifications` | Face ID 审批、Keychain 凭据托管、扫码配对、原生语音听写、APNs 推送 |
| **按需 PTY 终端（E2）** | **`@shopify/react-native-skia`** | 直接 GPU 绘制 Rust `TerminalSnapshot` 等宽格网与 ANSI 配色，60/120fps 且零 WebView |

---

## 5. 移动端版式、盒模型与设计精修铁律

完整继承并固化前期实拍验收确立的视觉与盒模型标准（[docs/UI_DESIGN.md](/Users/devxiyang/code/devxiyang/octoii/docs/UI_DESIGN.md)）：

### 5.1 两种版式（手机端永远零多窗格分屏）
1. **Phone Stack**（iPhone 全方向、iPhone Duo 折叠态、iPhone Duo 展开竖屏）：
   - **Home 屏**：根容器全出血 `GROUPED_CANVAS`（Light `#F2F2F7` / Dark `#000000`）直达 Status Bar 与 Home Indicator；分组卡片列表（`Host · Workspace`）采用无框圆角分组卡片 + 单钴蓝注意点 + 去噪副标题（有 `summary` 时去掉重复 `"Blocked · "`）+ 原生下拉刷新 + 安全滑动操作（仅 `Pin`，严禁滑动审批）；底部悬浮 **3 件套 Liquid Glass 拇指区**（`[⚙]`、`[🔍|≡]`、`[👁]`）精准消费 `insets.bottom`。
   - **Thread 详情屏**：根容器全出血 **`Canvas`**（Light `#FFFFFF` / Dark `#141416`）直达 Status Bar 与 Home Indicator（**零顶部色差断层**）；顶部安全区 Header（原生圆形 Liquid Glass 返回/菜单钮 + 标题与 `N Procs` 副标题）；中间 `@legendapp/list` 时间线 + 底部柔光渐隐遮罩；底部统一悬浮 **Bottom Island**（整合子 `Proc` 审批提示条 + `.sensitive()` 审批/问答/Secret 动作区 + 单行圆润输入胶囊 + 居中 Procs-only Liquid Glass 微胶囊），通过 `KeyboardStickyView` 丝滑跟手软键盘。
2. **Wide Mobile Master-Detail**（iPhone Duo 展开横屏 `951×669` 及全尺寸 iPad，横屏且可用宽度 `>= 760pt`）：
   - 外层全出血 `GROUPED_CANVAS` 延伸至横屏状态栏/电池环与底部 Home Indicator 后方；
   - 左侧无框 `Sessions` 列表（宽 `252pt`，中性圆角选中胶囊，精巧 `32×32pt` / `15pt` 顶栏按钮）；
   - 右侧单一圆角详情浮卡（**零分屏按钮、零 Tab、零 `✦` 装饰**）：
     - **严格上下 1:1 对称盒模型**：浮卡距物理顶边与物理底边均为 **`stageV = max(insets.top, 14)`**（实测对称 `14pt / 14pt`），右侧 `max(insets.right, stageV)` 避让 iPhone Duo 横屏右侧时钟/信号环；
     - **浮卡内部 Bottom Island** 使用 `max(bottomClearance - stageV, 14)` 保障交互控件稳稳避开 Home Indicator 与软件盘；
     - **跨栏顶栏水平基线对齐**：左侧栏顶栏与右侧详情卡顶栏同起点 `y = stageV`、同高度 `42pt`。

### 5.2 8 项设计师精修标准（全部纳入 E1/E2 验收）
1. **光学左主轴线（`x = 0`）**：`Working` 条、`Subagent` 行、`RunFold` 折叠行、展开步骤、正文、标题、代码块、表格统一锁死在同一条垂直左轴线。
2. **消除底部断头台截断**：时间线底部柔和渐隐遮罩 + 充足底边距，代码块默认支持优雅折行/切换。
3. **跨栏水平基线对齐**：Wide Mobile 双栏顶栏像素级同高同线。
4. **显式 Markdown 标题字阶与 3:1 上宽下紧间距**：Body `15pt`（行高 `1.58`）、H1 `20pt` / H2 `17.5pt` / H3 `15.5pt`，段前留白约为段后 3 倍。
5. **轻量行内代码与紧凑代码块**：行内代码 `12.5pt` 轻胶囊；代码块顶栏紧凑、带语言名 + 一键 Copy。
6. **侧栏降噪与中性选中态**：有具体 `summary` 时去掉重复 `"Blocked · "` 前缀；中性灰圆角选中胶囊，零刺眼大蓝条。
7. **Bottom Island 对比度与次按钮克制**：浮岛极细描边 + 柔和阴影；审批 `Digest` 抽屉用更深一阶凹陷底色清晰分层；`Deny` 采用干净中性 `Ghost` 样式搭配高对比单色 `Approve` 主按钮。
8. **去 `✦` 装饰与空态审批居中平衡**：标题栏去 `✦`；无消息但存在待审批时在上方居中呈现克制提示（`"Waiting for your decision"`）。

---

## 6. 旧移动端替换与仓库清理策略

为彻底消除“两套移动端并存”的维护负担，替换动作纳入 **Stage E1 收口门禁**：
1. 在 E1 期间新建 `crates/octoii-ffi` 与 `apps/octoii-mobile`，在 `iPhone 18 Pro Max` 与 `Octara 0.6.1 iPhone Duo` 真实 iOS 27.2 模拟器上跑通并完成视觉与交互验收；
2. E1 验收通过后，**立即清理**：
   - 删除 `apps/octoii-ios/` 整个目录并从根 `Cargo.toml` workspace members 移除；
   - 删除 `crates/octoii-ui/src/mobile/` 以及 `ShellPlatform::Mobile` / `uses_mobile_track` 路由分支，使 `crates/octoii-ui` 回归纯粹的桌面端 UI crate；
   - 同步更新 `tools/check_layers.py`、`docs/ARCHITECTURE.md` 与 `docs/UI_DESIGN.md`，将 `RFC-0016` 标记为 `Superseded (Mobile rendering superseded by RFC-0018)`。

---

## 7. 分阶段实施路线与验收门禁

### Stage E1：Rust FFI 通路 + Expo 骨架 + Fixture 全流程实拍 + 替换旧移动端
- **交付内容**：
  1. `crates/octoii-ffi`（UniFFI 暴露 `FfiHost`、`FfiOverviewHandle`、`FfiSessionHandle`、`FfiTimelineHandle`、`FfiSubscription`，覆盖 `FixtureBackend::demo()` 全数据）+ `scripts/build-mobile-ffi.sh`（编 `OctoiiHostFFI.xcframework`）。
  2. `apps/octoii-mobile`（`pnpm` + Expo New Arch + `expo-router` + 本地 Swift Expo Module `octoii-host-native` + `react-native-enriched-markdown` + `@legendapp/list` + `react-native-keyboard-controller` + `expo-glass-effect` + `expo-symbols`）。
  3. 完整实现 **Phone Stack（Home + Thread 详情 + `RunFold` + `StepInlineDiff` + `ActionDock` 含多页审批/问答/Secret + Bottom Island）** 与 **Wide Mobile Master-Detail（iPhone Duo 横屏 1:1 对称盒模型 + 零分屏）**。
  4. 删除 `apps/octoii-ios/` 与 `crates/octoii-ui/src/mobile/`，更新 `tools/check_layers.py` 与文档引用。
- **验收门禁**：
  - Rust 全门禁：`cargo fmt --check`、`cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`、`cargo test -p octoii-ffi -p octoii-ui -p octoii-desktop --locked`、`cargo check -p octoii-ffi --target aarch64-apple-ios --locked`、`python3 tools/check_layers.py --slice3-exit`（验证 iOS 图零 `octara`）。
  - Mobile 门禁：`pnpm typecheck`、`pnpm test`、`expo prebuild --platform ios` + `xcodebuild` 模拟器构建成功。
  - **真机模拟器实拍验收**：`iPhone 18 Pro Max`（Home Light/Dark + Thread 详情 Light/Dark，验证顶部 Status Bar 与底部 Home Indicator 100% 同色出血）+ `Octara 0.6.1 iPhone Duo`（横屏 Master-Detail Light/Dark，验证上下 `14pt / 14pt` 严格对称、顶栏 42pt 跨栏对齐、Markdown 代码高亮/表格、`RunFold`、审批 Island 与键盘跟随）。

### Stage E2：极致阅读器增强 + 辅助原生 Sheet（Diff / Proc 树 / PTY）
- **交付内容**：
  1. 完善 `react-native-enriched-markdown` 流式渲染、`[ Cite | Copy ]` 手选引用进草稿胶囊、`RunFold` 延迟步骤骨架屏与长命令尾行截断。
  2. 原生 `formSheet` 档位弹窗承载：只读 **`PatchView` Unified Diff**（消费 `FfiPatchDocument`）、**`Proc` 树切换 Sheet**、**按需 PTY 终端视图**（`@shopify/react-native-skia` 渲染 `FfiTerminalHandle`）。
  3. 完整单元测试与真实模拟器交互回归。

### Stage E3：真机远程日用闭环（远程隧道 + 生物识别 + 语音 + 灵动岛 + Synced Home）
- **交付内容**：
  1. `FfiHost::connect_remote(...)` 接通真实 `octoii-tunnel`（E2EE QUIC / X-Wing）+ `expo-camera` 扫码配对 + 6 位 SAS 核验 + `expo-secure-store` Keychain 凭据托管。
  2. `expo-local-authentication` Face ID 审批门禁（与 `requires_biometrics` 绑定）。
  3. 语音听写与长按对讲机（`expo-speech-recognition` + `expo-haptics`）。
  4. `plugins/with-live-activity.ts` + `ActivityKit` WidgetKit 灵动岛与锁屏 Live Activity（消费 `project_live_activity`，零明文敏感载荷）。
  5. Settings（外观 / Remote Hosts / Synced Home `MEMORY.md` 预算与编辑 / 安全设置）。
