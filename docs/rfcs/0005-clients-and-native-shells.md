# RFC-0005：客户端引擎、FFI 契约与全原生双端壳规范

- **状态**：Approved（Ring 3C 客户端抽象与原生端壳定稿规范）
- **前置规范**：[RFC-0000：基础公开协议栈](0000-open-terminal-protocols.md) · [RFC-0001：自定义开放终端语义与签名消息协议](0001-terminal-semantics-and-message-protocol.md) · [RFC-0002：微内核规范](0002-microkernel.md) · [RFC-0003：用户态 CLI、逻辑布局与 Agent 托管](0003-userland-cli-and-agents.md) · [RFC-0004：Ring 3B 系统服务与零 SDK 扩展](0004-services-and-extensibility.md)
- **定位**：定义运行在 macOS 与 iOS 上的客户端架构——无头 Rust 客户端引擎 **`octoii-host`**、4 对象 **`octoii-ffi`** 跨语言契约、可替换终端渲染抽象层（**`TerminalEngine` / `TerminalSurface` / `TerminalView`**）、全原生 **`OctoiiMac`** / **`OctoiiIOS`** 端壳与盲化端到端加密推送。

---

## 0. 客户端四条铁律

1. **100% 原生端壳**：macOS 采用 SwiftUI + AppKit/Metal，iOS 采用 SwiftUI + UIKit/Metal；绝不引入 Electron、WebView 或跨端 JS UI 框架。
2. **零第三方库命名泄露**：公共模块、Swift 协议与 FFI 表面统一命名为 `TerminalEngine` / `TerminalSurface` / `TerminalView`；具体终端渲染与 VT 实现库仅作为可替换细节隐藏在内部适配层之后。
3. **原始 PTY 字节流直通，零双解析**：`octoii-host` 将服务端下发的检查点 ANSI 与增量 PTY 字节流零拷贝直通给原生 `TerminalSurface`，绝不把终端重解析成二次拼装的伪富文本假终端。
4. **单一权威数据源**：所有 `Session`、`Tab/SplitTree` 逻辑布局、进程状态、监控指标与事件均以 Ring 0 daemon 为唯一权威源，端侧仅做轻量视图投影与幂等离线 Outbox。

---

## 1. 无头客户端引擎：`octoii-host`（Rust）

`octoii-host` 封装全部传输、加密、状态同步与断网恢复复杂度，使上层 Swift 端壳保持极薄：

- **基于 `octoii-tunnel` 的纯用户态多路径漫游（零 VPN 槽位占用）**：
  - 直接通过 `octoii-tunnel` 单主连接 **`octoii/v1`**（优先 `X25519MLKEM768`）在 **`Direct`**（mDNS 物理局域网 <1ms 绕过 Fake-IP / 已有 Tailscale・WireGuard Overlay 直连）→ **`ICE`**（NAT 穿透）→ **`Relay`**（`octoii-relay` WebSocket/HTTPS TCP 443 回落）间无感切换，经 `watch_path()` 实时上报 `Via + RTT`；
  - 监听 OS 网络与 `utun` 网卡变动，Wi-Fi ↔ 5G 切换及开关系统代理/VPN 时保持会话不断连。
- **字节流直通、0ms 秒开与高延迟回显预测**：
  - 复用 `octoii/v1` 同连接三档流优先级（`Urgent(1)` 控制/`keys`/`ask`/`events` > `Interactive(0)` PTY 字节流 > `Bulk(-1)` `Artifact`），支持 `DEC Mode 2026` 原子帧合批、慢网背压 `Resync` 检查点无缝重同步与 `termios.ECHO` / `in_alt_screen` 实时投影；
  - **0ms 零白屏回前台**：本地保留每个活跃窗格最近一份轻量 VT 渲染检查点快照，iOS 退后台切回前台 **0ms 立即绘出上一帧**，后台异步追补增量或 `Resync`；
  - **保守本地回显预测**：仅当 `watch_path()` 探测 **RTT > 120ms 且 `termios.ECHO == true` 且非 Alt-Screen** 时，可选启用保守本地回显预测（虚显字符、回包即刻纠偏确认）；密码输入与 `vim/htop` 下硬件级强制关闭。
- **离线 Outbox 与 `Size Owner` 客户端状态机**：
  - 断网期间用户发送的 `proc.send` / `ask.reply` 携带 `idempotency_key` 落盘本地 Outbox，恢复连通后按序幂等重放；
  - 内置 Per-Proc `Size Owner` 状态机：切入窗格自动发 `claim_size(Request)`（无主即占、有主排队不抢屏），用户显式点击「适配本屏」发 `claim_size(Take)`，切窗/退后台/锁屏自动发 `release_size`。
- **本机自动自举（macOS）**：桌面端启动时自动检测并按需拉起或附着本机 `octoii-daemon`（Zero-Account、Local-First）。

---

## 2. `octoii-ffi` 极简 4 对象契约

Rust 与 Swift 之间通过极薄 FFI 边界仅暴露 **4 个正交对象句柄**，严禁泄露内部存储、协议或 Ring 3 业务细节；**热路径铁律**：`TerminalHandle` 的 PTY 原始字节流必须走**二进制缓冲直通回调**直接喂给 `TerminalSurface` 渲染线程（严禁每包转 JSON 或阻塞 Swift `@MainActor` 以保证 120Hz 满帧），并约定显式生命周期释放防循环引用：

| 对象句柄 | 职责与核心方法 |
|---|---|
| **`OctoiiClient`** | 管理本地 `Owner` 身份、节点连接与配对/加入（`octoii://pair` / `octoii://join`）、全局事件流订阅、注意力雷达（`inbox`）与离线 Outbox 状态 |
| **`NodeHandle`** | 读取节点 `octoii-tunnel` 实时路径/RTT 与 `node.metrics`（OS × OSC 融合资源与压力等级）、触发 `node.sync`、管理 `octoii forward` 隧道与 `Owner` 设备吊销 |
| **`SessionHandle`** | 读写 `FsScope` 与逻辑布局拓扑（`Tab/SplitTree` + `expected_rev` CAS）、管理输入队列（`send / queue.*`）、`fs.read`、`artifact.put / get`、`ask.reply`、`octoii share`，以及透传 **`octoii-browser` 远端 Handoff 推流与人类接管输入** |
| **`TerminalHandle`** | 绑定单个 `ProcInstance`：原始 PTY 二进制字节流直通回调、`keys` 输入（`OSC 7900 prompt` 点击携带 `expected_prompt_id` 抗弱网竞态）、`claim_size(Request \| Take)` / `release_size`、`pause / resume / stop`、滚动区历史分页与服务端 `grep` 检索 |

---

## 3. 可替换终端渲染抽象层（`TerminalEngine` / `TerminalSurface` / `TerminalView`）

- **`TerminalEngine`**：进程级共享的 GPU 渲染与字体/字形缓存引擎（多窗口共享同一实例，显存不翻倍），统一负责真彩色、CJK/Emoji/ZWJ 字宽一致（`DEC Mode 2027`）、原子帧刷新（`Mode 2026`）与增强输入编码（`CSI u`）；
- **`TerminalSurface`**：单个窗格对应的渲染表面，直接消费 `TerminalHandle` 下发的原始 PTY 字节流，上报点击命中（`OSC 8` 超链接）、缩放与选区，并响应 `OSC 66` 与内联图形（`APC`）；
- **`TerminalView`**：面向 SwiftUI 的薄封装视图（macOS 桥接 `NSView` + `NSTextInputClient`，iOS 桥接 `UIView` + `UITextInput`），原生支持 **CJK IME 候选框精确跟随终端光标**（未确认前绝不向 PTY 漏发半截字母）以及**非 `Mode 2004` 多行粘贴保护确认**，与上层布局和状态栏完全解耦。

---

## 4. 全原生 macOS 桌面壳（`OctoiiMac`）

- **完整逻辑布局与多窗口**：原生渲染 `Session → Tab → SplitTree` 多窗格自由分屏、拖拽重排、单窗格 Zoom 及多独立窗口查看不同 `Session`（共享单个 `TerminalEngine` GPU 实例），所有布局变更经 `expected_rev` CAS 写回服务端实时跨端同步；
- **克制的 Chrome 外框（零侵占终端正文）**：
  - 侧边栏：多节点 `Session` 树 + 顶部注意力雷达（按 `ask` > `Blocked(Permission/Auth/ResourcePaused)` > `Blocked(Question)` > `Error` > `Done` 排序）；
  - 窗格微顶栏：展示 `OSC 7` 实时 CWD、`OSC 7501` 4 状态与进度条、`OSC 7900 badge`（模型/上下文水位/环境徽章）及已退出状态（`[exited code]`）；
  - 节点健康胶囊：映射 `node.pressure`（绿/黄/红）与 `octoii-tunnel` 路径/RTT，展开直达 OS × OSC 资源视图，支持对吃满资源的 `Proc` 一键 **Pause / Resume / Kill**。
- **原生系统体验**：
  - `⌘K` 命令面板（合并内置操作与 `octoii.jsonc` 声明式 `actions`）；
  - 原生深浅色跟随并主动上报主题色供服务端缓存（`OSC 10/11` / `DEC Mode 2031`）；
  - 点击 `OSC 8 file://` 经 Ring 0 `fs.read` 侧滑只读预览远端文件，点击 `octoii://` 深度链接直达精确 `Proc` / `Artifact` / `Ask`；远端无头浏览器触发验证码/扫码时原生弹出 `octoii-browser` Handoff 接管浮层；
  - 拖拽或粘贴图片/文件至远端窗格时，自动经 `artifact.put` 上传并物化到 `$OCTOII_ATTACHMENTS/` 后借 `DEC Mode 2004` 注入路径。

---

## 5. 全原生 iOS / iPadOS 移动壳（`OctoiiIOS`）

- **iPhone / iPad 自适应投影**：iPhone 保留 `Session` 与 `Tab` 导航并将同 `Tab` 分屏叶子拍平为单屏顺滑切换视图；**iPadOS 同源编译，大屏/台前调度下自动开启与 macOS 同构的完整 `SplitTree` 分屏、外接硬件键盘 `CSI u` 与 `⌘K` 命令面板**；
- **双投影一键切换（极客终端 ↔ 家人气泡）**：
  - 默认渲染完整原生 `TerminalView`（随时可看全量 PTY 细节与操作）；
  - 对家庭共享或 Bot 驱动的 `Session`，支持一键切换至清爽的 **iMessage 式对话气泡视图**——完全基于同一条 Ring 0 事件流中的 `proc.send`（入站）、验签 **`OSC 7901`**（出站多气泡与多附件 `refs`）、`Artifact` 与 `ask.request`（审批卡片）实时投影，**彻底零双轨后端**；
- **移动端终端五条铁律**：
  1. **Keyboard Safe-Zone**：软键盘弹起/收起仅做本地视口上推，**严禁触发远端 PTY `SIGWINCH` 重排**；
  2. **`Size Owner` 零破坏默认**：打开窗格默认发 `Request`（桌面闲置/锁屏自动 reflow 适配手机宽度；桌面正聚焦时不破坏宽屏，仅顶部轻提示一键「适配本屏（`Take`）」）；
  3. **单手高频操控**：顶部 `OSC 7900 prompt` 声明式交互条（按 `input=none|text|number|secret` 精准决定是否弹键盘与占位提示 `ph`，`items` 透明展示按键角标如 `Allow [1↵]` 支持携带 `expected_prompt_id` 直发或 `prefill`，点击或任意击键即销毁）+ 底部紧凑终端辅助键栏（`Esc` / `Tab` / `Ctrl-C` / 方向键）；
  4. **`termios.ECHO` 智能键盘**：远端 `ECHO == false`（密码输入）时自动切换系统安全输入模式并禁用本地回显预测；
  5. **服务端日志秒搜**：移动端搜索日志直接调用 `TerminalHandle` 服务端 `grep`，绝不经 5G 拉取 10 MiB 全量滚动区。

---

## 6. 盲化端到端加密推送（Blind E2EE Push）

- **推送通道零明文**：APNs / 推送中继负载仅携带加密唤醒信号与不透明标识（`node_id` / `session_id` / 优先级），**绝不携带任何对话文本、命令、文件名或报错详情**；
- **iOS NSE 内存红线与锁屏安全门禁**：
  - 为严格守住苹果对 `Notification Service Extension` 的 24 MB 进程内存死线，**NSE 严禁加载完整 `octoii-host` 或同步引擎**，仅通过 App Group 共享的极薄只读密钥槽对单条轻量 E2EE 密文信封做无状态解包（峰值内存死控 **< 8 MB**）；
  - 锁屏通知栏直接回复高危 `ask.request`（`Confirm` / `Secret`）强制走 **Face ID / Touch ID 解锁鉴权**，防止他人拿起锁屏手机误点放行；普通提醒支持点击 `octoii://` 深度链接直达对应窗格。
