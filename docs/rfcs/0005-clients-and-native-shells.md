# RFC-0005：客户端引擎、FFI 契约与全原生端壳规范

- **状态**：Approved（Ring 3C 客户端抽象与原生端壳定稿规范）
- **前置规范**：[RFC-0000：基础公开协议栈](0000-open-terminal-protocols.md) · [RFC-0001：自定义开放终端语义与签名消息协议](0001-terminal-semantics-and-message-protocol.md) · [RFC-0002：微内核规范](0002-microkernel.md) · [RFC-0003：用户态 CLI、逻辑布局与 Agent 托管](0003-userland-cli-and-agents.md) · [RFC-0004：Ring 3B 系统服务与零 SDK 扩展](0004-services-and-extensibility.md)
- **定位**：定义全平台共享的无头 Rust 客户端引擎 **`octoii-client`**、4 对象 **`octoii-ffi`** 跨语言契约（**`Client` / `Node` / `Session` / `Terminal`**）、可替换终端渲染抽象层（**`TerminalEngine` / `TerminalPane` / `TerminalView` / `TerminalPool`**）、Apple 共享 Swift 包 **`OctoiiKit`** 与全原生 **`Octoii`** 端壳（macOS / iOS / iPadOS，零重构预留未来 Android / Windows 原生壳接入）以及盲化端到端加密推送。

---

## 0. 客户端五条铁律

1. **100% 原生端壳、Rust 共享心脏**：全平台 85% 复杂度（传输漫游、加密、离线 Outbox、`Size Owner`、OSC 协议解析与视图模型投影）下沉至跨平台 Rust **`octoii-client` + `octoii-ffi`**；各平台仅写 15% 全原生 UI 壳（当前一等主力 Apple 生态共享 **`OctoiiKit`**，采用 SwiftUI + AppKit/UIKit + Metal；未来 Android Kotlin/Compose 与 Windows WinUI 3/Native 直接消费同一 FFI 契约，绝不引入 Electron、WebView 或跨端 JS UI 框架）。
2. **零第三方库命名泄露**：公共模块、Swift 协议与 FFI 表面统一命名为 `TerminalEngine` / `TerminalPane` / `TerminalView` / `TerminalPool`；具体终端渲染与 VT 实现库仅作为可替换细节隐藏在内部适配层之后。
3. **原始 PTY 字节流直通，零双解析**：`octoii-client` 将剥离了 `OSC 7577/7901` 的纯净检查点 ANSI 与增量 PTY 字节流零拷贝直通给原生 `TerminalPane`，绝不把终端重解析成二次拼装的伪富文本假终端。
4. **端壳零 OSC 解析（单一解析源）**：Swift（及未来 Kotlin/C#）绝不解析任何 ANSI / `OSC 7501` / `OSC 7900` / `OSC 7901`；所有语义协议仅在 Rust 侧解析验签一次，以强类型不可变视图模型（`BadgeItem`、`RegionMark`、`PromptState`、`ChatMessage`）推给 UI 层。
5. **单一权威数据源**：所有 `Session`、`Tab/SplitTree` 逻辑布局、进程状态、监控指标与事件均以 Ring 0 daemon 为唯一权威源，端侧仅做轻量视图投影与幂等离线 Outbox。

---

## 1. 跨平台无头客户端引擎：`octoii-client`（Rust）

`octoii-client` 封装全部传输、加密、状态同步与断网恢复复杂度，使上层平台端壳保持极薄：

- **基于 `octoii-tunnel` 的纯用户态多路径漫游（零 VPN 槽位占用）**：
  - 直接通过 `octoii-tunnel` 单主连接 **`octoii/v1`**（优先 `X25519MLKEM768`）在 **`Direct`**（mDNS 物理局域网 <1ms 绕过 Fake-IP / 已有 Tailscale・WireGuard Overlay 直连）→ **`ICE`**（NAT 穿透）→ **`Relay`**（`octoii-relay` WebSocket/HTTPS TCP 443 回落）间无感切换，经 `watch_path()` 实时上报 `Via + RTT`；
  - 监听 OS 网络与 `utun` 网卡变动，Wi-Fi ↔ 5G 切换及开关系统代理/VPN 时保持会话不断连；弱网/重连时绝不静默假死，顶部轻状态点诚实展示 `LAN / P2P / Relay` 延迟或 `Reconnecting…`（终端保持可读可滚，发送操作进入本地 Outbox 显示 `Queued`）。
- **字节流直通、20ms 视口秒开、自适应流压缩与高延迟回显预测**：
  - 复用 `octoii/v1` 同连接三档流优先级（`Urgent(1)` 控制/`keys`/`ask`/`events` > `Interactive(0)` PTY 字节流 > `Bulk(-1)` `Artifact`/历史分页），配合 **Viewport-First 20ms 检查点**（首帧 < 8 KiB 只下发当前可见视口与必需模式位，上方数万行 scrollback 按需懒分页）、**`DEC Mode 2026` 原子合批（32ms 超时）+ 非 2026 高速刷屏 8ms（120Hz）微合批**、**自适应流压缩**（< 256B 小包绝不压缩保零延迟，≥ 512B 大块日志/检查点/历史流压缩提速 5–10×）、**QUIC 0-RTT 幂等重连**，以及慢网背压 `Resync` 与 `termios.ECHO` / `in_alt_screen` 实时投影；
  - 保留 `octoii/v1` 原生 **`QUIC Datagram`** 低延迟通道，未来可直接承载 **Opus 20ms 实时语音流**，无需额外 WebRTC 媒体服务器；
  - **不可见窗格懒附着**：后台隐藏 Tab 仅订阅极轻 `events.watch` 状态徽章并暂停原始字节流传输，切入可见瞬间懒附着续流（30 个 Tab 依然极低电量与流量）；
  - **0ms 零白屏回前台**：本地保留每个活跃窗格最近一份轻量 VT 渲染检查点快照，iOS 退后台切回前台 **0ms 立即绘出上一帧**，后台异步追补增量或 `Resync`；
  - **保守本地回显预测**：仅当 `watch_path()` 探测 **RTT > 120ms 且 `termios.ECHO == true` 且非 Alt-Screen** 时，可选启用保守本地回显预测（虚显字符、回包即刻纠偏确认）；密码输入与 `vim/htop` 下硬件级强制关闭。
- **离线 Outbox 与 `Size Owner` 客户端状态机**：
  - 断网期间用户发送的 `proc.send` / `ask.reply` 携带 `idempotency_key` 落盘本地 Outbox，恢复连通后按序幂等重放；
  - 内置 Per-Proc `Size Owner` 状态机：切入窗格自动发 `claim_size(Request)`（无主即占、有主排队不抢屏），用户显式点击「适配本屏」发 `claim_size(Take)`，切窗/退后台/锁屏自动发 `release_size`。
- **本机自动自举（macOS）**：桌面端启动时自动检测并按需拉起或附着本机 `octoii-daemon`（Zero-Account、Local-First）。

---

## 2. `octoii-ffi` 极简 4 对象跨语言契约（UniFFI / C ABI）

Rust 与原生端壳（Swift `OctoiiKit` 及未来 Kotlin / C#）之间通过极薄 FFI 边界仅暴露 **4 个去前缀正交对象**，严禁泄露内部存储、协议或 Ring 3 业务细节；**120Hz 热路径铁律**：`Terminal` 的 PTY 原始字节流必须走**二进制缓冲直通回调**直接喂给 `TerminalPane` 渲染线程（严禁每包转 JSON 或阻塞 UI 主线程 `@MainActor`），并约定显式释放防循环引用：

| 对象 | 职责与核心方法 |
|---|---|
| **`Client`** | 管理本地 `Owner` 身份、节点连接与配对/加入（`octoii://pair` / `octoii://join`）、全局事件流订阅、注意力雷达（`inbox`）与离线 Outbox 状态 |
| **`Node`** | 读取节点 `octoii-tunnel` 实时路径/RTT 与 `node.metrics`（OS × OSC 融合资源与压力等级）、触发 `node.sync`、管理 `octoii forward` 隧道与 `Owner` 设备吊销 |
| **`Session`** | 读写 `FsScope` 与逻辑布局拓扑（`Tab/SplitTree` + `expected_rev` CAS）、管理输入队列（`send / queue.*`）、`fs.read`、`artifact.put / get`、`ask.reply`、`octoii share`，以及透传 **`octoii-browser` 远端 Handoff 推流与人类接管输入** |
| **`Terminal`** | 绑定单个 `ProcInstance`：纯净 PTY 二进制字节流直通回调、强类型 OSC 投影（`BadgeItem` / `RegionMark` / `PromptState` / `ChatMessage`）、`keys` 输入（`OSC 7900 prompt` 点击携带 `expected_prompt_id` 抗弱网竞态）、`claim_size(Request \| Take)` / `release_size`、`pause / resume / stop`、滚动区历史分页与服务端 `grep` 检索 |

---

## 3. 可替换终端渲染抽象层（`TerminalEngine` / `TerminalPane` / `TerminalView` / `TerminalPool`）

- **`TerminalEngine`**：进程级共享的 GPU 渲染与字体/字形缓存引擎（多窗口共享同一实例，显存不翻倍），统一负责真彩色、CJK/Emoji/ZWJ 字宽一致（`DEC Mode 2027`）、原子帧刷新（`Mode 2026`）、SGR 扩展鼠标（`DEC Mode 1006`，彻底解决 4K 超宽屏 >223 列坐标溢出）与增强输入编码（`CSI u`，第一优先级保证 **`Shift+Enter` 换行不误发送**）；字体、配色与字号支持 `Synced Home` 同步与 `local.jsonc` 按设备覆写（MacBook / 4K 屏 / iPhone 独立字号）；
- **`TerminalPane`**：单个窗格对应的渲染实例与 VT 状态，直接消费 `Terminal` 下发的纯净 PTY 二进制流，上报点击命中（`OSC 8` 超链接）、选区与缩放，并响应 `OSC 66`、`OSC 22` 光标形态与内联图形（`APC`）；
- **`TerminalPool`（与 UI 视图树彻底解耦）**：按 `ProcInstance` 持有活跃 `TerminalPane` 与 `Terminal`，彻底杜绝 SwiftUI 切 Tab、拖分屏或切换 Zoom 重建视图时的黑屏闪烁与状态丢失；隐藏窗格自动暂停 GPU 帧刷新（0% GPU 消耗）；
- **`TerminalView`**：面向 UI 框架的无状态薄挂载视图（Apple 侧桥接 `NSView + NSTextInputClient` / `UIView + UITextInput`，O(1) 重挂 `TerminalPane`），原生支持 **像素级亚行平滑滚动（Sub-line Smooth Scroll，触控板与触摸屏）**、**CJK IME 候选框精确跟随终端光标**、**非 `Mode 2004` 多行粘贴保护确认**，以及 **120Hz 本地缩放 + 远端 `resize(cols, rows)` 网格量化与尾部防抖（50–80ms）**（杜绝拖拽分屏时向远端轰炸 `SIGWINCH`）。

---

## 4. Apple 共享包 `OctoiiKit` 与全原生 `Octoii` 桌面壳（macOS）

macOS / iOS / iPadOS 共享 **`OctoiiKit`**（Swift 业务投影、`TerminalPool` 与 Metal `TerminalEngine` 适配），App 产品名统一为 **`Octoii`**：

- **完整逻辑布局与多窗口**：原生渲染 `Session → Tab → SplitTree` 多窗格自由分屏、拖拽重排、单窗格 Zoom 及多独立窗口分看不同 `Session`（共享单个 `TerminalEngine` GPU 实例），所有布局变更经 `expected_rev` CAS 写回服务端实时跨端同步；
- **克制的 Chrome 外框与系统常驻雷达**：
  - **macOS 菜单栏常驻注意力图标**：后台实时展示待审批的 `ask` / `Blocked` / 压力告警数，一键或全局快捷键直跳精确窗格；
  - 侧边栏：多节点 `Session` 树 + 顶部注意力雷达（按 `ask` > `Blocked(Permission/Auth/ResourcePaused)` > `Blocked(Question)` > `Error` > `Done` 排序）；
  - 窗格微顶栏与语义块高阶交互：展示 `OSC 7` 实时 CWD、`OSC 7501` 4 状态与进度条、`OSC 7900 badge`（模型/上下文水位/环境徽章）及已退出状态（`[exited code]`）；基于 `OSC 133` 与 `OSC 7900 region` 零拷贝行号索引，原生提供 **`⌘↑ / ⌘↓` 语义跳块**、一键 **Copy Output**（仅复制纯命令输出不含提示符）、一键 **Send to Agent**（自动打包失败命令 + 退出码 + 输出切片经 `proc.send` 送给旁边的 Agent 修复）与打开 `ref`；
  - 节点健康胶囊：映射 `node.pressure`（绿/黄/红）与 `octoii-tunnel` 路径/RTT，展开直达 OS × OSC 资源视图，支持对吃满资源的 `Proc` 一键 **Pause / Resume / Kill**。
- **原生系统体验、生态协同与安全护栏**：
  - `⌘K` 命令面板（合并内置操作与 `octoii.jsonc` 声明式 `actions`）；原生深浅色跟随并主动上报主题色（`OSC 10/11` / `DEC Mode 2031`）；
  - **Apple 生态原生协同**：① **macOS Dock 原生进度条**（映射活跃 `OSC 9;4` / `OSC 7501` 进度）；② **Apple Handoff（`NSUserActivity`）**（Mac ↔ iPhone/iPad 无缝接力跳转同一 `octoii://proc/<id>`）；③ **App Intents**（macOS Spotlight 直接检索 `Session` / `MEMORY.md` 跳转，并与快捷指令联动）；
  - **`OSC 8` 悬停微预览与原生语法高亮**：`⌘ + 悬停` 至 `OSC 8 file://` 或报错路径时，经 `fs.read` 仅拉取前后 10 行（< 1 KiB）原地浮出源码微预览（配合 `OSC 22` 手型光标）；点击展开侧滑只读面板查看源码或 `OSC 7900 region(kind=diff)` Unified Diff 时，采用**轻量原生增量语法高亮引擎（零 WebView）**秒开渲染；远端无头浏览器触发验证码/扫码时原生弹出 `octoii-browser` Handoff 接管浮层；拖拽/粘贴图片与文件自动走 `artifact.put` + `$OCTOII_ATTACHMENTS/` + `DEC Mode 2004` 注入；
  - **`octoii://` 防钓鱼确认门禁**：外部唤起的写操作链接（`pair` / `join` / `ask`）强制弹出原生确认 Sheet 展示对端指纹与授权范围，绝不静默配对或静默放行；
  - **Keychain / Secure Enclave 生物识别保护**：本地 `Owner` Ed25519 私钥存 `AfterFirstUnlockThisDeviceOnly`（不进未加密备份），导出恢复短语与吊销设备强制 Touch ID / Face ID 鉴权。

---

## 5. 全原生 `Octoii` 移动壳（iOS / iPadOS）与未来跨端扩展

- **iPhone / iPad 自适应投影**：iPhone 保留 `Session` 与 `Tab` 导航并将同 `Tab` 分屏叶子拍平为单屏顺滑切换视图；**iPadOS 同源编译，大屏/台前调度下自动开启与 macOS 同构的完整 `SplitTree` 分屏、外接硬件键盘 `CSI u` 与 `⌘K` 命令面板**；
- **双投影一键切换（极客终端 ↔ 家人气泡）**：
  - 默认渲染完整原生 `TerminalView`（随时可看全量 PTY 细节与操作）；
  - 对家庭共享或 Bot 驱动的 `Session`，支持一键切换至清爽的 **iMessage 式对话气泡视图**——完全基于同一条 Ring 0 事件流中的 `proc.send`（入站）、验签 **`OSC 7901`**（出站多气泡与多附件 `refs`）、`Artifact` 与 `ask.request`（审批卡片）实时投影，**彻底零双轨后端**；
- **移动端终端六条铁律**：
  1. **Keyboard Safe-Zone**：软键盘弹起/收起仅做本地视口上推，**严禁触发远端 PTY `SIGWINCH` 重排**；
  2. **可折叠底部 Composer（原生语音听写）**：终端态支持一键展开轻量底部输入抽屉（或由 `OSC 7900 prompt(input=text)` / `prefill` 呼出），支持原生 iOS 语音听写、多行编辑与贴图，原子走 `proc.send` / `Mode 2004` 注入，彻底解决手机对着裸终端打字难的痛点；
  3. **智能触摸手势、语义块操作与触觉反馈**：普通滚动区单指像素级亚行平滑翻阅分页历史；`in_alt_screen == true`（`vim/less/htop`）单指滚动自动转滚轮/方向键；非 `size_owner` 看宽屏支持双指捏合缩放字号（纯本地）与自由横滑；长按 `OSC 133` / `OSC 7900 region` 块支持一键 **Copy Output / Send to Agent**；关键操作配克制 Haptics 触觉反馈；
  4. **`Size Owner` 零破坏默认**：打开窗格默认发 `Request`（桌面闲置/锁屏自动 reflow 适配手机宽度；桌面正聚焦时不破坏宽屏，仅顶部轻提示一键「适配本屏（`Take`）」）；
  5. **单手高频操控与 `ECHO` 最高权威**：顶部 `OSC 7900 prompt` 声明式交互条（按 `input=none|text|number|secret` 精准决定是否弹键盘与占位提示 `ph`，`items` 透明展示按键角标如 `Allow [1↵]` 支持携带 `expected_prompt_id` 直发或 `prefill`，点击或任意击键即销毁）+ 底部紧凑辅助键栏（`Esc` / `Tab` / `Ctrl-C` / 方向键）；远端 `termios.ECHO == false` 时强制安全输入；
  6. **服务端日志秒搜与系统级实时外显**：移动端搜索日志直接调用 `Terminal` 服务端 `grep`，绝不经 5G 拉取 10 MiB 全量滚动区；深度接入 **iOS ActivityKit（灵动岛 / 锁屏 Live Activity）**（实时挂出远端 `OSC 7501` / `OSC 9;4` 任务进度，进入 `Blocked` 高亮提醒并支持点开 Face ID 放行）、**Apple Handoff（`NSUserActivity`）** 与 **App Intents（Siri / 操作按钮一键语音派发任务至指定 `Session`）**。
- **未来 Android / Windows 原生零重构扩展位**：`octoii-client` + `octoii-ffi`（UniFFI）原生生成 Kotlin / C# 绑定，未来 Android（Jetpack Compose + Vulkan/GLES `TerminalView` + FCM/UnifiedPush 盲化推送）与 Windows（WinUI 3 + Direct3D/Vulkan `TerminalView`）仅需补 15% 平台原生壳，共享全部 Rust 核心。

---

## 6. 盲化端到端加密推送（Blind E2EE Push）

- **推送通道零明文**：APNs / 推送中继负载仅携带加密唤醒信号与不透明标识（`node_id` / `session_id` / 优先级），**绝不携带任何对话文本、命令、文件名或报错详情**；
- **iOS NSE 内存红线与锁屏安全门禁**：
  - 为严格守住苹果对 `Notification Service Extension` 的 24 MB 进程内存死线，**NSE 严禁加载完整 `octoii-client` 或同步引擎**，仅通过 App Group 共享的极薄只读密钥槽对单条轻量 E2EE 密文信封做无状态解包（峰值内存死控 **< 8 MB**）；
  - 锁屏通知栏直接回复高危 `ask.request`（`Confirm` / `Secret`）强制走 **Face ID / Touch ID 解锁鉴权**，防止他人拿起锁屏手机误点放行；普通提醒支持点击 `octoii://` 深度链接直达对应窗格。
