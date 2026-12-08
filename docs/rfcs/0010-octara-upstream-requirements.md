# Octara 上游需求提案：原生光学质感与极简控件升级（面向 `0.7.x` / `0.8.0`）

- **来源**: Octoii UI 全量重构（[RFC-0010](./0010-unified-minimal-ui-refactor.md)）
- **目标仓库**: `/Users/devxiyang/code/octoii-works/octara`（当前 `0.7.0`）
- **核心架构底线**: **完全保留 Octara 的 GPU 统一自绘主干、`octara.semantic/1`、`PaintedCapture`、`HeadlessDriver` 与跨平台一致性**。绝不引入嵌入渲染树的 `NSButton`/`NSSwitch`/`NSSegmentedControl` 等重型 Platform View（避免 Z-order 穿模与跨端分裂），仅在宿主底层与 `octara-kit` 补齐 4 项高 ROI 能力。

---

## 需求总览

| 优先级 | 编号 | 能力 | 目标 Crate | 核心价值 |
| :-: | --- | --- | --- | --- |
| **P0** | **REQ-1** | 原生系统符号桥接（Apple SF Symbols）+ 跨端 `PathStyle::Stroke` 细线图标集 | `octara-core`、`octara-host-native`、`octara-kit` | 解决预烘焙 `Fill` Phosphor 图标偏粗/圆钝/不可调线宽问题，全端达到原生级精致度 |
| **P0** | **REQ-2** | 窗口级外观同步（`window_color_scheme` / `NSWindow.appearance`）+ macOS 26 Liquid Glass (`NSGlassEffectView`) 材质 | `octara-core`、`octara-host-native`、`octara-render-metal` | 根治暗色 macOS 开浅色窗口毛玻璃漂白 Bug，并支持新一代原生玻璃光学材质 |
| **P1** | **REQ-3** | 原生上下文菜单 / 弹出菜单（`NSMenu` / `UIMenu`）API 开放 | `octara-core`、`octara-host-native` | 复用已有 `menus.rs` 基础设施，为右键菜单与下拉选择器提供系统原生浮窗与动效 |
| **P1** | **REQ-4** | `octara-kit` 默认控件与主题升级为极简光学标准 | `octara-kit` | 让 `button`、`text_field`、`switch`、`segmented`、`sheet` 开箱具备现代无边框极简质感，减少上层业务重写 |

---

## REQ-1 [P0]：原生系统符号（SF Symbols）+ 跨端 `Stroke` 细线图标库

### 现状痛点
- `octara-kit/src/icons/phosphor.rs` 将 Phosphor 图标预烘焙为 `PathStyle::Fill` 轮廓多边形（256 网格），无法通过 `NodeIcon::new(icon, stroke_width)`（`octara-core/src/model/icon.rs:54`）调整光学线宽；缩到 `14pt` 时显得偏粗、圆钝；激活态切换 `IconWeight::Fill` 后更是变成厚重实心块。
- 在 macOS / iOS 上与原生 SF Symbols（`1.25–1.5pt` 精准光学字重与几何比例）并排时，质感差距一眼可见。

### 需求规格
1. **语义图标抽象（`octara-core`）**：
   - 允许图标声明平台符号名 + 光学字重 + 跨端矢量兜底，例如：
     ```rust
     pub struct SystemIcon {
         pub apple_sf_symbol: Option<&'static str>, // e.g. "sidebar.left", "rectangle.split.2x1"
         pub weight: SymbolWeight,                  // Light | Regular | Medium | Semibold
         pub fallback: Icon,                        // PathStyle::Stroke 矢量兜底
     }
     ```
2. **macOS / iOS 宿主光栅化桥接（`octara-host-native`）**：
   - 通过 `NSImage::imageWithSystemSymbolName_accessibilityDescription` / `UIImage::systemImageNamed` + `NSImageSymbolConfiguration` 按 `(point_size, weight, scale)` 渲染单色模板位图上传至 Metal 纹理缓存，并沿用节点 `foreground` 着色。
   - **不破坏渲染管线**：图标仍以 GPU 纹理进入同一 Metal Frame Stream，`PaintedCapture` 完整可见；Linux / Web / TUI / `HeadlessDriver` 自动无缝回退到 `fallback` 矢量。
3. **`octara-kit` 跨端细线 `PathStyle::Stroke` 图标集**：
   - 提供一组轻量、24×24 网格、默认 `1.5px` 圆角描边（`LineCap::Round`, `LineJoin::Round`）的常用 UI 图标（如基于 Lucide / ISC 许可），天然响应 `stroke_width` 光学缩放。

### 验收标准
- macOS / iOS 窗口内 SF Symbols 在 2× Retina 下像素锐利，支持动态 `foreground` 与 Light/Dark 切换；
- `PaintedCapture` 与 `HeadlessDriver`（回退矢量）测试 100% 稳定通过。

---

## REQ-2 [P0]：窗口级外观同步与 macOS 26 Liquid Glass 材质升级

### 现状痛点
1. **窗口外观与 OS 外观脱节**：
   - `octara-host-native/src/os/macos/preferences.rs` 中的 `b.env().color_scheme` 仅反映 macOS 系统全局外观（`NSApplication`），而不反映单个窗口被 `WindowPresentation::appearance` 覆盖后的实际 `ColorScheme`。
   - 当宿主机为 Dark 模式而某窗口设为 Light 模式时，上层读取 `b.env().color_scheme` 会误判为 Dark，导致 `NSVisualEffectView` 上叠加错误的背景 tint（浅色毛玻璃被洗成纯白）。
2. **毛玻璃材质停留在 macOS 15 `NSVisualEffectView`**：
   - `octara-host-native/src/os/macos/chrome.rs` 当前仅支持 `NSVisualEffectView`；在 macOS 26+ 上尚未接入新一代 `NSGlassEffectView`（Liquid Glass），且自绘 L1/L2 面板缺少更细腻的折射高光缘选项。

### 需求规格
1. **窗口级外观强同步**：
   - 在 `BuildCx` 暴露 `window_color_scheme(&self) -> ReadSignal<ColorScheme>`（反映窗口当前有效 `Theme::scheme`，受 `WindowPresentation` 覆盖与系统自动切换驱动）；
   - 确保 `NSWindow.appearance` 与 `NSVisualEffectView` 在动态调用 `set_window_appearance` 时同帧生效，无闪烁。
2. **macOS 26+ Liquid Glass 分级支持**：
   - 扩展 `VibrancyMaterial`（或 `WindowMaterial`），在 macOS 26+ 运行时检测并启用原生 `NSGlassEffectView`（支持 Regular / Clear 语义），在 macOS 15.x 自动优雅降级至 `NSVisualEffectView`；
   - 同步核对 `Material::GlassThin / GlassRegular / GlassThick` 在 Metal 渲染器中的高光缘与背景模糊参数，避免浅色模式下白底过曝。

### 验收标准
- 在 Dark 模式 macOS 上打开 Light 模式窗口（以及反向），`window_color_scheme`、窗口 vibrancy、面板阴影与 `StyleCondition::Light/Dark` 100% 同步一致；
- macOS 15.4+ 与 macOS 26+ 均无运行时崩溃与视觉回归。

---

## REQ-3 [P1]：原生上下文菜单与弹出菜单（`NSMenu` / `UIMenu`）

### 现状痛点
- `octara-host-native/src/os/macos/menus.rs` 已实现完整的 AppKit 应用顶栏菜单，但尚未开放“在指定锚点弹出原生菜单”的命令。
- 上层应用（如 Octoii 的模型选择器、Settings 下拉菜单、右键上下文菜单）被迫手写 GPU Popover，无法溢出窗口边界，也缺少 macOS 原生菜单的毛玻璃、高亮追踪和子菜单惯性体验。

### 需求规格
- 在 `WriteCx` / `octara-core::model::ask` 暴露声明式弹出菜单请求（例如 `w.show_context_menu(anchor_rect, Menu, on_select)`）：
  - **macOS**：直接复用 `menus.rs` 构建 `NSMenu` 并调用 `popUpMenuPositioningItem:atLocation:inView:`；
  - **iOS**：映射至 `UIMenu` / `UIContextMenuInteraction`；
  - **Linux / Web / Headless**：自动回退至 `octara-kit` 现有 `Popover` 实现，保证无头测试可确定性触发选项。

### 验收标准
- 右键菜单与下拉选择器可在 macOS 上自然溢出窗口边缘、响应键盘方向键与首字母跳转；
- `HeadlessDriver` 可通过语义动作选择菜单项。

---

## REQ-4 [P1]：`octara-kit` 基础控件极简光学默认样式

### 现状痛点
- `octara-kit` 现有的 `button`、`text_field`、`switch`、`sheet` 默认自带较重边框与通用表单外观，导致 Octoii 必须绕开它们自行维护一整套无边框胶囊控件（`action_button`、`frameless_search`、`segmented_pill`、`inline_stepper`），且一旦遗漏（如 `approval.rs` 与 `settings/mod.rs`）就会出现风格割裂。

### 需求规格
- 为 `octara-kit` 核心输入与反馈控件补齐现代无边框 / 胶囊光学变体（或默认样式升级）：
  - `button`：支持 `Primary / Subtle / Ghost / Danger` 胶囊语义态；
  - `text_field` / `search_field`：支持无边框 recessed 胶囊态（聚焦时仅用柔和 `focus_outline`）；
  - `segmented_control`：支持滑动/微影选中胶囊与图标+文字组合；
  - `dialog` / `sheet`：支持居中悬浮模态（`CenteredModal`：柔和 Scrim + `16pt` 圆角 + `GlassThick` + `Z2`，紧凑视口自动降级底部 Sheet）。

### 验收标准
- `octara-kit` 控件与主题体系全套通过 `octara.semantic/1` 审计（0 findings），`OCTARA_VERIFY_RELEASE_API=1` 与跨平台门禁全绿。
