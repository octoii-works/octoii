# Octara 0.1.12 + Octoii 120Hz 滚动与渲染性能联合重构计划

> **临时重构文档（Working Plan）**：本文件用于指导跨仓库性能优化拆解（先完成 `octoii-works/octara` → 发布 `0.1.12` → 再推进 `devxiyang/octoii` 升级与适配）。全部验收闭环并将最终基准记入 [ARCHITECTURE.md](ARCHITECTURE.md) 后删除本文件。

- **Octara 仓库**：`/Users/devxiyang/code/octoii-works/octara`（当前基线：`735bb520`，`tag: 0.1.11` → 目标发布：**`0.1.12`**）
- **Octoii 仓库**：`/Users/devxiyang/code/devxiyang/octoii`（当前基线：`c09580f` + 本地 P0–P2 优化）

---

## 1. 基线数据与目标指标（Apple Silicon Release，复杂内容长对话）

测试场景：`OCTOII_BENCH_MESSAGES={100,500,1000}`（每条消息含多语言代码高亮块、GFM 表格、LaTeX 公式、diff、`:::callout/details/artifact` 指令），覆盖平滑滚动（60 步 Direct）、快速惯性滑动（80 步 Momentum，初速 `960 px/帧` 指数衰减双向甩动）、右面板/侧栏开关、24 次冷切换线程与 121 次软件 Resize。

| 指标 | 当前基线（1000 消息） | 目标（60Hz 保底 / 120Hz 标杆） | 验收档位 |
| --- | ---: | ---: | --- |
| **Metal `max_render_passes`** | `6` | **`≤ 2`** | 必须达成 |
| **Metal `max_draw_batches`** | `531` | **`≤ 40`** | 必须达成 |
| **滚动 GPU `retained_prepare` / chunk 复用率** | `0%` (`0/332`) | **`≥ 90%`** | 必须达成 |
| **平滑滚动 & 快速惯性滑动 GPU p95** | `11.0 – 12.5 ms` | **`≤ 3.5 ms`** | 120Hz 解锁核心 |
| **平滑滚动 & 快速惯性滑动 CPU `project` p95** | `1.03 – 1.74 ms` | **`≤ 1.5 ms`** | 保持 O(1) |
| **平滑滚动 `dispatch→present` p95** | `23.3 ms` | **`≤ 16.67 ms`**（120Hz 屏 `≤ 8.33 ms`） | 保住 60Hz / 冲 120Hz |
| **快速惯性滑动 `dispatch→present` p95 / max** | `34.7 ms` / `90.4 ms` | **`≤ 16.67 ms` / `≤ 25 ms`**（消除 80ms+ 尖刺） | 必须达成 |
| **右面板 / 侧栏 / 冷切换线程 p95** | `25 – 42 ms` | **`≤ 20 ms` 优秀**（`< 50 ms` 良好，`< 100 ms` 及格） | 良好 → 优秀 |
| **Resize / 滚动 `presented_at_ns` 正值比例** | `0 / 120` | **`100%`** | 必须达成 |
| **10,000 消息长对话 UI 缓存内存** | 未封顶 | **有界 LRU `< 50 MB`** | 长期防线 |

---

## 2. 执行顺序总览

```text
Stage A: Octara 0.1.12 渲染与宿主引擎优化（/Users/devxiyang/code/octoii-works/octara）
  O1 单叶子 opacity 折叠 ──▶ O2 Per-Chunk 增量 RetainedPlan ──▶ O3 跨 Chunk Batch 合并与 Pass 瘦身
                                                                          │
  O5 DisplayLink Vsync 相位对齐 & 呈现时间戳 ◀── O4 字形图集分帧/异步预算 ◀┘
          │
          ▼
  发布 octara* 0.1.12（含 octara-cli 0.1.12）至 crates.io + git tag 0.1.12
          │
          ▼
Stage B: Octoii 升级与 UI 热路径重构（/Users/devxiyang/code/devxiyang/octoii）
  U1 升级 octara 0.1.12 ──▶ U2 清理热路径容器 opacity ──▶ U3 接入 Fast-Fling Placeholder + 后台 Prefetch ──▶ U4 万级消息有界 LRU
          │
          ▼
Stage C: 跨仓全量验收（100 / 500 / 1000 / 5000 消息 Release 压测 + 全量门禁 + 删除本临时文档）
```

---

## 3. Stage A — Octara `0.1.12` 工作包拆解

> 仓库：`/Users/devxiyang/code/octoii-works/octara`

### O1. 单叶子节点 `opacity` 折叠（消除无谓离屏 `RenderTarget`）
- **涉及模块**：
  - `render/octara-pipeline/src/paint/`
  - `render/octara-render/src/plan/`
- **现状问题**：任何 `0.0 < opacity < 1.0` 均按隔离图层处理，触发独立离屏纹理分配与 Render Pass 切换。
- **目标设计**：
  - 当节点的子树仅包含**单个不可重叠叶子图元**（单 Text、单 Icon、单 Rect/Border，无多子图元叠绘）时，将 `opacity` 直接乘入颜色 alpha（premultiplied），**不创建离屏 `RenderTarget` 和新 Render Pass**。
  - 仅在存在多子节点重叠混合的容器组上保留 isolation layer。
- **验收标准**：
  - 新增渲染规划单元测试：单叶子半透明 Text/Icon/Rect 的 `render_passes == 1`；重叠双矩形容器保持隔离混合正确性（像素对比无回归）。

### O2. Per-Chunk 增量 `RetainedPlan` 与 `CompositorTable`（打破 `retained_prepare = 0%`）
- **涉及模块**：
  - `render/octara-render/src/plan/compositor.rs`（`CompositorTable::update_into`）
  - `render/octara-render-metal/src/recording.rs`（`MetalWindowState::prepare`）
  - `render/octara-render-metal/src/prepare.rs`（`can_reuse_packets`、`ChunkPool`、`DrawPacket::Resident`）
- **现状问题**：
  - `update_into` 强依赖整窗 `Arc::ptr_eq(&list.chunks, &retained.geometry)`；
  - `can_reuse_packets` 要求 `self.passes.len() == 1`；
  - 虚拟列表滚动时哪怕只挂载/卸载 1 行，整窗 `Arc<SceneChunks>` 指针即失效，全窗 500+ batch 重走 `planner.prepare`。
- **目标设计**：
  - 将 `RetainedPlan` 从“整窗指针全等”升级为 **Per-Chunk 增量 diff**：对比新旧 `SceneChunks` 中每个 `ChunkId` 的版本/指针，仅对新增或变更的 chunk 运行 prepare 与 `ChunkPool` 上传，其余未变更 chunk 直接复用上一帧已准备好的 `DrawPacket::Resident` 与 GPU 缓冲槽位。
  - 放宽非首帧 `can_reuse_packets` 限制，允许在存在少量独立 overlay pass 时仍复用主滚动区域的 resident chunks。
  - 在 `RenderWork` / `FrameProfile` 中保持准确计数：`retained_prepare`（或新增 `reused_chunks` / `rebuilt_chunks`）。
- **验收标准**：
  - `octara-render` 与 `octara-render-metal` 单元测试：模拟 50 chunk 列表滚动并挂载/卸载 2 个新 chunk，验证至少 95% chunk 复用且 `instance_upload_bytes` 仅覆盖新增 chunk。

### O3. 跨 Chunk Batch 合并与 Pass 瘦身（GPU `11 ms → ≤ 3.5 ms`）
- **涉及模块**：
  - `render/octara-render-metal/src/encode.rs`（`SceneEncoder`、`batches`、`chunk_blended`、`shadow_cuts`）
  - `render/octara-render-metal/src/target.rs`（`surface.transfer`、`output_resolve`）
  - `render/octara-render/src/plan/`
- **现状问题**：
  - 每个虚拟行 chunk 单独 `use_packet`，再按 depth/blended 双轮遍历并被 `shadow_cuts` 频繁切碎，导致滚动帧 `draw_batches = 513–531`。
  - 透明/Vibrancy 窗口下的 `output_resolve` 与背景拷贝需核查是否产生多余全屏 pass。
- **目标设计**：
  - 对相邻且共享同一管线、纹理图集与裁剪区域（clip/scissor）的 `DrawPacket` 合并绘制提交（或使用共享大实例缓冲 + 范围合并），将滚动帧 `draw_batches` 从 `500+` 压至 **`≤ 40`**。
  - 优化 `shadow_cuts` 拆分范围，仅对真实与阴影包围盒相交的局部图元分段，不对整个虚拟行切碎。
  - 在无 `BackdropFilter` 读取的帧上跳过不必要的全屏 backing copy / resolve pass，使普通滚动帧 `render_passes` 稳定在 **`1–2`**。
- **验收标准**：
  - Metal GPU 基准测试：多块富文本列表滚动场景下 `render_passes ≤ 2`、`draw_batches ≤ 40`，Apple Silicon Release GPU p95 `≤ 3.5 ms`。

### O4. 字形图集分帧预算与异步预光栅化（消除 `432 KiB` 单帧尖刺）
- **涉及模块**：
  - `render/octara-render/src/glyph/`（或字体光栅化与图集分配模块）
  - `render/octara-render-metal/src/recording.rs`（`pack_plan` / `atlas_upload_bytes`）
- **现状问题**：高速惯性滚动扫入含新字号/粗斜体/公式符号的代码块时，单帧同步光栅化并上传高达 `432 KiB` 图集数据，叠加主线程布局造成 40–90 ms 掉帧尖刺。
- **目标设计**：
  - 启动/字体加载时或空闲帧预热高频 ASCII + 常用代码符号字形。
  - 为 `ScrollActivity::Dragging | Momentum` 期间的新增字形光栅化提供可配置帧预算或后台光栅化管线，确保单帧 `pack_plan` + upload 不突破 60/120Hz 预算。
- **验收标准**：
  - 混合多字体/代码/公式长列表高速甩动时，单帧 `atlas_upload_bytes` 尖刺显著下降，CPU `prepare + encode` p95 `≤ 1.0 ms`。

### O5. DisplayLink Vsync 相位对齐与 `presented_at_ns` 呈现时间戳修复
- **涉及模块**：
  - `hosts/octara-host-native/src/window/render.rs`
  - `hosts/octara-host-native/src/shell/`
- **现状问题**：
  - 实测中即使 `CPU + GPU = 12.3 ms < 16.67 ms`，异步事件在 Vsync 边缘触发仍会跨到第 2 个 Vsync（`30–34 ms`）。
  - 实测软件驱动的 resize/scroll 帧 `presented_at_ns` 回报 `0/120` 正值，影响端到端帧间隔可观测性。
- **目标设计**：
  - macOS / iOS 宿主统一按 `CVDisplayLink` / `CADisplayLink` 节拍合并滚动/指针/resize 输入，在 Vsync 窗口起点一次性完成 `react → layout → paint → Metal commit`，自动适配 60Hz（16.67ms）与 ProMotion 120Hz（8.33ms）。
  - 确保 `MTLDrawable::addPresentedHandler` 在所有呈现路径下正确回填 `FrameReceipt::presented_at_ns` 与 `FrameSample::stages.present`。
- **验收标准**：
  - 121 次软件 Resize 与 60/80 步滚动基准中，`presented_at_ns > 0` 达 **100%**，帧间隔统计（presentation gaps）完整可测。

### Stage A 发布门禁（Octara `0.1.12`）
- `octara` 全量单测、Metal GPU 集成测试、headless 测试、strict Clippy、fmt 全绿。
- 发布 `octara* 0.1.12` 及 `octara-cli 0.1.12` 至 crates.io 并打 `0.1.12` tag。

---

## 4. Stage B — Octoii 升级与 UI 热路径重构

> 仓库：`/Users/devxiyang/code/devxiyang/octoii`（在 Octara `0.1.12` 发布后启动）

### U1. 升级 `octara* 0.1.12` 并核验原生边界
- 更新根 `Cargo.toml`、`Cargo.lock`、`AGENTS.md`、[ARCHITECTURE.md](ARCHITECTURE.md)、[PACKAGING.md](../apps/octoii-desktop/PACKAGING.md) 至 `octara* 0.1.12`，同步安装 `octara-cli 0.1.12`。
- 通过 `python3 tools/check_layers.py` 与 `aarch64-apple-ios` 六库编译检查。

### U2. 清理 `octoii-ui*` 热路径中的容器级 `.opacity(0 < x < 1)`
- 逐一审计并替换列表项与常规视图中用于“弱化视觉权重”的 `.opacity(...)`：
  - [transcript.rs:336-389,620](file:///Users/devxiyang/code/devxiyang/octoii/crates/octoii-ui-core/src/design/transcript.rs#L336-L389)
  - [delegation.rs:178,540](file:///Users/devxiyang/code/devxiyang/octoii/crates/octoii-ui-core/src/design/delegation.rs#L178)
  - [sidebar.rs:682](file:///Users/devxiyang/code/devxiyang/octoii/crates/octoii-ui-core/src/design/sidebar.rs#L682)
  - [surfaces.rs:90](file:///Users/devxiyang/code/devxiyang/octoii/crates/octoii-ui-core/src/design/surfaces.rs#L90)（`PaneFocus::Inactive`）
- 统一改为语义颜色 token（`ColorToken::TextMuted` / `TextSubtle` / `.alpha(...)`）。
- 保留 `BackdropFilter` 仅用于静态浮层（右键菜单、命令面板、审批弹窗、抽屉侧栏），严禁覆盖 60/120Hz 滚动视口。

### U3. 接入 Octara Fast-Fling `.placeholder(...)` + 后台异步 `DocumentPrefetch`
- 在 [viewport/mod.rs:130-146](file:///Users/devxiyang/code/devxiyang/octoii/crates/octoii-ui/src/thread/viewport/mod.rs#L130-L146) 为 `VirtualOptions` 接入轻量 `.placeholder(...)`：
  - 仅按 `estimate(row, width)` 占住精确高度并绘制极淡静态骨架条（零 Markdown 解析、零代码高亮、零 Parley 排版）；
  - 校准 `fast_fling_threshold`（如 `3500.0 px/s`），减速低于阈值后由 Octara 按 `MountBudget` 自动无感 hydrate 为完整富文本。
- 将 `DocumentPrefetch` 的 Markdown AST 解析与语法高亮移入后台有界任务，按滚动方向提前预热 `DocumentCache`，消除主线程冷解析抖动。

### U4. 万级消息常量内存防线（`CachedDocument` 视口有界 LRU）
- 在 `ViewportMemory` / `DocumentPrefetch` 中为已解析的 `CachedDocument` 与语法高亮块建立有界 LRU（按当前滚动窗口 ± 2 屏保留完整高亮树，远端消息仅保留轻量 `MarkdownExtent` 高度与字节偏移），配合 `trim_on_tail` 保证 10,000+ 消息会话常驻缓存 `< 50 MB`。

---

## 5. Stage C — 最终跨仓验收与文档收尾

1. 在 Apple Silicon Release 下运行 `OCTOII_BENCH_MESSAGES` 四档压测：**`100` / `500` / `1000` / `5000` 消息**，核验第 1 节全部目标达标（GPU p95 `≤ 3.5 ms`、`render_passes ≤ 2`、`draw_batches ≤ 40`、`retained_prepare / chunk 复用 ≥ 90%`、60Hz 锁帧无 80ms 尖刺、`presented_at_ns` 100% 正值）。
2. 全量门禁：
   - `python3 tools/check_layers.py`
   - `cargo fmt --all -- --check`、`git diff --check`
   - `cargo clippy --workspace --all-targets -- -D warnings` 与 `octoii-daemon --features control-plane,harnesses` Clippy
   - `cargo test --workspace` 与 `octoii-daemon --features control-plane,harnesses` 测试
   - `aarch64-apple-ios` 六库编译检查
   - 真机 Keychain round-trip 与 `octara 0.1.12` ARM64 `.app`/`.dmg` 打包及 `native_smoke`
## 6. Stage A (`0.1.12`) + Stage B (`U1–U4`) 实测进展与下阶段发现

- **已完成**：
  - Octara `0.1.12`（commit `f2b5edda`）39/39 crate 上线 crates.io；Octoii 完成 `U1–U4` 全量升级、热路径 `opacity` 清理、Fast-Fling `.placeholder(...)` 接入、`DocumentCache` LRU 收紧（`256/768` 桌面、`128/256` iOS）与全量门禁验收。
  - **已兑现指标（1000 消息 Release）**：
    - `presented_at_ns` 正值比例：`0/120` → **`120/120`（100%）**；惯性滑动 presentation gaps 已完整可测（p50 `17.8 ms`）。
    - `max_atlas_upload`：`441 KiB` → **`349–369 KiB`**（-20%）。
    - 平滑滚动 GPU：`8.78 / 12.52 ms` → **`6.78 / 11.26 ms`**，max `43.0 ms` → **`29.5 ms`**。
    - 侧栏 / 右面板 / 冷切换 p95：`33.3 / 31.9 / 42.5 ms` → **`18.3 / 27.2 / 35.1 ms`**。
- **剩余 120Hz 解锁点（留给 Octara `0.1.13`）**：
  - `0.1.12` 透出的 `RenderWork` 遥测显示 **`chunks_reused = 0 / 0`**（滚动窗口中驻留块池未激活）。
  - 根因已精确定位于 `octara-render-0.1.12/src/plan/planner.rs:55`：
    ```rust
    let residents = validate.is_some() && list.scrolls.is_empty() && list.reveals().is_empty();
    ```
    只要窗口内存在滚动容器（`!list.scrolls.is_empty()`），`residents` 即整窗关闭，导致 `ChunkPool` / `RetainedSpan` 无法生效，滚动帧退回 `DrawPacket::Arena`（`draw_batches = 519`、`render_passes = 6`、GPU p95 `11–17 ms`）。
  - 后续在 Octara `0.1.13` 中将 `residents` 从整窗 `list.scrolls.is_empty()` 放宽为 **Per-Chunk 空间变换兼容**（配合 `CompositorTable` spatial offset），即可真正激活驻留池、把 `draw_batches` 与 GPU 压入 120Hz 预算（`≤ 3.5 ms`）。

