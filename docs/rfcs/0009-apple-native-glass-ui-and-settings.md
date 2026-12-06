# RFC-0009：Phase 5C Apple 原生玻璃界面、独立 Settings 窗口与 macOS / iOS 双端体验规格

- **状态**：Accepted（按 5C-0 → 5C-1 → 5C-2 分阶段实施）
- **日期**：2026-12-06
- **渲染与工具链基线**：`octara* 0.7.0`（`octara`、`octara-kit`、`octara-markdown`、`octara-modules`、`octara-host-native`、`octara-render-metal`、`octara-inspect`）+ `octara-cli 0.7.0`（全局技能 `~/.agents/skills/octara`）
- **前置基线**：`main` `e53e24a`（Phase 5B 全量完成 + [UI_DESIGN.md](../UI_DESIGN.md) 视觉定标）
- **关联文档**：[UI_DESIGN.md](../UI_DESIGN.md) · [ARCHITECTURE.md](../ARCHITECTURE.md) · [RFC-0004](0004-octara-display-server.md) · [RFC-0006](0006-unified-shell-and-directives.md) · [RFC-0007](0007-browser-and-headless-operations.md) · [RFC-0008](0008-memory-mesh-mobile-and-extensibility.md)

---

## 0. 背景、目标与设计演进边界

### 0.1 为什么需要本 RFC
Phase 5A/5B 期间，[RFC-0006 §0.2](0006-unified-shell-and-directives.md) 刻意要求 M3A 首版采用“零主题定制、纯默认控件”的极速验证策略，以优先打通底层内核、PQC 隧道、Headless/Native 浏览器、跨机 Mesh、Memory 与 Schedules。

如今 Phase 5B 底座已全面就位，而桌面端当前 UI 暴露出明显短板：
1. 顶栏与窗格头栏充斥纯文字按钮，缺少统一矢量图标与视觉留白；
2. 缺乏 `Left` 零顶栏高屏占比侧栏模式，窗格与侧栏间存在生硬分割线与重描边；
3. 输入区仍为单行 `text_field`，缺少多行悬浮 Composer、内联 `Cite` / 附件托盘与居中双轴阅读秩序；
4. Phase 5B 新增的 Daemon 状态、Remote Hosts / iOS 扫码入网、Providers & Models、Memory / Schedules / Scripts 与安全策略缺少集中、体面的原生 **Settings 独立窗口** 入口；
5. iOS / iPadOS 原生随身控制台尚未落地可执行 App 工程。

本 RFC 正式替代 RFC-0006 中“首版禁用自定义主题与材质开关”的阶段性限制，进入 **Phase 5C（macOS + iOS / iPadOS 极致打磨）**，同时**完整保留** RFC-0001 至 RFC-0008 确立的全部架构边界、安全红线与状态所有权契约。Windows 桌面视觉精修暂缓至 Phase 5C 之后，确保 Apple 双端达到可日常主力使用的原生完成度。

> **命名纯粹性边界**：本 RFC 第 0.2 节与 `docs/rfcs/assets/0009-rex-ref/` 仅作为设计调研阶段对本机 `/Applications/Rex.app` 实机交互与视觉标杆的参考留档；所有生产代码、面向用户文案与 [UI_DESIGN.md](../UI_DESIGN.md) 继续严格保持零外部产品名。

### 0.2 Rex UI 实机调研参考图索引（10 张）

实机试用 `/Applications/Rex.app` 并逐屏抓图，沉淀为 10 张参考资产（位于 [`docs/rfcs/assets/0009-rex-ref/`](assets/0009-rex-ref/)），每张图直接对应本 RFC 的核心视觉与交互标准：

| 编号 | 截图引用 | 对应场景 | 提炼的核心设计标准 |
| :--- | :--- | :--- | :--- |
| R1 | [`rex_left_sidebar.png`](assets/0009-rex-ref/rex_left_sidebar.png) | **Left Sidebar 模式（三窗格）** | **右侧零顶栏**，所有 L1 内容圆角 Pane 直接从 `y = 6px` 顶天立地至 `bottom = 6px`；左侧毛玻璃栏顶行与红黄绿交通灯齐平，纯细线矢量图标零文字；底部仅留 3 枚低对比工具小图标；分组标题与 `PillRow` 共用单铅垂线；**仅当前激活/悬停 Pane 显现右上 5 枚微图标**，非激活 Pane 头栏柔和降暗。 |
| R2 | [`rex_main.png`](assets/0009-rex-ref/rex_main.png) | **Above 顶栏模式（单窗格）** | 单层 `42px` L0 浮动顶栏：`[● ● ●] [总览堆叠图标] [当前 Session 胶囊]` — 大片拖动留白 — `[Activity] [⌘] [+]`；L1 内容面板采用连续曲率大圆角与极淡玻璃边缘高光。 |
| R3 | [`rex_sidebar.png`](assets/0009-rex-ref/rex_sidebar.png) | **Above 顶栏模式（三窗格）** | Session 胶囊内置微缩 `CardDeckIcon` 直观映射分屏结构；所有 L1 Pane 共享一条水平顶边基线，窗格间通过 `6px` 毛玻璃间隙自然分隔并充当拖拽调整手柄。 |
| R4 | [`rex_palette.png`](assets/0009-rex-ref/rex_palette.png) | **Command Palette 浮层** | 顶部居中毛玻璃圆角悬浮卡，顶部内嵌圆角搜索框，**当前选中行采用纯系统蓝实心高亮**，右侧无衬线清晰快捷键（零缺失字形豆腐块），底部静默快捷键提示栏。 |
| R5 | [`rex_activity.png`](assets/0009-rex-ref/rex_activity.png) | **Activity / Radar 浮层** | 锚定在激活的 `👁` 图标正下方（图标带柔和圆底选中态），极简毛玻璃卡片承接跨进程活动流，底部内嵌全胶囊 `Filter` 过滤框。 |
| R6 | [`rex_settings.png`](assets/0009-rex-ref/rex_settings.png) | **独立 Settings 窗口 · General** | 独立无边框双栏原生窗口：左栏 `~210px` 含交通灯、全胶囊 `Search Settings`、顶部专属守护进程状态卡、彩色圆角图标导航；右栏顶配 `< \| >` 历史前进后退胶囊 + 粗体页标题 + **L1 圆角分组卡片（Grouped Cards）**，行间极淡细线、控件统一右齐。 |
| R7 | [`rex_settings_server.png`](assets/0009-rex-ref/rex_settings_server.png) | **Settings · Daemon / Server 详情** | 顶部运行状态卡（图标 + 状态 + 运行时长 + 柔和红 Danger 操作胶囊）、版本兼容校验卡片、网络/Tailscale 一键接入卡片。 |
| R8 | [`rex_settings_hosts.png`](assets/0009-rex-ref/rex_settings_hosts.png) | **Settings · Remote Hosts** | 简洁空态引导卡 + `Add Remote Host…` 胶囊按钮；下方**双栏“在其他设备使用”卡片**（左：**Use on iOS and iPadOS** 扫码配对入口，右：**Set up a new server/host** 跨平台引导）及底部 SSH/网络扩展卡。 |
| R9 | [`rex_settings_interface.png`](assets/0009-rex-ref/rex_settings_interface.png) | **Settings · Interface 可视化选择** | 用**缩略窗口图**选 `Color scheme (Auto / Light / Dark)`、用**材质球缩略图**选 `Interface style (Classic / Glass)`（系统蓝外环标示当前选中）；下方 `Tint with theme` / `Pane material`、`Toolbar layout` 带图标分段胶囊与 `Pane style (Comfortable / Compact)`。 |
| R10 | [`rex_settings_themes.png`](assets/0009-rex-ref/rex_settings_themes.png) | **Settings · Themes 主题预览卡** | 按 `Light Mode` / `Dark Mode` 分区，使用带 **`Aa` + `~/` + 8 色调色板圆点**的可视化卡片直观预览配色主题，配扩展色板开关与主题导入入口。 |

#### 关键参考图直览

**主窗口双布局与悬浮浮层（R1–R5）**

![R1 Left Sidebar 三窗格零顶栏布局](assets/0009-rex-ref/rex_left_sidebar.png)
*图 R1：Left Sidebar 模式下右侧 L1 窗格顶天立地、激活窗格独占 5 枚微图标、左侧栏纯图标顶/底条*

![R2 Above 单窗格布局](assets/0009-rex-ref/rex_main.png)
*图 R2：Above 模式 `42px` 浮动顶栏与单 Pane 连续曲率圆角*

![R3 Above 三窗格分屏](assets/0009-rex-ref/rex_sidebar.png)
*图 R3：Above 模式三窗格齐平基线与 `CardDeckIcon` 映射*

![R4 Command Palette 悬浮卡片](assets/0009-rex-ref/rex_palette.png)
*图 R4：毛玻璃 Command Palette、系统蓝高亮选中行与底部动作提示条*

![R5 Activity / Radar 锚定浮层](assets/0009-rex-ref/rex_activity.png)
*图 R5：锚定式 Activity 浮层与底部全胶囊 Filter*

**独立原生 Settings 窗口（R6–R10）**

![R6 Settings General 与双栏 Grouped Card](assets/0009-rex-ref/rex_settings.png)
*图 R6：双栏独立 Settings、顶部状态卡、彩色圆角图标导航与 `< | >` 历史胶囊*

![R7 Settings Daemon / Server 详情](assets/0009-rex-ref/rex_settings_server.png)
*图 R7：守护进程状态卡、版本兼容性行与 Tailscale 接入卡*

![R8 Settings Remote Hosts 与双栏跨端卡](assets/0009-rex-ref/rex_settings_hosts.png)
*图 R8：Remote Hosts 与双栏“iOS/iPadOS 扫码 + 新主机部署”入口*

![R9 Settings Interface 可视化选择器](assets/0009-rex-ref/rex_settings_interface.png)
*图 R9：Color scheme 窗口缩略图、Classic/Glass 材质球、Toolbar layout 图标分段胶囊*

![R10 Settings Themes 可视化主题卡](assets/0009-rex-ref/rex_settings_themes.png)
*图 R10：Light/Dark 分区与 `Aa + ~/ + 8 色点` 主题预览卡*

---

## 1. 视觉语言与 `octara 0.7.0` 设计系统架构

### 1.1 Zero-Line Glass Calm 视觉法则
与 [UI_DESIGN.md](../UI_DESIGN.md) 保持单一真源，所有界面严格执行以下 4 条硬规范：
1. **零结构分割线、零装饰重描边**：禁止在侧栏与画布之间、窗格与头栏之间、Settings 导航与内容之间绘制生硬的 `1px` 结构分割线；禁止给搜索框、分段器、关态 Switch、代码块或 Inline Diff 套硬描边外框。层级仅由校准后的明暗阶梯、连续曲率圆角（`14px`）、`6px` 呼吸间隙与极淡玻璃微亮边建立。
2. **Dark 反差沉静阶梯 × Light 通透层级**：
   - **L0 窗底与侧栏**：Dark `#242426`（刻意略亮于 L1，令内容区沉静下沉）/ Light `#F0F1F3`（`Glass` 下叠加原生 Vibrancy）；
   - **L1 内容 Pane 与 Grouped Card**：Dark `#18181A`（`Classic` 98% / `Glass panes` 88%）/ Light `#FFFFFF`；
   - **L2 内嵌软抬升面**：Dark `#1E1E21`（紧致 `+6` sRGB 步进）/ Light `#F5F5F7`（浮于 L0 上的胶囊/圆钮用 `#FFFFFF` + 轻阴影）；
   - **交互色阶**：Hover Dark `#27272B` / Light `#E8E9EC`；Selected Dark `#313135` / Light `#E0E2E6`；Pressed Dark `#3C3C40` / Light `#D6D8DD`；
   - **文字与系统语义色**：Text `#F2F2F4` / `#161618`；Muted `#98989D` / `#6C6C72`；Subtle `#68686E` / `#96969C`；系统蓝 Accent Dark `#007AFF` / Light `#0061F6`；Success / Warning / Danger 采用 Apple HIG 语义色。
3. **三层景深法则（Z0 / Z1 / Z2）**：
   - **Z0（Window & L1 Panes）**：L0 使用原生窗口材质，L1 Pane 采用连续曲率圆角与微亮边缘；
   - **Z1（Inline Reading Content）**：Agent 流内用户气泡、代码块、无框 Inline Diff、Directive 与悬浮 Composer 零投影，贴面清晰如纸墨；
   - **Z2（Floating Overlays）**：`CommandPalette`、`Activity`、`ChoiceMenu`、`ActionMenu`、`[ Cite  Copy ]`、`Jump to latest` 使用 `Material::GlassRegular` / `GlassThick` 与克制阴影。
4. **偶数像素栅格 × 全量 Phosphor Icons × 原生指针语法**：
   - 所有布局间距、圆角、控件高度与图标槽位严格取偶数（`2, 4, 6, 8, 12, 14, 16, 20, 24, 28, 36, 42, 44`），仅字号与行高遵循光学文本比例；
   - 顶栏、侧栏、窗格头栏彻底消灭纯文字按钮，100% 采用 `octara_kit::icons`（Phosphor `IconWeight::Regular` 用于常态/工具栏，`IconWeight::Fill` 用于激活/实心徽标）；快捷键徽标使用系统无衬线字体与等宽数字，零缺失字形豆腐块（`▯`）；
   - 非文本 chrome 统一 `.select_none()`，指针语义严格区分 `Arrow` / `IBeam` / `PointingHand` / `ResizeColumn` / `ResizeRow`。

### 1.2 `octara 0.7.0` 底层 API 精确映射
禁止在业务视图中散落硬编码 `rgb(...)` 或手写阴影/材质 hack，全部通过 `octara 0.7.0` 正式原语绑定：

| 设计概念 | `octara 0.7.0` 原生 API | 说明 |
| :--- | :--- | :--- |
| 窗口材质（`Glass` / `Classic`） | `WindowMaterial::Vibrancy(VibrancyMaterial::UnderWindowBackground)` / `WindowMaterial::Opaque` + `WindowDefinition::material_with(...)` | 响应式切换，系统开启「降低透明度」时自动退化到 `opaque_glass_fallback` |
| 面板与浮层材质 | `Styled::material(Material::{Surface, Elevated, GlassThin, GlassRegular, GlassThick, GlassChrome})` | L1 Pane（常规/Glass panes）与 Z2 浮层统一走原生材质管线 |
| 连续曲率圆角与胶囊 | `Styled::shape(Shape::{Concentric, Capsule, Circle, Rounded})` | Pane、Grouped Card、Toggle、Segmented、Search 全面消除生硬几何角 |
| 主题与多套配色包 | `octara::ThemePack` + `octara_kit::theme::theme_pack(...)` + `ColorToken` / `Radius` / `Font` | 内置多套 Light/Dark 配色包集中定义并派生终端 ANSI 16 色 |
| 矢量图标系统 | `octara_kit::icons::{PhosphorIcon, IconWeight::{Regular, Fill}}` | 零外部图标字体依赖，图标自动继承前景色 |
| 多行悬浮 Composer | `octara_markdown::MarkdownComposer` + `octara_kit::text_area` + `TextInput::submit_on_enter()` | 原生支持 IME 安全输入、`/` 与 `@` 光标锚定补全、原子引用胶囊折叠 |
| 独立原生 Settings 窗口 | `octara::WindowActions::open_window(WindowOptions, build)` + `WindowOptions::persistence_key` | macOS 真多窗口独立生命周期、位置尺寸持久化 |
| 组件溯源与视觉审计 | `#[ui]` + `test_id` + `octara check` / `octara audit --json` / `octara launch` / `octara run` | 所有自定义设计原语标 `#[ui]`，自动输出文本裁切、无障碍名与像素截图 |

### 1.3 `crates/octoii-ui/src/design/` 单一真源目录
在 `crates/octoii-ui` 中新增 `design/` 子模块（**零 OS 依赖，确保 `aarch64-apple-ios` 绿通**），向下封装 `octara 0.7.0` 原语，向上同时服务 macOS 主窗口、Settings 窗口与 iOS / iPadOS App：

```text
crates/octoii-ui/src/design/
  ├── mod.rs          # 公共导出与 #[ui] 边界
  ├── tokens.rs       # 偶数像素栅格、Z0/Z1/Z2 景深、尺寸与间距常量
  ├── theme.rs        # OctoiiThemePack（内置 Light/Dark 主题元数据 + ANSI 派生）
  ├── icons.rs        # 语义 Phosphor 图标映射 + Settings 彩色圆角图标徽章
  ├── surfaces.rs     # PaneFrame（激活/静默头栏 + 5 微图标）、GroupedCard、FloatingPanel、HoverGapHandle
  ├── controls.rs     # IconAction、ActionButton、ToggleSwitch、SegmentedPill、InlineStepper、FramelessSearch、Keycap
  ├── navigation.rs   # PillRow、CardDeckIcon（含 6px 状态点）、SessionCapsule、DaemonStatusCard、SettingsNavRow、VisualOptionCard、ThemeSwatchCard
  ├── stream.rs       # CenteredReadingAxis、UserBubble、ThinkingDisclosure、ToolRow、FramelessInlineDiff、DirectiveCard、SecuritySurfaceCard
  ├── composer.rs     # FloatingComposer（多行 text_area/MarkdownComposer + Cite/附件托盘 + 底行触发器与 Send/Stop）
  └── gallery.rs      # 独立 Component Gallery 视图（仅用于 5C-0 亮/暗双色真机验收，不耦合正式主窗口状态）
```

---

## 2. 主窗口壳子：四向导航布局（`Left` 默认 / `Above` / `Right` / `Below`）+ `Focus`

严格保持 [RFC-0006 §1.2](0006-unified-shell-and-directives.md) 的三层空间模型（`Host → Workspace → Session`）与“1 打开 Session = 1 Tab 条目 = 1 棵 `SplitTree<Pane>`”，并将导航外观升级为完整的**四向可配置壳子布局**。

### 2.1 `ChromeMode` 与 `ToolbarLayout` 映射关系
- 保留规范枚举 `ChromeMode::{Sidebar, TopTabs, Focus { follow }}` 及规范动作 `chrome.toggle_layout` / `chrome.set_mode`；
- 在客户端外观设置中正式支持四向 `ToolbarLayout::{Above, Left, Right, Below}`（**默认 `Left`**）：
  - `ToolbarLayout::Left` / `ToolbarLayout::Right` ↔ 纵向毛玻璃侧栏（复用同一侧栏组件，仅镜像 `[Sidebar, Panes]` 与 `[Panes, Sidebar]` 顺序，支持 `⌘/` 折叠；`Right` 模式下窗口左上角为原生红黄绿交通灯保留克制安全区，右侧栏顶行纯图标右齐，所有 L1 Pane 依然顶天立地）；
  - `ToolbarLayout::Above` / `ToolbarLayout::Below` ↔ 横向 `42px` 浮动条（复用同一横向胶囊条组件，仅镜像 `[Strip, Panes]` 与 `[Panes, Strip]` 顺序；`Below` 模式下所有 L1 Pane 从顶边通高展开，底部 `42px` 浮动条居中/对齐承接 Session 胶囊与工具图标）；
  - `ChromeMode::Focus { follow }` 保持专注全屏沉浸模式，任何方向布局下均可一键切入/退出。

### 2.2 `Left` 侧栏模式（macOS / iPadOS 默认，对照 R1）
1. **右侧零顶栏**：当侧栏展开或折叠时，主画布区域**无顶部标题栏**，所有 L1 圆角 Pane 直接自 `y = 6px` 延伸至 `bottom = 6px`（右侧留 `6px` 边距），最大化垂直阅读与编码视野。
2. **左侧毛玻璃侧栏（默认 `228 pt`，可拖拽在 `160–280 pt` 间调整）**：
   - **顶行（`42px`，通过 `cx.window_chrome()` 与红黄绿交通灯齐平）**：
     - 左：`[● ● ●]`（原生交通灯占位）+ `[SidebarToggle]`（Phosphor `SIDEBAR_SIMPLE`）；
     - 中：弹性 `window_drag_region(true)`；
     - 右侧动作贴边排列。宽度至少 `226 pt` 时显示 Activity、Command Palette 与 New Session。`196–225 pt` 时前两项收入 `…` 毛玻璃菜单，保留 New Session。`160–195 pt` 时三项均收入菜单。
   - **中部滚动列表（`16px` 单铅垂线）**：
     - 轻量分组头：`Host`（多机在线时显示）→ `Workspace`（安静 11–12px Muted 标题，右侧悬停显示 `+` 新建 Session，空态含 `+ Add Folder…`）；
     - Session 行采用全胶囊 `PillRow`：左侧 `20×20` `CardDeckIcon`（按该 Session 的 `SplitTree` 结构绘制 1–3 张微缩卡片，右上角叠加 `6px` 语义状态点：`Blocked` 琥珀、`Working` 蓝、`Error` 红，绝不挤压标题对齐）+ 标题 + 右侧极轻子 Proc 计数徽标；
     - 侧栏本地 Filter 激活或 Radar 过滤激活时，保持 `Host → Workspace` 骨架不变、原地过滤并隐藏空组。
   - **条件式 Schedules 轻锚点**：仅当用户存在 `>= 1` 条 `Schedule` 时，在底部工具条上方静默显示一行 `⏰ Schedules · N`（遵循 [RFC-0008 §4.4](0008-memory-mesh-mobile-and-extensibility.md)）。
   - **底行工具条（`36px`，纯低对比小图标）**：
     - 左：`[Filter]`（原地开关侧栏过滤框）；
     - 右：`[Daemon / Settings]`（点击直开独立 Settings 窗口，`⌘,` 同效）`[Remote Hosts]`（直开 Settings 的 `Remote Hosts` 分页）。
3. **侧栏折叠态**：折叠后左上角仅在 `L0` 交通灯旁保留一枚极轻悬浮展开按钮，或自动切换为 `Above` 极简顶条，确保不遮挡内容。

### 2.3 `Above` 顶栏模式（对照 R2、R3）
- 顶部单层 `42px` L0 浮动条（`window_drag_region(true)`）：
  - 左：`[● ● ●]` `[All Sessions 堆叠图标]` `[当前及打开的 Session 胶囊条（内含 CardDeckIcon + 标题）]`；
  - 中：干净留白拖动区；
  - 右：`[Activity / Radar]` `[Command Palette]` `[New Session +]`。
- 所有 L1 Pane 从 `y = 42px` 下方齐平展开，滚动内容永远不与顶栏碰撞。

### 2.4 纯 L1 窗格与静默头栏（对照 R1–R3）
- 所有 Pane 地位平等（`Agent` / `Terminal` / `Browser` / `DocBlock` 任意分屏组合），无固定左右死槽；
- 窗格间距统一 `6px`（`Comfortable`）或 `4px`（`Compact`），由 `HoverGapHandle` 提供无形拖拽缩放与 `ResizeColumn` / `ResizeRow` 光标；
- **静默头栏（高度 `32px` Comfortable / `28px` Compact）**：
  - 左：语义 Phosphor 图标 + 短标题（必要时附极淡目录/分支名）；
  - 右：5 枚微图标（`Split Right`、`Split Down`、`Pop Out / Handoff`、`Zoom`、`Close`），**仅当前聚焦 Pane 或鼠标悬停时平滑显现**；其余非激活 Pane 头栏文字降暗并完全隐藏右侧图标；
  - `Terminal` / `Browser` / `Changes` 支持 `Show on hover` 自动隐藏头栏以获得极致沉浸。

### 2.5 毛玻璃浮层：Command Palette 与 Activity Popover（对照 R4、R5）
1. **Command Palette（`⌘K` / `⇧⌘P`，对照 R4）**：
   - 顶部居中 `Material::GlassThick` 连续曲率大圆角悬浮卡（宽 `440–520px`）；
   - 顶行内嵌全胶囊 `FramelessSearch`；
   - 列表项复用唯一 `ActionMeta` 注册表 + Session/Tab/Host 检索，**选中行采用纯系统蓝实心圆角胶囊高亮（白字）**，右侧整齐右齐无衬线快捷键（如 `⌘N`、`⌘T`、`⇧⌘G`）与二级子菜单 `>`；
   - 底部 `30px` 静默提示栏：`Change Keybinding [⌘↩]` · `Action [↩]` · `Dismiss [Esc]`。
2. **Activity / Radar Popover（`⌘.`，对照 R5）**：
   - 锚定于激活状态的 `👁` 图标正下方（`👁` 图标亮起柔和圆底底托）；
   - 按 `Blocked → Error → Working → Recent Done` 汇总跨 Host 进程与 OSC 终端活动，空态居中静默提示；
   - 底部内嵌全胶囊 `Filter` 过滤输入；点击任意条目一步直达对应 Session/Pane（或打开 `Peek`）。

---

## 3. Agent 居中阅读流与多行悬浮 Composer

将 Rex 的克制玻璃质感完整延伸至 Octoii 的核心 Agent-OS 工作面：

1. **居中双轴阅读列**：
   - 在任意宽度的 Agent Pane 内，正文流、悬浮 Composer 与状态元数据统一约束在 **`min(720px, pane_width - 32px)`** 居中列，左右边界严格对齐同一铅垂线，上下滚动视口保留 `12px` 呼吸留白。
2. **多行悬浮 Composer（`octara_markdown::MarkdownComposer` + `octara_kit::text_area`）**：
   - 外观：L2 柔和抬升连续曲率圆角胶囊（`16px` 圆角，零硬描边），随输入内容从 1 行平滑增高至多行（超上限内部滚动）；
   - 键盘行为：`Enter` 提交、`Shift+Enter` 换行、`/` 唤起光标锚定斜杠命令补全、`@` 引用文件/Proc/Memory（IME 组合态安全隔离）；
   - **顶部内联托盘**：按需显现 `Cite`（`AnchoredDraft`，含 Session/Proc/源码区间）与拖拽/选取的图片/文件附件胶囊，均支持一键移除；
   - **底部控制行（胶囊内部）**：
     - 左：极轻幽灵触发器 `[Model · effort]` `[RunMode (plan/ask/auto/full)]` `[Profile / Isolation]`（点击弹 Z2 `ChoiceMenu`，零表单弹窗）；
     - 右：附件图标按钮（`PAPERCLIP`）+ 圆形系统蓝 `Send` 按钮（运行中切换为柔和停顿 `Stop` 按钮）。
3. **扁平克制的 7 种 `ProcEntry` 与 6 种 Directive**：
   - 用户消息采用 L2 紧致圆角气泡（右对齐或轻底条），无厚阴影；
   - `Reasoning` 运行时单行动态摘要，结束后收折为 `▸ Thinking (1.4s)`；
   - `Action` 只读连续探测合批为 `• Explored N files`；**内联 Diff 零外框、隐藏噪杂 `@@` 块头**，红绿语义淡底色直铺，点击文件名开 `Peek`；
   - 6 种流式 Directive（`:::metrics`、`:::chart`、`:::diff`、`:::choice`、`:::ref`、`:::scene`）共用 `DocBlock` 原语与当前 `ThemePack` 语义色板；
   - `Terminal`（`octoii-term`）ANSI 16 色/选区色自动跟随所选 `ThemePack`，`Browser` 采用 hover-reveal 极简地址胶囊与租约状态轻点。

---

## 4. 独立原生 Settings 窗口架构（多窗口 × 9 大功能页）

对照 R6–R10，Settings 不再挤在主窗口抽屉中，而是作为**独立无边框 macOS 原生窗口**运行。

### 4.1 多窗口生命周期与外壳（对照 R6）
- **唤起方式**：`⌘,`、macOS 应用菜单 `Octoii → Settings…`、Command Palette `Settings`、侧栏底部 `[Daemon / Settings]` 或 `[Remote Hosts]` 图标；
- **单实例幂等**：通过 `WindowActions::open_window` 打开（默认 `760×580`，最小 `680×500`，`WindowOptions::persistence_key("octoii.settings")`），已打开时直接聚焦并路由到指定页（例如点侧栏地球图标直接聚焦到 `Remote Hosts`）；
- **双栏零分割线结构**：
  - **左导航栏（`210px`，L0 毛玻璃材质）**：
    - 顶行原生交通灯；
    - 全胶囊 `Search Settings` 输入框（实时模糊匹配全部 9 页的设置项标题、副标题与关键词，直接跳转到命中项）；
    - **顶部专属状态卡 `Octoii Daemon`**：彩色品牌徽标 + 粗体 `Octoii Daemon` + 次行实时状态（`Running · Unlocked` / `Locked` / `Stopped`），本身可点击进入 Daemon 详情页；
    - **分组彩色圆角图标导航**（`20×20` 彩色连续曲率底徽标 + 白色 Phosphor 图标 + 页面标题，选中项用柔和 L2 胶囊底托）。
  - **右内容区（L0 沉静底 + L1 Grouped Cards）**：
    - 顶行：`[< | >]` 历史前进后退合并胶囊 + 粗体当前页标题（可滚动内容自动在顶行下方柔化过渡）；
    - 内容体：多个带分组小标题的 **`GroupedCard`**（L1 `14px` 连续曲率圆角卡，内部行间仅 `1px` 极低不透明度细线，每行左为标题+说明、右为严格右齐的 `ToggleSwitch` / `SegmentedPill` / `InlineStepper` / `ChoiceMenu` / `ActionButton`）。

### 4.2 顶部状态卡 + 9 大功能页与后端绑定清单

| 导航项 | 图标色系 | 参考图 | 核心 Grouped Cards 与真实后端绑定 |
| :--- | :--- | :--- | :--- |
| **0. `Octoii Daemon`**（顶部状态卡） | 品牌渐变 | R7 | **运行状态卡**（在线时长、解锁态、活跃 Proc 数；锁定态显示 `Unlock…` 主钮，运行态显示柔和红 `Restart / Stop…` 按钮）；**Version & Compatibility**（内置 daemon 版本与协议 `octoii/v1` 兼容绿勾）；**Mesh & Tailscale**（本机 PQC `X25519MLKEM768` 监听状态、LAN mDNS 与 Tailscale 绑定状态）。 |
| **1. `General`** | 银灰 | R6 | **App & Updates**（当前版本与更新检查）；**Client Info**（本机 `Label` 如 `Xiyang's Mac`、允许本机 CLI/远程控制开关）；**Startup & Workspace**（启动恢复上次 Session、默认新建 Workspace 根目录、关闭活跃窗格默认后台 Detach 提示）。 |
| **2. `Remote Hosts`** | 紫色 | R8 | **Remote Hosts 列表卡**（空态引导或在线/离线 `HostProfile` 列表：OS/架构图标、`24x7 / gpu / chromium` 能力标签、LAN/Tailscale/Relay 实时延迟、一键 `Upgrade` 与 `Revoke`）+ `Add Remote Host…`（SSH Bootstrap 一行部署 / Invite 短码）；**双栏 “Use Octoii on Other Devices” 卡**（左：**Use on iOS & iPadOS** 点击弹出 5 分钟一次性 QR 二维码 + 6 位 SAS 核对引导，右：**Set up a new host** 复制验签安装命令）；**SSH & Relay 策略卡**（`allow_relay` 纯局域网开关、SSH Agent 来源）。*所有 peer 变更严格经 `SecuritySurface` 人类审批。* |
| **3. `Providers & Models`** | 蓝紫 | — | **Direct & ACP Drivers**（Codex / Claude Direct 登录状态检测、本地 ACP 驱动探测，恪守零 Hook 不改外部配置）；**Builtin API Keys**（按 Provider 写入 `Volume::Secrets`，仅显示已配置掩码与联通检测，绝不回显明文）；**Defaults & Budget**（默认 `default_model` 选择器与 `ProcBudget` `InlineStepper`：`max_depth` / 并发 / 超时上限）。 |
| **4. `Interface`** | 炭黑三色点 | R9 | **Appearance 卡**：左侧 3 张**窗口缩略图**选 `Color scheme (Auto / Light / Dark)` + 右侧 2 张**材质球缩略图**选 `Interface style (Classic / Glass)`（系统蓝选中环）；下方 `Tint with theme` Switch、`Pane material (Opaque / Glass)` 选择器与说明提示；**Toolbar 卡**：带图标四向分段胶囊 `Toolbar layout (Above \| Left \| Right \| Below)`、`Toolbar behavior`；**Panes & Typography 卡**：分段胶囊 `Pane style (Comfortable \| Compact)`、工具 Pane `Show on hover` 开关、UI 字号 `InlineStepper`。 |
| **5. `Themes`** | 调色板彩徽 | R10 | **Light Mode 卡**与 **Dark Mode 卡**（当前激活模式标 `— Active`）：横向排列 `ThemeSwatchCard`（展示 `Aa` 字体样例、`~/` 提示符胶囊、强调色块与 8 枚色板圆点，系统蓝选中环标示当前主题），支持 `Use extended theme palette` 开关；**Import Theme 卡**（导入 Ghostty / iTerm 配色文件生成自定义 `ThemePack`）。 |
| **6. `Terminal`** | 翠绿 `>_` | — | **Typography 卡**（等宽字体、字号 `InlineStepper`、行高）；**Behavior 卡**（光标形态 Block/Bar/Underline、Scrollback 行数上限、标准 OSC `9 / 133 / 777` 活动上报开关）。 |
| **7. `Shortcuts & Scripts`** | 深灰 `⌘` | — | **Keybindings 卡**（搜索过滤全部 `ActionMeta`，显示快捷键与 `BindingSource::{Default, Preset, UserConfig}` 来源与冲突警告，支持自定义录键）；**Scripts (`~/.octoii/scripts/`) 卡**（`init.ts` Last-Known-Good 状态、最近 `octoii config check` 诊断、`Check & Reload` 按钮）；**Agent Profiles (`agents/*.md`) 卡**（只读列出个人与仓库角色清单）。 |
| **8. `Memory & Schedules`** | 橙色 | — | **Memory (`Volume::Memory`) 卡**（按 `Global / Repo / Workspace` 分组展示条目数、Pinned 预算占用、搜索/查看/清理过期零命中条目）；**Schedules 卡**（汇总动态与脚本声明的 `Schedule`，支持启停 Toggle、一键 `Run Now` 与查看最近 10 次运行结果）。 |
| **9. `Security & Approvals`** | 盾牌蓝/红 | — | **Approval Auth 卡**（默认 `Explicit Confirm (Click / ⌘↩)`，可选开启 `Require Touch ID / Biometrics` 对应 `SecurityPreferences.require_biometrics`）；**Host Ceilings 卡**（逐台 Host 查看/配置独立执行上限 `Plan / Ask / Auto / Full`）；**Hard Invariants 说明卡**（只读明示：脚本/Peer 变更始终需人类审批、高危动作禁止裸 Space/Enter、Native WebView 与敏感子树禁止未授权截图）。 |

---

## 5. 偏好与状态持久化分层契约

严格承接 [RFC-0006 §1.3](0006-unified-shell-and-directives.md) 与 [RFC-0008 §4.1](0008-memory-mesh-mobile-and-extensibility.md)，Settings 中全部配置项按“是否跨设备同步、是否含敏感凭据”落入 **3 个正交层**，绝不混写：

| 层级 | Rust 载体 / 存储位置 | 归属与同步范围 | 具体字段示例 |
| :--- | :--- | :--- | :--- |
| **1. 跨设备 E2EE 业务偏好** | `octoii_core::Preferences`（`StateStore` Siphon 加密卷） | Daemon 写入，自动跨 Mac / Linux / iOS 同步 | `default_model`、`default_proc_budget`、`security.require_biometrics`、跨设备默认配色偏好 |
| **2. 本机外观与窗口状态** | `ClientAppearancePrefs`（本机 JSON / `octara` persisted state + `WindowOptions::persistence_key`） | **Client-local 独占**，绝不回写污染 Daemon | `color_scheme`、`interface_style`（Classic/Glass）、`glass_panes`、`tint_with_theme`、`toolbar_layout`（Left/Above）、`pane_style`（Comfortable/Compact）、`light_theme_id`、`dark_theme_id`、UI/终端字号与字体、窗口几何、侧栏宽度 |
| **3. 敏感凭据与密钥** | `Volume::Secrets` + 平台 Keychain | `octoii-runtime` / `octoii-daemon` 隔离管理，UI 只写不回显 | Builtin Provider API Keys、配对密钥、解锁凭证 |

```rust
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientAppearancePrefs {
    pub color_scheme: ColorSchemePref,       // Auto | Light | Dark
    pub interface_style: InterfaceStyle,     // Glass (default) | Classic
    pub tint_with_theme: bool,
    pub pane_material: PaneMaterial,         // Opaque | Glass
    pub toolbar_layout: ToolbarLayout,       // Above | Left (default) | Right | Below
    pub pane_style: PaneStyle,               // Comfortable (default) | Compact
    pub hover_tool_headers: bool,            // Terminal / Browser / Changes hover-reveal
    pub light_theme_id: String,              // e.g. "octoii-light"
    pub dark_theme_id: String,               // e.g. "octoii-dark"
    pub ui_font_size: u8,                    // default 13
    pub terminal_font_size: u8,              // default 13
}
```

---

## 6. iOS / iPadOS 原生同源落地规格（`apps/octoii-ios`，Phase 5C-2）

在 [RFC-0008 §3](0008-memory-mesh-mobile-and-extensibility.md) 的产品定位（纯 `Client` + 轻量 Siphon 同步节点，绝不本地跑重开发进程）之上，明确 5C-2 的原生工程与 UI 同源规格：

1. **工程结构与零重复 UI**：
   - 新增 `apps/octoii-ios`（薄原生启动壳 + `octara.toml` + Apple entitlements / Info.plist 模板），直接依赖 `crates/octoii-ui`（完整复用 `design/`、`model/`、`surface/`、`picker`、`approval`）与 `octara-host-native`（iOS Metal / `CAMetalDisplayLink` 后端）及 `octara-modules`（`webview` / `biometrics` / `haptics` / `secure-store` / `notifications` / `picker`）；
   - 使用 `octara modules merge` 合并权限与框架清单，使用 `octara dev --ios` / `octara run ios` / `octara bundle ios` 驱动模拟器与真机验证。
2. **iPhone（`Compact`）极致单手体验**：
   - **列表页**：复用 `design::surfaces::GroupedCard` 渲染原生 **iOS Inset Grouped 圆角卡片**（行高 `>= 48pt`，`CardDeckIcon` + 标题 + 状态摘要 + 右侧 disclosure chevron）；
   - **底部低矮拇指热区**：`44pt` 无文字、无硬分割线的纯 Phosphor 图标胶囊底栏（`Radar / Sessions / Hosts`），紧贴上方 `rounded_full` 悬浮快发 Composer（`+` 拍照/相册/引用、语音听写与发送；软键盘弹出时底栏自动让位）；
   - **零表单直发 × 3 级主 Host 路由**：遵循 [RFC-0008 §3.3](0008-memory-mesh-mobile-and-extensibility.md)（主力 Mac/PC → 在线 `24x7` VPS → 本地加密 Outbox `Queued`），单次原子提交 `CreateSession + SpawnProc + FirstMessage`，零空壳会话；
   - **详情页**：将 `SplitTree` 自动拍平为全屏左右横滑 Pane + 底部拇指区迷你 Pane 切换胶囊；进入 PTY Pane 按需升起极薄附加键条（`Esc / Tab / Ctrl / 方向键 / Ctrl+C`，外接蓝牙键盘自动隐藏）；原生 `WKWebView` 经 PQC 隧道真机预览远端端口。
3. **iPad（`Regular`）桌面级平权**：
   - 自动恢复毛玻璃 `Left` 侧栏、多窗格 `SplitTree` 分屏、居中 `720px` 阅读列与完整硬件键盘快捷键。
4. **跨端闭环与移动端红线**：
   - 与 macOS Settings 的 `Remote Hosts → Use on iOS & iPadOS` 扫码配对 + 6 位 SAS 短码核对无缝打通；
   - 大体积 `Artifact` 按 BLAKE3 按需拉取受本地 LRU 限制；APNs 零明文加密唤醒；`SecuritySurface` 与生物识别策略与桌面端保持完全一致。

---

## 7. 安全红线与工程门禁（不可降级）

1. **依赖与分层门禁**：每次提交必须通过 `python3 tools/check_layers.py --slice3-exit` 与 `cargo check -p octoii-ui --target aarch64-apple-ios`；`octoii-ui` 严禁引入 OS / PTY / 宿主窗口私钥逻辑。
2. **授权与捕获边界**：
   - 宿主独占 `SecuritySurface`（语义树标 `.sensitive()`），显式点击或 `⌘↩` 确认（高危动作永不接受裸 `Space` / `Enter`）；
   - `PaintedCapture` 严格取逐 Block 权限交集，Native WebView 像素与 `.sensitive()` 子树永远排除在未授权截图之外；
   - Agent 后台打开 Block 始终保持 `focus = false`，绝不抢焦点；
   - 脚本修改与 `peer` 变更始终走人类审批，快捷键与脚本零签批权。
3. **零参考产品名**：所有生产代码、界面字符串与 [UI_DESIGN.md](../UI_DESIGN.md) 不出现外部产品名称。

---

## 8. 分阶段落地计划与真机视觉验收门禁

坚持**“先零件、再整机、后移动端，每一阶段真机亮/暗双色截图肉眼把关”**的纪律，彻底避免盲写大而丑的界面：

### Phase 5C-0：设计系统原语 + 独立 Component Gallery 亮/暗双色验收
- **范围**：落地 `crates/octoii-ui/src/design/` 全套模块与独立 `Component Gallery` 入口，**不修改正式主窗口**；
- **自动化检查**：`cargo test -p octoii-ui`、`octara check`、`octara audit --json`（零裁切、零缺失无障碍名、零无效焦点目标）、`check_layers.py --slice3-exit`、`aarch64-apple-ios` 绿通；
- **真机视觉验收（4 屏 × 亮/暗双色 = 8 张高清 Metal 截图）**：
  1. `01-foundations`：L0/L1/L2 色阶、Phosphor 图标、按钮、全胶囊 Toggle / Segmented / Stepper、FramelessSearch、Keycap；
  2. `02-shell-and-overlays`：Left Sidebar 顶/中/底、`PillRow` + `CardDeckIcon` 对齐、L1 Pane 激活 vs 静默头栏、Command Palette 与 Activity 浮层；
  3. `03-settings-cards`：双栏 Settings 外壳、`Octoii Daemon` 状态卡、彩色图标导航、Grouped Cards、Interface 缩略图选择器、Themes 预览卡、Remote Hosts 双栏跨端卡；
  4. `04-agent-stream-and-composer`：`min(720px)` 居中阅读列、UserBubble、Thinking / Tool / 无框 Inline Diff / Directive、多行悬浮 Composer（带 `Cite` 与附件胶囊）、`SecuritySurface` 审批卡。
- **准出条件**：8 张截图经人类逐张肉眼审阅全部满意后，再进入 5C-1。

### Phase 5C-1：macOS 桌面主窗口全重构 + 独立 Settings 窗口
- **范围**：
  - 将 `apps/octoii-desktop` 与 `crates/octoii-ui/src/{chrome,surface,picker,approval}` 全面迁移到 `design/` 原语，实现四向 `ToolbarLayout`（`Above / Left(默认) / Right / Below`）+ `Focus` 切换、静默 Pane 头栏、居中阅读流、多行悬浮 `MarkdownComposer`、毛玻璃 Command Palette / Activity Popover；
  - 落地基于 `open_window` 的独立原生 **Settings 窗口**（顶部 `Octoii Daemon` 状态卡 + 9 大分页真实接通 Daemon / Mesh / Providers / Memory / Schedules / Scripts / Security）；
- **真机视觉与交互验收**：
  - `octara check` + `octara audit --json` 零错误；
  - 逐屏导出真机亮/暗双色高清截图（Left 单/三分屏、Above 分屏、Agent 对话+悬浮 Composer、Command Palette、Activity Popover、Settings 全部关键分页），逐屏肉眼打磨至日常主力标准。

### Phase 5C-2：iOS / iPadOS 原生 App（`apps/octoii-ios`）
- **范围**：搭建可真机/模拟器运行的 `apps/octoii-ios`，完整落地 iPhone `Compact`（Inset Grouped + 44pt 纯图标底栏 + 悬浮 Composer 零表单直发 × 3 级 Host 路由 + 离线 Outbox + 横滑 `SplitTree` + 按需 PTY 薄键条 + 拍照上传 `Artifact` + `WKWebView` 隧道预览 + QR 扫码入网 + 零明文 APNs）与 iPad `Regular`（Left Sidebar + 多分屏 + 外接键盘快捷键）；
- **模拟器/真机验收**：`octara run ios` 在 iPhone 与 iPad 模拟器逐屏导出亮/暗双色截图并完成端到端联调验收。
