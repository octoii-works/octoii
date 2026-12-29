# RFC-0003 · 六个内置工具、Code Mode 与调用拦截

**Approved · 2026-12-27 · [系列索引](0000-architecture.md)**

## ExecutionEnv 与工具面

Thread 负责工具描述、调用准入、内置参数解码、调度、Hooks、可见结果和脚本语义。可选的 `env: ?ExecutionEnv` 描述目标文件系统、可选 Shell 和目录环境，资源由[宿主管理](0006-host.md#executionenv-驱动)。Octoii 官方库统一实现六个内置工具、图片处理、文件修改协调和[指令与技能发现](0005-context.md#发现协议)。宿主可以使用 Native、Memory 或自行提供 IDE、浏览器、远端文件系统适配器。

Thread 通过 Effect.tool 请求一次工具执行，通过 Effect.discover 请求一次只读发现。驱动者在 step 外调用 ExecutionEnv。目录遍历、字节分页和进程管道在该操作内完成，不逐个往返 Thread。execute 在内核运行，只有需要外部执行的子调用交给宿主。

```zig
pub const ExecutionEnv = struct {
    fs: FileSystem,
    shell: ?Shell = null,
    cwd: []const u8,
    root: ?[]const u8 = null,
    home: ?[]const u8 = null,
    platform: ?[]const u8 = null,
};

pub const PathStyle = enum { posix, windows };

pub const FileSystem = struct {
    id: []const u8,
    path_style: PathStyle = .posix,
    open_file: OpenFileFn,
    open_dir: OpenDirFn,
    write: ?WriteFn = null,
    stat: StatFn,
    realpath: RealpathFn,
};

pub const Shell = struct {
    name: []const u8,
    exec: ExecFn,
};
```

### 文件系统与目录

cwd 是目标环境的绝对工作目录，root 指定项目指令的发现范围，省略时取 cwd。home 用于用户级发现及路径展开。root 不限制文件访问。可选的 platform 是供[系统提示词](0005-context.md#系统提示词)展示的目标平台名。工具能力由实际接口决定，路径格式取自 fs.path_style，解释器由 Shell 提供。三者均不从 platform 推断。

官方库的 Path 模块按 posix 或 windows 规则处理 isAbsolute、join、resolve、dirname、basename、relative 和 isWithin。纯路径运算不访问宿主，不随编译目标变化。作用域按卷和路径分量判断，不能把 `/repo2` 当作 `/repo` 的子目录。真实访问保留可能跨符号链接的 `..`，不能先用词法归一化改变目标。

- 内置工具的文件路径、Shell 的 cwd 和发现查询使用同一规则。相对路径基于 env.cwd，绝对路径保持目标语义。Windows 支持盘符绝对路径和 UNC。Shell 命令正文、argv 参数和搜索表达式不做路径改写。
- 仅展开独立的 `~`、开头的 `~/` 和 Windows 的 `~\`。显式展开时缺少 home 则报错，缺少 home 的自动发现跳过用户级来源。`~user`、`$HOME`、`${PROJECT_ROOT}` 和 `%USERPROFILE%` 按字面处理。文件工具不接受 `file://`，宿主可在调用前转换。

五个操作都显式接收 std.Io。表中使用 Zig 调用方的方法名，openFile 和 openDir 分别委托给 open_file 和 open_dir。模型与脚本仍使用原有工具名。

| FileSystem 操作 | 宿主契约 |
|---|---|
| openFile(io, path) | 跟随符号链接，打开普通文件并返回 FileReader。目标为目录时报 IsDirectory |
| openDir(io, path) | 跟随符号链接，打开单个目录并返回 DirReader。目标不是目录时报 NotDirectory |
| write(io, path, data) | 可选。按需创建缺失的父目录，创建或整体覆盖文件。成功表示全部字节已写入 |
| stat(io, path) | 返回 FileInfo。末级为符号链接时报告链接自身，保留悬空链接与路径不存在的区别 |
| realpath(io, path, buffer) | 将解析后的实际路径写入调用方缓冲区，返回有效字节数。空间不足时报 NameTooLong。无符号链接的虚拟文件系统返回规范化路径 |

FileSystem.id 标识共享文件的命名空间。同一文件系统的不同 cwd 共用身份。ExecutionEnv 没有独立 id，恢复时另行核对[执行环境绑定](0004-storage.md#执行环境绑定)。新建目标尚不存在时，从最近存在的父目录解析实际路径并拼接剩余部分。不能将权限错误或解析失败当作路径不存在。

### Reader 契约

```zig
pub const FileKind = enum { file, directory, symlink, other };
pub const FileInfo = struct { kind: FileKind, size: u64 };
pub const DirEntry = struct { name: []const u8, kind: FileKind };

pub const Error = error{
    NotFound, AccessDenied, NotDirectory, IsDirectory, InvalidPath,
    NameTooLong, SymlinkLoop, NoSpaceLeft, ReadOnly, Unsupported,
    InputOutput, Canceled, OutOfMemory,
};
```

| Reader 方法 | 返回值 | 语义 |
|---|---|---|
| FileReader.read(io, offset: u64, buffer: []u8) | Error!usize | 从零基字节偏移读取，只有 buffer[0..n] 有效。连续调用可指定不同偏移 |
| DirReader.next(io) | Error!?DirEntry | 按文件系统枚举顺序逐项返回名称和类型，耗尽后返回 null |
| 两者的 close(io) | void | 释放本次打开的资源，包括句柄、缓冲区及远端迭代状态 |

- **文件读取。** 同一 Reader 始终读取打开时的对象。原路径改名或被替换后不能改读新文件。该保证不覆盖原文件被原地修改的情况。读取前检查偏移与长度运算。非空缓冲区应读满或到达文件末尾，底层短读时继续读取。到达或越过末尾返回 0。空缓冲区返回 0，不能据此判断文件结束。读取错误和取消必须显式返回。
- **目录遍历。** name 只含单个名称，排除 `.` 和 `..`。kind 描述目录项自身，符号链接保留 symlink 类型。name 借用至下一次 next 或 close，跨迭代保留时必须复制。适配器可分批获取条目，不能要求先收集整个目录。扫描预算耗尽时报告不完整，不能伪装成正常结束。
- **生命周期。** 一次工具执行或发现操作拥有它打开的 Reader。打开成功后立即安排 `defer reader.close(io)`，正常结束、提前退出、失败或取消均释放一次。关闭后不得使用。Reader 不进入 Thread、执行快照、历史、脚本或 ABI 载荷。

ExecutionEnv 负责跨块 UTF-8 解码、行号、图片识别与缩放，以及搜索结果的排序和[无状态分页](#无状态分页)。FileInfo.size 是字节数，读取和分配仍受实际字节预算约束。底层读取大小独立于模型的输出预览限制。

### 工具能力

无 ExecutionEnv 时隐藏六个工作区工具并跳过文件发现。未提供 fs.write 时，直接调用和脚本入口都隐藏 write、edit。Shell 能力单独判断，缺少 shell 时不暴露命令执行。宿主通过 Shell.exec 支持[命令执行与输出](#shell-执行与输出)，包括工作目录、超时、取消、流式输出和日志文件。Store 保持独立。

| 模型可直接调用 | 内核行为 | 宿主能力 |
|---|---|---|
| read | 分页读取文件或加载图片 | 读取、查询 |
| write | 创建文件或整体覆盖 | 写入 |
| edit | 基于执行时的原文校验全部替换，一次写入 | 读取、写入 |
| grep | 在限定范围内搜索内容，限制扫描量和输出 | 遍历、读取 |
| glob | 匹配工作区路径，稳定排序并分页 | 遍历 |
| shell | 指定工作目录，限制输出，报告退出状态 | 进程 |
| execute | 在独立 QuickJS-ng 环境运行异步 JavaScript 函数体 | 按子调用决定 |

grep、glob 不调用外部命令。六个内置工具统一使用宿主文件系统路径。历史目录由宿主按需暴露，读取规则见 [0005](0005-context.md)。Blob 引用只在内部解析。路径范围和隔离由宿主实现。原生 CLI 默认使用进程的文件系统权限。

前六项也向脚本开放。禁止递归 execute。外部工具只能由宿主注册，或由宿主的 MCP 客户端适配后注册，统一通过 Code Mode 使用。保留内置名称，外部命名空间冲突时拒绝注册。目录仅显示当前允许发现的工具。脚本通过全局 search() 查询目录，不扩充顶层工具列表。

## ToolDefinition

内置工具、execute 和外部工具共用一份可序列化的工具定义。同一活动目录内以 name 唯一标识工具。模型声明、工具目录和脚本签名由它生成，调度和恢复使用其中的执行策略。宿主执行函数、连接和凭据留在宿主，内核无需另一份注册或绑定描述。

```zig
pub const ToolDefinition = struct {
    name: []const u8,
    description: []const u8,
    guidelines: []const []const u8 = &.{},
    input_schema: JsonSchema,
    output_schema: ?JsonSchema = null,
    execution_mode: ExecutionMode = .sequential,
    replay: Replay = .unsafe,
    source: ?[]const u8 = null,
};

pub const ExecutionMode = enum { sequential, parallel };
pub const Replay = enum { safe, unsafe };
```

JSON 字段为 name、description、guidelines、inputSchema、outputSchema、executionMode、replay 和可选的 source。Zig 的 execution_mode 对应 JSON 的 executionMode。未指定调度模式时串行执行，重放策略默认为 unsafe。

外部工具可由宿主提供不含凭据的 source，标识调用目标。内核仅将其纳入脚本的契约校验，不将其展示在提示词、search() 或模型请求中。原生 MCP 适配器使用声明层级、服务名、启动命令及参数、工作目录、端点和 OAuth 配置计算来源。资源工具按可路由服务集合共同核对。环境变量、请求头、令牌和可执行文件内容不参与计算，宿主仍负责确认实现语义与账号连续性。

description 说明工具用途和调用契约。可选 guidelines 只写影响选择或组合工具的简短建议，示例见下方工具文案。无需重复参数说明或增加 promptSnippet。guidelines 不作为额外字段发送给 Provider。

内核只收集本次可直接调用的工具的建议，按[系统提示词](0005-context.md#系统提示词)规则合并。execute 可声明 Code Mode 使用建议。仅供脚本调用的外部工具及 MCP 工具的建议留在按需发现的目录中，不提升为系统指令。

| 工具 | 固定调用入口 | executionMode | replay |
|---|---|---|---|
| read、grep、glob | 模型与脚本 | parallel | safe |
| write、edit、shell | 模型与脚本 | sequential | unsafe |
| execute | 仅模型 | sequential | safe |
| 外部工具（含 MCP） | 仅脚本 | sequential（默认） | unsafe（默认） |

内核按工具来源确定调用入口，再按宿主能力和配置过滤。注册者不能更改入口。execute 由内核运行，safe 仅允许按已提交前缀重放脚本，每个子调用独立应用自己的重放策略。

executionMode 决定是否允许并发，replay 决定中断后是否可自动重放，两者独立。parallel 不保证同时启动。允许并行的 unsafe 工具仍须在派发前提交意图。直接调用和脚本子调用遵循同一调度规则。

输出预览由内核统一限制，默认最多 50 KiB 或 2000 行，宿主可收紧。read、grep、glob 按各自规则分页，shell 保留尾部，execute 保留首尾。外部工具可自行精简结果，文本预览默认保留头部。结构化结果超限时按契约分页、外置或明确失败，不能截断成无效 JSON。

## 文件读写

- read、grep、glob 属于可重放读取。未提交的读取可重新执行，数据可能变化。已提交结果始终复用。
- 恢复时按 name 查找工具，核对原调用契约与当前能力。只有原定义与当前定义都明确为 safe 时，才可自动重放。
- read 返回文件内容和必要的分页信息。模型和脚本无需传递文件版本，Thread 不缓存读取基线。只要掌握准确的目标文本，就可以直接调用 edit。
- write 仅接收 path 和 content。文件不存在则创建，存在则替换全部内容。整体覆盖可能丢失其他修改，局部变更优先用 edit。
- 同一宿主内共享 FileSystem.id 的所有 ExecutionEnv 使用同一套写入协调。已有目标由 realpath 尽可能返回一致的实际名称，按文件系统身份和实际路径串行处理 write、edit。保留原始大小写，不从平台猜测大小写规则，不统一转小写。
- 新建目标或无法可靠区分别名时扩大协调范围，必要时独占该 FileSystem 的写入。范围锁必须与覆盖范围内的普通写入互斥。取得锁后重新核对目标，edit 从读取到写回保持同一临界区。宿主外部进程或 Shell 的直接写入不受这套协调约束。

### 单文件批量编辑

直接调用和 Code Mode 共用一种 edit 输入。仅接收 path 和非空 edits 数组，两者均必填。仅修改一处也传数组，不接受顶层 old 或 new。

```json
{
  "path": "src/main.zig",
  "edits": [
    { "old": "const foo = 1;", "new": "const foo = 2;" },
    { "old": "const bar = 3;", "new": "const bar = 4;" }
  ]
}
```

1. 每项必须提供字符串 old 和 new。old 非空，new 为空字符串表示删除。分配前检查条目数、输入字节和结果大小上限，长度计算检查溢出。
2. 以执行时读取的完整文件为原文。每个 old 在下述匹配视图中必须恰好出现一次。将命中位置映射回原文件字节区间后再检查重叠。所有匹配区间互不重叠，允许相邻。替换产生的文本不能成为其他项的匹配来源，交换数组顺序不改变结果。
3. 全部校验通过后按原文位置组装完整结果，保留匹配范围外的全部内容，由 ExecutionEnv 一次写回。任一项缺失、歧义或重叠时整批拒绝，并按原数组下标定位问题。
4. 整批共用一个调用身份、一组调用前后钩子和一个 ToolResult。成功返回整批变更摘要。

#### 文本匹配与换行

- 匹配时跳过文件开头的 UTF-8 BOM，写回时原样保留。原文正文与 old 均将 CRLF 视为 LF。除此之外逐字节精确匹配，包括缩进、行尾空白、单独的 CR 和标点。禁止模糊替换。
- 写回时只处理 new 中的换行。优先沿用被替换片段内首个换行的风格；片段不含换行时取所在行的结束符，末行无结束符时沿用前一行，文件原本无换行时默认 LF。未匹配区域按原字节复制，不自动补末尾换行。
- 匹配失败时报告 edits 的零基下标和原因。未找到时提示重新读取并核对空白，多处命中时报告匹配数并建议增加上下文，重叠时指出冲突的两项。诊断不能改变匹配结果。

## 工具描述和大输出

| 工具 | description | guidelines（每句一项） |
|---|---|---|
| read | Read a text file or image. Text reads support pagination. | Read relevant code before modifying it. |
| write | Create a file or replace its entire contents. | Use write for new files and complete rewrites. |
| edit | Replace one or more unique, non-overlapping passages. Match whitespace exactly except for LF and CRLF differences. | Prefer edit for targeted changes. Batch independent changes to the same file in one call. |
| grep | Search file contents using a regular expression or literal text. Returns matching lines with paths and line numbers. | 无 |
| glob | Find files by path pattern. Use `**` for recursive matching. | 无 |
| shell | Run a shell command in the specified or current working directory. Returns the exit code and combined output. Large results show the tail and a full log path when available. | Prefer dedicated file tools over shell commands when available. Inspect saved output instead of rerunning commands. |

模型根据工具描述决定何时使用它。参数说明给出单位、默认值、起始位置。读文件从第 1 行开始，检索的 offset 从 0 开始。内置工具的参数声明由模型适配器和 Code Mode 共用，脚本说明额外标明结构化结果和错误字段。禁用的工具不出现在可用目录里。

### 无状态分页

直接调用与 Code Mode 使用相同的 offset、limit 和可选 nextOffset。单页默认最多 50 KiB，条目数和字节数先到者生效。模型看到格式化内容和必要的继续提示，脚本获得下表中的字段。仅在仍有后续内容时返回严格递增的 nextOffset，下一次原样传给 offset，末页省略。无需计算总数。

| 工具 | offset 含义及默认值 | limit 默认值 / 上限 | 程序值 |
|---|---|---|---|
| read 文本 | 从第 1 行开始 | 2000 / 2000 行 | text、可选 nextOffset |
| grep | 跳过 0 个匹配行 | 100 / 200 条 | matches、可选 nextOffset |
| glob | 跳过 0 条路径 | 100 / 200 条 | paths 字符串数组、可选 nextOffset |

- read 只返回完整行。剩余空间不足时将下一行留到下页。若单行本身超过单页字节上限，单独返回空 text 和明确诊断，注明行号与大小，跳过该行并指向下一行（如有）。不得将提示混入文件正文。图片不接受分页参数，使用独立的图片限制。
- grep 按路径和行号稳定排序，每个命中行只计一次。每项含 path、从 1 开始的 line 和 text。超长行截取匹配位置附近最多 512 字节的 UTF-8 完整片段，并标记 truncated 为 true。该标记仅表示行内省略。
- glob 按路径稳定排序。搜索分页保留完整条目，按实际交付数量推进。若首项无法容纳则明确报错，不能返回无法推进的空页。扫描预算耗尽时报告搜索不完整。
- Reader 的迭代状态只在单次工具调用内有效。下一页使用 offset 重新查询，不保留跨调用游标或结果缓存。文件系统发生变化时，跨页可能出现重复或遗漏。

### Shell 执行与输出

直接调用和 Code Mode 共用三个输入字段。

| 字段 | 语义 |
|---|---|
| command | 必填的非空命令字符串 |
| cwd | 可选工作目录。相对路径基于 env.cwd 解析，省略时使用 env.cwd，仅对本次调用生效 |
| timeout | 可选的正整数毫秒数。省略时工具不设置超时，0 无效。显式指定时限制整次执行，不因输出活动而续期 |

模型及 Code Mode 只使用上述三个字段，command 映射为 `Command.shell`。`ExecOptions.env` 只表示本次进程的环境变量变更，与驱动层的 `env: ?ExecutionEnv` 分属不同接口。SDK 可直接调用 `shell.exec(io, arena, command, options, progress)`，进度回调可省略。以下为宿主接口，返回的字符串由调用方提供的 arena 持有。

```zig
pub const Command = union(enum) {
    shell: []const u8,
    argv: []const []const u8,
};

pub const EnvEntry = struct {
    name: []const u8,
    value: ?[]const u8,
};

pub const ExecOptions = struct {
    cwd: []const u8,
    env: []const EnvEntry = &.{},
    inherit_env: bool = true,
    timeout_ms: ?u64 = null,
    max_output_bytes: usize = 50 * 1024,
    max_output_lines: usize = 2000,
    max_file_bytes: u64 = 64 * 1024 * 1024,
};

pub const Termination = enum { exited, signaled, timed_out, cancelled };

pub const ExecResult = struct {
    termination: Termination,
    exit_code: ?u32 = null,
    signal: ?[]const u8 = null,
    output: []const u8,
    truncated: bool = false,
    full_output_path: ?[]const u8 = null,
    output_error: ?[]const u8 = null,
    total_bytes: u64,
    total_lines: u64,
    duration_ms: u64,
};
```

- **启动。** 每次调用启动独立的前台进程，关闭标准输入，cwd 使用解析后的目标目录。shell 交给[宿主选定的解释器](0006-host.md#原生-shell)，argv 直接启动首个元素指定的程序，其余参数逐项传递。空数组、空程序名或无法启动时返回错误，不合成进程退出码。cd 和 export 不影响后续调用。内核不管理后台任务或持久 Shell 会话。
- **环境。** inherit_env 默认开启。按目标进程的基础环境、原生非交互默认值、宿主覆盖、本次 ExecOptions.env 的顺序合并，后者优先。关闭继承时只用本次 env。null 删除变量，空字符串保留空值。合并仅影响本次启动。远程执行不自动传送驱动机器的环境。环境表不进入 Thread、日志、请求或持久化快照。命令自行输出的内容仍按普通输出处理。
- **取消与超时。** 即使调用无 timeout，宿主仍可施加独立时限。宿主按 Ticket 处理 Effect.cancel，原生执行通过 std.Io 传递取消。命令时限、宿主时限和取消取最先触发者。已退出的进程保留原结果。先请求受管理的进程树退出，原生默认宽限 3 秒，再强制终止仍在运行的进程并回收。管道排空另有有限等待时间，后代持有管道不能导致永久等待。输出收尾后只交付一次最终结果。
- **结果。** 正常退出码 0 对应 completed，非零退出、信号终止和超时对应 failed，确认取消后才报告 cancelled。保留已捕获的输出、实际退出码和信号，没有退出码时 exitCode 为 null。超时不转后台，不自动重试。无法确定执行结果时按 [RFC-0004](0004-storage.md#哪些操作可以继续) 交付 interrupted，不伪造 ExecResult。重启不接管进程或重跑命令。

### 输出捕获

官方库提供可复用的 OutputCapture。原生执行从第一块数据开始，按接收顺序合并 stdout 和 stderr，持续写入宿主提供的文件，增量统计字节数和行数。独立维护尾部预览，默认取末尾 2,000 行和 50 KiB 中先达到的限制，跨块解码并保留完整 UTF-8 边界。实时进度可以合并或丢弃，不能阻塞管道或影响日志及最终结果。

预览省略内容时 truncated 为 true。完整文件写入并关闭成功且可通过同一 env 的 read、grep 访问时，才可提供 fullOutputPath。远端可就地捕获，只回送进度、尾部、统计、状态和可用路径。模型看到尾部、行范围、退出状态和必要诊断，应检索已保存的输出，不能仅为取回旧输出而重跑命令。

文件写入失败或超过文件上限时停止保存，继续消费管道并维护预览。排空不完整或保存失败时通过 output_error 报告原因，省略完整路径。保存状态独立于进程退出状态。文件由[宿主管理](0004-storage.md#blob-与工具输出)，Execution 不复制原始字节。脚本恢复只重放已提交结果。

## ToolResult 与结果投影

工具返回一份 ToolResult。ToolResult 和 ToolResultMessage 的 status 均使用 ToolStatus。宿主用 Ticket 关联调用，内核按消费者选择字段。工具专属字段由各工具定义，通用结果无需为每一种工具扩展。

| 字段 | 语义 |
|---|---|
| output | 面向模型的有序文本或图片块，作为 ToolResultMessage.content 的来源 |
| structuredOutput | 供脚本使用的程序值，由工具实现或宿主适配器按 outputSchema 生成。缺失与显式 JSON null 分开表示 |
| details | 可选的 UI 数据，例如 Diff、Patch 和变更行。默认不发送给模型或脚本 |
| diagnostics | 有序诊断，每项含 severity（info、warn、error）、可选 code 和 message。截断、翻页提示和退出原因独立于原始内容 |
| status | completed、failed、cancelled 或 interrupted。interrupted 表示调用被中断且结果无法确定，不能据此推断操作未生效 |
| usage | 工具自身产生的可选用量。与调用它的模型请求分别计量 |

对顶层调用，内核结合 output 和必要诊断生成模型投影。保留结构化诊断，投影时只渲染一次。[后置钩子](#结果交付与后置钩子)可转换模型、UI 和脚本各自的交付内容。对嵌套调用，脚本只获得最终程序值，不接收整份 ToolResult。内核不从工具结果推导终止、移交或修改工具集的命令。

| 内置工具 | 模型可见摘要 | 程序值 | UI 可选详情 |
|---|---|---|---|
| read | 文本、图片或分页提示 | text 与可选 nextOffset，或图片 | 路径、尺寸 |
| write | 写入状态 | 写入字节数 | 路径、写入字节数 |
| edit | 修改摘要 | 替换数量 | Diff、Patch、变更行 |
| shell | 有界输出尾部及必要诊断 | output、exitCode、truncated、可选 fullOutputPath | 终止原因、信号、耗时及输出统计 |
| grep | 格式化命中项 | matches 与分页信息 | 匹配数 |
| glob | 路径列表 | paths 与可选 nextOffset | 文件数 |
| execute | 显式图文输出、独立日志区块与必要诊断 | 不允许嵌套调用 | 耗时、子调用进度 |

声明 outputSchema 的工具由实现方保证返回值符合约定。内核只检查结果封装、编码、资源上限和程序值是否存在。脚本接收通过检查的最终 structuredOutput，包括契约允许的显式 JSON null。工具失败时仍可有可用值，例如 shell 非零退出时脚本能检查 exitCode，实际 status 仍为 failed。未声明 outputSchema 时，成功返回有界文本，失败拒绝 Promise。诊断不混入程序值。

声明了输出但成功结果缺少程序值，或宿主报告结果无法按契约交付时，保留实际执行状态并附 invalid_output 诊断。脚本收到拒绝，告知操作可能已经完成。按原调用记录这次交付，恢复时复用拒绝，不重新执行工具。

```js
const { output, exitCode, fullOutputPath } = await tools.shell({ command: "zig build test" })
return { passed: exitCode === 0, output, fullOutputPath }
```

```js
const { matches } = await tools.grep({ pattern: "TODO" })
return matches.map(match => match.path)
```

## 工具进度与最终结果

宿主可发送零到多次 `Input.tool_progress`，完成后通过 `Input.tool_result` 回送最终结果。两者使用同一尝试的 Ticket。以下类型描述投递语义。

```zig
pub const ToolProgress = struct {
    ticket: Ticket,
    update: ToolUpdate,
};

pub const ToolUpdate = union(enum) {
    output: []const u8,
    details: Json,
    diagnostic: Diagnostic,
};
```

| 更新 | UI 处理 |
|---|---|
| output | 按到达顺序追加文本片段 |
| details | 用新值替换当前展示详情 |
| diagnostic | 追加一条临时诊断 |

Thread 校验 Ticket 和当前阶段后，仅向观察者发布 tool_update。进度不能驱动工具调度、完成脚本 Promise 或改变模型窗口。status 和最终用量取自真实 ToolResult。脚本程序值按最终结果和已确认的补丁确定。需要保留的输出、详情及诊断必须由工具在最终结果中提供。省略或显式返回空内容都不会触发内核从进度补全。UI 用最终结果收尾，不能把最终预览再次拼到流式文本后面。

例如 shell 可以在运行中展示全部构建进度，结束后只返回有界尾部、退出码和可选的 fullOutputPath。工具独立维护输出文件和预览，关闭实时展示不会改变两者。未收到结果就中断时，已有输出不能证明命令成功或未执行。

## Schema 契约

JSON Schema 描述接口。工具目录以不可变的 `std.json.Value` 保存 JsonSchema。`schema.zig` 只提供两个核心能力。

| 接口 | 职责 |
|---|---|
| `schema.of(T)` | 从内置工具的 Zig 类型、默认值和可选字段元数据生成 JSON Schema |
| `schema.typescript(schema)` | 按需将声明渲染成供模型阅读的 TypeScript 类型 |

内核不编译或执行通用 JSON Schema 校验器，也不引入独立的校验运行时。以下规则仅针对工具声明。配置解析、协议解码和交互表单仍由各自实现检查。

### 内置工具

六个工作区工具与 execute 以 Zig 类型为准。通过 comptime 反射生成声明，用可选的 `pub const fields` 补充描述和约束，字段拼写及约束类型在编译期检查。

```zig
pub const ReadInput = struct {
    path: []const u8,
    offset: u32 = 1,
    limit: u32 = 2000,

    pub const fields = .{
        .path = .{ .description = "Absolute or relative file path." },
        .offset = .{ .description = "First line, starting at 1.", .minimum = 1 },
        .limit = .{ .minimum = 1, .maximum = 2000 },
    };
};
```

- struct 对应 object，内置入参拒绝未知字段。bool、整数和浮点分别映射 boolean、integer、number。字符串枚举映射 enum，UTF-8 字符切片映射 string，其他列表映射 array。跨语言的大整数身份和偏移按 [0004](0004-storage.md) 编码，禁止静默丢失精度。
- 字段是否必填取决于有无默认值，是否接受显式 null 取决于类型。无默认值的 `?T` 必填且可空，有默认值的 `T` 可省略但不可空。JSON Schema 的 default 只作声明，实际默认值由内核或工具应用。
- 直接调用和脚本调用共用 Zig 类型解码和工具自身的业务检查。拒绝越界、类型错误与非法参数组合，不把字符串转换成数字。字段元数据描述的范围必须由实现检查，例如 read 的 limit 必须在 1 至 2000 之间。用边界测试核对声明与行为。
- Provider 适配器只编码可直接调用的内置声明，协议差异在各自编码器中处理。编码不能修改工具目录或放宽实际调用检查。

### 外部工具与 MCP

注册时检查名称、声明的基本形状、JSON 编码和资源边界，保留原始 inputSchema 和可选 outputSchema。复杂关键字或无法渲染的类型不影响合法工具注册。内核检查脚本入口、当前绑定、参数对象、JSON 可表示性、字节数、嵌套深度和元素数。前置钩子处理后的最终参数按其 JSON 值交付，不依据声明补默认值、删除未知字段或隐式转换类型。

外部实现、宿主适配器或 MCP Server 负责参数语义与结果契约。宿主在执行副作用前完成其所需的输入检查，并将参数错误按原调用返回。Thread 不执行完整的 JSON Schema 验证。外部声明只用于目录、签名和绑定快照，不发送给模型的原生工具接口。

### 签名渲染

按需渲染基础类型、数组、对象、required、可空类型、enum 和 const。anyOf 和 oneOf 近似为联合类型，allOf 近似为交叉类型。字段名按 JavaScript 语法转义。签名不承担运行时校验，也不参与重放等价判断。

只在当前文档内按 JSON Pointer 解析本地 `$ref`，包括 `$defs` 和 `definitions`。限制渲染深度、引用展开次数和输出字节，不访问网络或文件。遇到递归、缺失引用、远程引用或无法表达的类型时，仅把受影响的部分显示为 unknown，保留其他可读字段。原始声明不变。

## 注册与发现

宿主提交 ToolDefinition，按 name 定位实现。拒绝同一目录中的重名注册；显式更新在新目录生效。工具不要求版本号或定义摘要。[MCP 客户端](0006-host.md#mcp-客户端与配置)将 tools/list 结果映射为命名空间下的 ToolDefinition。仅开放脚本入口，默认串行且不可自动重放。工具注解只作提示。Thread 通过普通 tool Effect 派发，宿主转发 tools/call，不增加 MCP 专属 Input、Effect 或 Entry。

宿主把 content 映射为模型可用的内容块，按工具输出契约处理 structuredContent，将 isError 映射为失败结果，进度通知按调用身份转为 ToolUpdate。取消时将请求传递给客户端，发出取消通知本身不能证明服务端已停止。目录刷新沿用脚本快照和绑定核对规则。

参数说明和操作指导保留在定义中。inputSchema 和 outputSchema 按[签名渲染](#签名渲染)生成脚本接口说明，QuickJS-ng 只执行 JavaScript。

### MCP 资源工具

官方 MCP 适配器保留 `mcp` 命名空间。即使尚未连接服务，也拒绝同名外部命名空间。存在支持资源的可见服务时通过普通 ToolDefinition 注册以下脚本工具，最后一个此类服务离开后从新目录移除。服务自身的工具仍在各自命名空间下。资源工具不进入模型顶层列表，也不扩展 read 的路径语义。

| 脚本调用 | MCP 方法 | 返回值 |
|---|---|---|
| `tools.mcp.list_resources({ server, cursor? })` | resources/list | server、resources、可选 nextCursor |
| `tools.mcp.list_resource_templates({ server, cursor? })` | resources/templates/list | server、resourceTemplates、可选 nextCursor |
| `tools.mcp.read_resource({ server, uri })` | resources/read | server、contents |

server 必须精确指定配置中的服务。列表每次返回一页，后续请求将 nextCursor 原样传回同一服务的同一列表方法。读取时 URI 只传给指定服务，客户端不自行访问该地址。资源内容按数据处理，文本和图片复用现有输出限制。脚本通过 text、image 或 return 显式选择模型可见内容。资源读取需要补充输入时沿用[宿主交互流程](0006-host.md#mcp-交互)。

### JavaScript 工具命名空间

六个内置工具直接挂在 tools 下。外部工具必须以 `namespace.localName` 注册，按第一个点分隔为两个非空部分。命名空间由宿主指定，可由多个工具共享。MCP 适配器可以使用服务名作为命名空间，保留工具原名中的点和连字符。命名空间不得占用内置工具或 execute 的名称，即使对应工具暂时停用。

| ToolDefinition.name | JavaScript 调用 |
|---|---|
| `read` | `await tools.read({ path: "README.md" })` |
| `github.get_issue` | `await tools.github.get_issue({ number: 42 })` |
| `my-server.issue.get` | `await tools["my-server"]["issue.get"]({ number: 42 })` |

动态调用使用 `await tools[namespace][localName]({ number: 42 })`。保留原始大小写和标点，不生成别名或扁平入口。tools 和各命名空间均为冻结的无原型对象。只有叶节点可调用。隐藏不可用的工具及没有可见工具的命名空间。

映射只发生在 JavaScript 绑定层。注册、发现、钩子、调度、持久化及重放均使用完整注册名。生成签名时展示对应的 JavaScript 访问路径，例如 `tools.github.get_issue(args: { number: number }): Promise<{ title: string }>`。

### 目录注入

对话请求启用 execute 时，内核生成独立的 [codemode 区块](0005-context.md#系统提示词)。固定的 execute 描述不随外部目录变化。区块依次包含以下内容。

1. **运行接口**。简述顶层 await、tools 调用、同步 search()、显式返回、text、image、console 日志和 store、load、keys 的用法。说明外部工具只能在 execute 内调用。
2. **内置工具返回值**。仅列出当前可从脚本调用的内置工具。按名称稳定排序，从 outputSchema 生成紧凑的 await 结果类型。无输出声明时使用 string。输入参数由顶层工具声明提供，不重复注入。
3. **外部命名空间**。每个可见命名空间一行，按名称稳定排序。宿主可为命名空间提供简短描述，缺省时只展示名称。描述按单行数据渲染，不从工具说明或 MCP 指令中拼接。省略工具数量、外部工具名列表、签名和 Schema。外部工具的调用路径与完整签名通过 search() 获取。

只有 glob 和 github 可用时的示例节选。

```text
Run JavaScript with top-level await in execute.
Use search({ namespace: "github" }) to find external tools and their signatures.
Call external tools only inside execute. Return only the data you need.

Built-in results after await:
- tools.glob(...) -> { paths: string[], nextOffset?: number }

Namespaces:
- github: Repositories, issues and pull requests.
```

目录沿用系统提示词的资源边界，不提供单独的注入预算、固定展示工具或延迟暴露选项。若命名空间列表超限，按完整行保留稳定前缀并提示可用 search() 查询其余工具。提示不含动态计数。省略展示不影响搜索范围。

同一份[系统基线](0002-model.md#systemmessage)内，提示词按最终渲染内容去重。非空命名空间内部的工具增删、Schema 更新或重连若不改变渲染内容，不追加 system 消息。每次 execute 仍固定当时完整的可见定义，重放使用原快照，不能从提示词摘要重建目录。

### 工具发现

全局同步函数 `search()` 是唯一的目录查询接口。它在本次 execute 冻结的目录中查询脚本可调用的工具，无需 await、宿主 I/O 或子调用。查询结果可在重放时从同一目录重建。[宿主](0006-host.md#mcp-连接生命周期)只发布已就绪的工具。search() 不触发连接或等待，不返回 pending 字段。未命中只表示该快照没有匹配项。新增绑定在下一次 execute 可见。撤销和权限收紧立即约束未派发的调用，搜索命中不保证后续调用成功。

```js
return search("github.get_issue")
```

```json
{
  "matches": [
    {
      "name": "github.get_issue",
      "path": "tools.github.get_issue",
      "description": "Get a GitHub issue by number.",
      "signature": "(args: { number: number }) => Promise<{ title: string }>"
    }
  ]
}
```

- `search("github issue")` 是 `search({ query: "github issue" })` 的简写。省略查询时列出可见工具。可用 `search({ namespace: "github", query: "issue", offset: 0, limit: 10 })` 精确限定命名空间。所有选项可省略。
- query 按空白分词，各词均须在完整名称或描述中出现，忽略 ASCII 大小写。完整注册名精确命中优先，其余按注册名稳定排序。按完整名称查询即可获得声明，无需第二次查询。
- 每项返回完整注册名 name、可直接阅读的 JavaScript 访问路径 path、工具描述 description 和由输入输出 Schema 生成的 TypeScript 函数类型 signature。path 采用正确转义的点号或方括号表示法，仅作展示。动态调用按原名取属性，不执行返回的字符串。
- 沿用无状态分页。offset 从 0 开始，limit 默认 10。按条目数和字节预算返回完整声明，有后续结果时提供 nextOffset，末页省略。无匹配时 matches 为空数组。单条声明无法容纳时报告明确错误，不返回残缺签名。
- 外部工具不进入模型的顶层工具列表。即使模型猜中注册名，直接发出的 function_call 仍按不可用处理。脚本不能伪造父调用身份。

宿主可通过 replaceBindings 同时给出就绪定义和暂时离线的命名空间。两者不能重叠。离线标记只影响原目录已声明且尚未派发的脚本调用，不进入 search()、模型提示词和持久化目录。未列为离线的缺失绑定、明确停用或恢复后契约不符的调用按 unavailable 拒绝。已派发且无法确认原绑定的操作按 interrupted 收尾。

恢复已完成调用时复用原结果，不依赖当前实现。需要继续执行时，核对原工具来源及其入口，并核对冻结的原始输入输出声明、replay 和 executionMode。不能用渲染后的签名代替原声明，也不推导不同 Schema 的语义等价性。契约不兼容时停止并报告，不能仅凭同名自动重跑。内核无法识别声明不变的实现行为变化，宿主应确保语义连续，或为不兼容实现使用新名称。

尚未提交执行意图时，原绑定暂缺可以保留待处理操作并报告缺失项。停用工具会使相应的未决钩子失效。已有执行意图但无已提交结果时，绑定缺失、停用或不兼容均不得重跑，按 [RFC-0004](0004-storage.md#哪些操作可以继续) 收尾。

## 统一调用路径

[模型响应](0002-model.md#工具声明与派发边界) 完整且成功后，内核才处理顶层工具。参数 JSON 损坏、响应截断或缺失终态时，整批不触发钩子、不派发工具。每个脚本子调用有独立 CallId、父 CallId 和父调用内的递增序号。相同参数的两次调用是两个独立操作。

### Hooks

宿主在创建或恢复 Thread 时分别启用两个全局工具钩子，默认均关闭。直接调用、父 execute 和每个脚本子调用（含 MCP）独立经过同一流程。Effect.discover、内部 Blob 读取、同步 search() 和脚本 Store 操作不触发钩子。

```zig
pub const Hooks = struct {
    before_tool_call: bool = false,
    after_tool_call: bool = false,
};

pub const HookAction = union(enum) {
    proceed: ?Json,
    skip: []const u8,
    failed: []const u8,
};

pub const ToolResultPatch = struct {
    output: ?[]const Content = null,
    structured_output: ?Json = null,
    details: ?Json = null,
    diagnostics: ?[]const Diagnostic = null,
};
```

启用的阶段通过 Effect.hook 请求宿主处理。请求包含阶段、Ticket、可选父 CallId、完整注册名和参数，后置请求还携带真实 ToolResult。宿主自行筛选工具、组合处理器并返回一份最终决定。内核不按名称或副作用分类。宿主可以异步回送，普通用户输入不能代替回执。只接受当前实例、阶段与 Ticket 均匹配的回执。

### 参数检查与前置钩子

1. **基础检查。** 先解析工具名，核对入口、绑定和当前能力，检查参数是可表示的 JSON 对象，并限制字节数、深度和元素数。工具不存在、调用入口不匹配或参数封装无效时不触发钩子。单项拒绝按原调用身份收尾，不影响同批其他合法调用。
2. **before_tool_call** 在基础检查后、Zig 类型解码和业务校验前接收原始参数。按[提交边界](0004-storage.md#提交边界)保存待决请求。重启时可能重新呈现决定尚未提交的请求，宿主应按同一调用身份幂等处理。Input.hook_resolved 携带原 Ticket 和 action。proceed 未提供替换对象时沿用原参数，提供时整体替换 arguments。skip 和 failed 均不执行工具，保留原因，status 为 failed，诊断码分别为 skipped 和 hook_failed。
3. **最终检查。** 对替换对象重新执行基础检查。等待回执后即使未改参也须复核入口、绑定和能力。按[工具来源](#schema-契约)检查最终参数。内置工具此时才做 Zig 解码和业务校验，外部工具由实现方在执行前完成语义检查。最终参数无效时按原 CallId 返回 invalid_arguments。write、edit 以最终路径发起 [Effect.discover](0005-context.md#在工具批次中发现新要求)，收到有效结果前不得提交 running 或派发写入。关闭钩子也必须执行这些检查。
4. **派发。** 前置钩子只允许替换参数。工具名、调用入口、父子关系、CallId 和 Ticket 均不变。改参不增加 attempt，不再次触发前置钩子。原始调用留在 AssistantMessage 或脚本声明记录中，执行意图保存最终参数。按 [RFC-0004](0004-storage.md#提交边界) 确认必要依赖后派发，宿主实际执行前再核对能力与绑定。

例如 read 收到 `{"path":"README.md","limit":"100"}` 时，宿主可以显式替换为 `{"path":"README.md","limit":100}`。若钩子关闭或沿用原值，Zig 解码仍拒绝字符串。内核不会隐式转换类型。

### 结果交付与后置钩子

1. **记录执行结果。** 启用 after_tool_call 时，先确认真实 ToolResult 和实际参数，再请求转换，包括只读调用和返回失败的工具。校验未通过或前置钩子阻止执行时，不再请求后置转换。内部生成的中断或取消结果按[恢复规则](0004-storage.md#哪些操作可以继续)收尾，不得伪造程序值。
2. **转换。** 宿主以 Input.transformed 回送原 Ticket 和 ToolResultPatch，或报告转换失败。补丁只允许替换 output、structuredOutput、details、diagnostics。省略字段保留原值，空补丁表示不修改。对 JSON 值，Zig 的可选值缺失对应字段省略，显式 JSON null 是一个值。补丁不得修改真实 status、usage、工具名、参数、身份或脚本 Store。内核生成的必要诊断仍须保留。
3. **验证。** 重新检查交付字段的类型、编码和资源限制。提供 structuredOutput 的宿主负责满足原 outputSchema，内核按[输出契约](#toolresult-与结果投影)核对封装和可交付性。无 outputSchema 时，成功的脚本调用取转换后的有界文本，不能通过补丁改为结构化返回。转换失败或补丁无效时保留实际状态和用量，分别附 hook_failed 或 invalid_output。顶层仅交付受限诊断，子调用拒绝 Promise，不回退到未转换的内容，不重跑工具。
4. **提交并交付。** 顶层按原 CallId 生成唯一的 tool_result，按声明顺序交给模型。子调用不生成独立的模型消息，按[重放协议](#重放协议)先确认脚本可见的值或拒绝，再交付 Promise。已确认的交付结果直接复用。后置钩子只做可重复的转换，不派发业务副作用。

例如对声明了可空对象结果的外部工具，以下两份补丁分别表示保留原程序值和将程序值替换为 JSON null。

```jsonl
{}
{"structuredOutput":null}
```

后置钩子只影响最终交付。真实结果可能已写入 Execution 或 Blob，临时进度也可能已向宿主展示。不得进入 Thread 的数据应由工具或适配器在回送进度和结果之前过滤。

### 调度与顺序

read、grep、glob 可并发。write、edit、shell、execute 默认串行。外部工具默认串行，只有宿主显式声明 executionMode 为 parallel 才允许并发。顶层批次含任何串行项时整批按声明顺序执行。纯只读批次同时最多占用 8 个槽位，完成一项即可按声明顺序补入下一项。脚本在一次运行至让出控制权前产生的调用组成一个子批次。串行项必须等待先前调用结束，后续调用同样不能越过尚未结束的串行项。等待子调用的父 execute 不占用子调用需要的执行槽。

| 顺序 | 用途 | 例子 |
|---|---|---|
| 声明顺序 | 分配身份、匹配重放记录、排列历史 | 先调用 A，再调用 B |
| 实际完成顺序 | 及时保存结果，通知观察者 | B 先完成，A 后完成 |
| 脚本交付顺序 | 决定 Promise 的可观察行为 | 先交付 B 并运行微任务，再交付 A |

顶层结果按 [RFC-0001](0001-thread.md) 的声明顺序投影。脚本交付不等待前序结果写入 History。若 B 先交付，Promise.race 可以先得到 B，Promise.all 仍按输入顺序返回数组。恢复必须重现已提交前缀的结果交付顺序。每次交付产生的微任务在下一次交付前处理完毕。

## 脚本契约

所有目标统一使用 QuickJS-ng。每个 execute 使用独立的 Runtime 与 Context。代码作为异步 JavaScript 函数体运行。只提供受控绑定，不开放原生文件、网络、进程、动态模块加载或宿主全局对象。

```js
const result = await tools.read({ path: "config.json" })
const data = JSON.parse(result.text)
return { model: data.model }
```

### Code Mode Store

同一 Thread 的 execute 可以通过三个同步全局函数共享小型 JSON 数据。脚本之间仍使用独立的 QuickJS-ng 实例。调用这些函数不产生 Effect 或子工具调用。

| 函数 | 行为 |
|---|---|
| `store(key, value)` | 写入值的 JSON 副本。同名覆盖，显式传入 undefined 删除，null 是有效值。返回 undefined |
| `load(key)` | 返回独立副本，键不存在时返回 undefined。修改副本不影响存储 |
| `keys()` | 按键的 UTF-8 字节序返回当前可见键名数组，空时返回空数组 |

每次 execute 以启动时已确认的值为基线。脚本内立即可见本次写入和删除。键按字符串精确匹配，不解释为路径。键最长 256 字节，单值最多 256 KiB，Thread 合计最多 1 MiB。按键的 UTF-8 字节和紧凑 JSON 值的 UTF-8 字节计量，覆盖时扣除旧值。函数、Promise、循环引用、内部图片句柄等非 JSON 数据不能保存。类型或容量错误抛出可捕获异常，失败的操作不改变当前值。

成功且键值变化时将新值写成不可变 JSON Blob，并将快照引用与父 execute 的真实结果放入[同一 Commit](0004-storage.md#code-mode-store)，确认后其他调用才可见。脚本失败、取消或被终止时丢弃本次变更，不回滚已完成的工具操作。恢复未结束的脚本时从原基线重建局部变更，不二次应用已提交的写入。

键名和值不自动进入模型上下文、摘要或公开事件。脚本可以在压缩后显式返回 keys()，也可以只输出选中的数据。例如以下两次独立调用共享一个检索位置。

```js
const page = await tools.glob({ pattern: "**/*.zig" })
store("zig.offset", page.nextOffset)
return page.paths.length
```

```js
const offset = load("zig.offset")
if (offset === undefined) return []
const page = await tools.glob({ pattern: "**/*.zig", offset })
store("zig.offset", page.nextOffset)
return page.paths
```

### 脚本输出

参考 [Pi Code Mode](https://github.com/earendil-works/pi/blob/295ba95efc37a1096fe9aea1f6ee518447968008/packages/coding-agent/docs/codemode.md)。脚本获得子工具最终交付的程序值。中间结果默认留在脚本内，上例只输出 model。每次 execute 最终交付一个 ToolResult。

| 接口 | 模型可见内容 |
|---|---|
| `text(value)` | 在调用时追加文本块。字符串原样保留，其他 JSON 值序列化。undefined 不追加，null 输出 JSON null |
| `image(value)` | 在当前位置追加一张图片，支持多次调用。可传入 read 或外部工具返回的图片资源、内联图片块或 Base64 图片 data URL。校验大小和格式，复用图片处理与 Blob 引用，不下载远程 URL |
| `return value` | 等价于最后一次 text(value) 后结束。未显式返回时不输出最后一个表达式 |
| `console.log(...args)` | 每次记录一行，参数以空格分隔。info、warn、error、debug 使用相同规则。非空日志在全部图文之后合并为一个模型可见的 `<console_output>` 区块 |

```js
text("Before")
image(await tools.read({ path: "before.png" }))
console.log("Loaded first image")
text("After")
image(await tools.read({ path: "after.png" }))
return { compared: 2 }
```

图文按显式调用顺序排列，日志保持自身调用顺序。日志可同时通过 ToolUpdate 供宿主实时展示。关闭进度不改变最终内容，恢复时不重复发布旧进度或累计同一份输出。日志和外部内容均按数据处理。

脚本抛出未捕获异常或返回不可序列化的值时，保留此前成功产生的图文和日志，随后给出受限错误诊断并标记 failed。已经完成的操作不回滚，不因输出失败重新执行脚本。

text、返回值和日志共享 2000 行、50 KiB 的默认文本预览预算。超限时保留首尾，按 UTF-8 边界截取并明确标记省略位置。截断只影响展示，不能把片段作为完整 JSON 交付。图片单独计量，保留顺序，不裁切编码数据。完整文本可按 [RFC-0004](0004-storage.md) 外置，保存成功时附路径。无文件能力、超过 64 MiB 或保存失败时明确说明，不能提供无效路径。

调用未获准、参数非法、程序值不可交付或执行失败且没有可用的结构化值时，拒绝对应 Promise。脚本可通过 try/catch 处理。失败但返回可用程序值的工具按 [ToolResult](#toolresult-与结果投影) 交付。无论异常是否被捕获，内部记录保留真实状态。子调用中断时先提交其结果及交付记录，再以携带 code 和 tool 的错误拒绝 Promise。脚本可捕获 interrupted 或 restart_limit。重放复用同一拒绝，不将部分输出、日志或空值作为成功的程序值。显式再次调用属于新的操作，可能重复先前的副作用。取消、资源强制终止和重放冲突由内核收尾，脚本不能捕获后绕过限制。

### 执行与让出

1. 每次 execute 创建独立的 QuickJS-ng Runtime 和 Context。工具绑定只创建请求和 Promise，不直接执行 I/O。宿主通过 [Thread.step](0001-thread.md) 送回结果，不能重入正在运行的 JS。
2. 持续运行 JavaScript 和就绪微任务，直到主 Promise 结束、需要等待工具，或被取消或资源限制终止。仅等待本地已解决的 Promise 不让出控制权。微任务耗尽且主 Promise 仍待决时，先处理就绪的工具结果。若没有待决调用或任何可推进的工作，报告脚本无法继续，禁止空转。
3. 在工具边界按调度规则处理待决调用。需要外部结果、钩子或相关提交回执时让出控制权，不轮询。每次只交付一项结果，再运行由它触发的微任务。脚本不请求定时唤醒，不记录微任务游标。
4. 禁止脱离父脚本的后台调用。主 Promise 返回或抛错后停止派发新操作，撤销未派发项，已派发项按取消与中断规则收尾。存在尚未结束的调用时给出诊断。收尾后释放 Runtime 和 Context，不保留跨调用解释器。

## 重放协议

采用 [Pi Durable 的确定性重放](https://github.com/earendil-works/pi/blob/295ba95efc37a1096fe9aea1f6ee518447968008/packages/durable/src/codemode/codemode.ts)。持久 Thread 在工具交付边界恢复未结束的 execute。父调用已有确认的真实结果时直接复用，后置转换和交付不再启动 QuickJS-ng。

父 execute 的 running 状态引用[临时执行日志](0004-storage.md#临时执行日志)的已提交前缀。保存脚本来源、确定性输入和已交付前缀，不能保存 JS 堆、原生指针或 Promise 句柄。每个子调用按父 CallId 和脚本内稳定序号定位，重放时核对名称、参数和绑定，复用原 CallId。内存模式遵循相同顺序。

| 采集时机 | 必需内容 |
|---|---|
| 首次启动脚本前 | 代码引用、引擎和执行契约版本、可见工具定义快照或其稳定引用、Store 初始 Blob 引用或空集合标记、初始时间、随机种子、预算 |
| 子调用准入和派发时 | 父 ID、序号、工具名与原定义引用、原始及实际参数摘要、钩子和操作身份 |
| 结果交给脚本前 | 调用 ID、成功或拒绝、完整脚本可见值或 Blob 引用、交付次序和该步时间 |
| 暂停及结束时 | 已交付进度、待决集合、累计消耗、已发布输出位置和父调用状态 |

每次运行到工具边界时遵循以下顺序。

1. **派发前**记录本轮产生的子调用和截至此处的累计声明数。确认后才允许派发，包括只读调用。同批声明可以合并提交。声明数与已派发数分开，排队项不能视为已执行。
2. **交付前**记录下一项 Promise 实际可见的值或拒绝、交付顺序和逻辑时间。即使是读取也须先确认后交付。已完成但尚未交付的结果留在结果槽中，不按声明顺序猜测 Promise 的顺序。
3. **交付后**运行就绪微任务并核对新产生的调用。累计声明数即使没有增加也要记录，可与下一项交付或父调用终态合并提交。若需等待，先确认本轮进度。确认后可释放等待中的 VM，收到回执时再重建。
4. **结束时**将真实结果和成功脚本的 Store 变更原子提交。父调用完成后，后续快照不再携带重放材料。大型值按 [0004](0004-storage.md) 引用 Blob，避免每次提交重复写入完整结果。

采用固定的参数编码规则计算摘要。对象键按约定排序，保留数组顺序，拒绝重复键、非有限数和不可表示值。原参数与最终参数分别记录。若改写父 execute 的代码，保存最终源码用于重建 VM，仍以原始调用匹配声明。Date.now 使用已记录的逻辑时间，Math.random 使用固定种子和可复现算法。不能用重启时的时钟或新种子替换。依赖的 Blob 在重放结束前不可回收。

恢复步骤如下。

1. 校验引擎、脚本契约和可用记录，重建独立运行时，从头运行代码。先匹配已记录的调用序号、工具身份和原始参数摘要。已提交的步骤直接注入保存值，不能再次访问工作区、调用外部服务或发布旧日志。
2. 按交付序列恢复 Promise，逐轮核对已确认的累计声明数，防止漏调或多调。若最后一项只有交付记录而尚无处理确认，向新 VM 注入该项并计算后续调用，确认后才能派发。对于并行批次，未完成的 A 不阻止恢复已交付的 B。已保存但尚未安排交付的结果只能安排一次。已确认的程序值或拒绝直接注入，不向宿主重新请求转换。未匹配完已记录前缀时禁止派发新副作用。
3. 对未决钩子核对请求身份和当前绑定。对已有执行意图的子调用逐项应用 [RFC-0004](0004-storage.md#哪些操作可以继续)。父 execute 可重放不代表子调用可以重跑。先交付已确认的成功或拒绝，再释放脚本后续产生的新动作。若 Thread 正在取消，只做收尾。
4. 调用身份、参数、交付顺序或结束位置不符时报告重放冲突。引擎不兼容、依赖缺失时停止并报告原因。禁止静默改用新工具或从头重新执行副作用。

## 资源边界

以下为首版默认上限，SDK 宿主可以收紧。普通用户配置不增加脚本资源参数。

| 资源 | 默认上限 |
|---|---|
| 单次 execute 的源码、JS 堆、JS 栈 | 分别为 64 KiB、64 MiB、512 KiB |
| 单次 execute 的子工具调用 | 128 次，含排队项。同步目录查询和 Store 操作不占调用次数 |
| 同一 Thread 同时执行的子工具 | 8 个。超出并发槽的调用排队，串行工具仍遵循声明顺序 |
| 总执行时间 | 默认无截止时间。宿主可独立限制整体耗时，子工具保留各自超时规则 |

计算预算在一次 execute 内累计。QuickJS-ng 中断回调检查同步计算，微任务之间也检查剩余预算与取消信号，覆盖无限 Promise 链。等待工具不消耗 JS 计算预算，恢复和让出不重置已用额度。预算耗尽时终止并收尾。微任务数量不作为固定分片或脚本终止条件。单线程宿主应将一次连续计算的最长阻塞时间纳入预算校准。

参数、结果解码、待决队列和桥接层内存均须有界。沿用[脚本输出](#脚本输出)和 [Code Mode Store](#code-mode-store) 的独立限制。大结果可按[存储契约](0004-storage.md) 转 Blob，读取和解码仍受限。恢复时匹配旧调用不重复扣减调用或输出额度，重放本身也要限制 CPU 和内存。

## 验收

| 场景 | 预期行为 |
|---|---|
| 只读 FileSystem，无 Shell | read、grep、glob 和发现可用，模型与脚本均无 write、edit、shell |
| 文件打开后改名，在原路径创建另一个文件 | 已打开的 FileReader 继续读取原对象，重新打开才读到新文件 |
| 底层多次短读、跨块 UTF-8、末尾与越界偏移 | 读满或遇到文件末尾，解码无损，越过末尾返回 0，偏移计算不回绕 |
| 空目录、大目录、重复使用名称缓冲区 | 空目录立即返回 null。稳定目录逐项枚举无遗漏，已复制的名称不随 next 改变 |
| 符号链接指向文件、目录或缺失目标 | stat 和目录项报告 symlink，打开时跟随链接，缺失目标返回 NotFound |
| 文件与目录读取中取消、发生错误或提前达到预算 | 每个已打开的 Reader 释放一次，错误和取消不被当作正常结束 |
| POSIX 宿主操作 Windows 目标，Windows 宿主操作 POSIX 目标 | 盘符、UNC、分隔符、相对路径和目录边界均按目标规则处理 |
| 路径含 `~`、`$HOME` 或符号链接后的 `..` | 仅按约定展开 home，不改写变量和实际目标。显式展开缺失的 home 报错 |
| 并发创建大小写别名，同时有普通 edit | 无法确定身份时扩大互斥范围，已有路径写入也受约束 |
| 两个 ExecutionEnv 使用同一文件系统的不同 cwd，经别名修改同一文件 | 按同一实际路径协调。相同路径但 FileSystem.id 不同的文件互不阻塞 |
| 新文件位于缺失的多级目录 | 以已存在的祖先解析目标，write 按需创建父目录，无需独立 mkdir |
| read 遇到超限单行后还有正文 | 报告省略行，下一页从后续行继续；超限行在末尾时无 nextOffset |
| grep、glob 提前达到字节上限 | 文件不变时按 nextOffset 翻页无遗漏或重复，末页无继续提示 |
| grep 返回超长匹配行且无后续结果 | 片段包含匹配位置，最多 512 字节且 UTF-8 完整，truncated 为 true，无 nextOffset |
| 直接和脚本 edit 以不同顺序替换两处相邻原文 | 相同结果，各自只写回一次 |
| UTF-8 BOM 与 CRLF 文件用 LF 匹配首段 | 保留 BOM，新增行使用 CRLF，未触及的末行不补换行 |
| 同一批次分别编辑混合换行文件中的 LF 行和 CRLF 行 | 各自沿用局部风格，未涉及的字节不变 |
| 两处候选仅换行风格不同，或 old 的缩进不符 | 前者报告歧义，后者报告未找到，均定位失败项且不写入 |
| 空数组、顶层 old/new、重复或重叠匹配、仅在替换后才能匹配 | 整批失败，原文件不变 |
| 仅通过 grep 获取唯一目标片段，执行 edit 前其他行被修改 | 无需先调用 read，替换成功且保留其他行的修改 |
| write 使用相同路径先后写入两次 | 首次创建，第二次完全替换 |
| 基线不变，同一非空命名空间增加工具、改变 Schema 或调整注册顺序 | codemode 字节不变，不追加 system 消息。下一次 execute 可搜索新定义，旧脚本重放仍见原目录 |
| 新增命名空间、修改其描述或移除最后一个可见工具 | 下一次对话请求仅替换变化的 codemode 区块，不暴露外部工具声明 |
| 禁用 execute 或构造摘要请求 | 不注入 codemode 区块 |
| 按完整名称查询，另有同名片段出现在其他描述中 | 精确命中排首位，一次返回路径、描述和签名，不产生工具调用 |
| 按命名空间分页后重放，宿主已增加新工具 | 原目录的顺序及分页结果不变，新工具在下次 execute 可见 |
| 两个 MCP 服务提供同一 URI，服务自身也有 read_resource 工具 | 按 server 路由，资源工具与服务工具互不覆盖，列表游标限定在原服务和方法内 |
| 两个命名空间注册同名工具 | 点号与动态属性访问到达各自绑定，钩子与重放记录完整名称 |
| 命名空间含连字符，工具原名含点 | 方括号按原名调用，不生成多级对象或扁平别名 |
| 外部名称缺少命名空间或与内置入口冲突 | 注册失败，不覆盖已有工具 |
| 外部工具省略 executionMode 和 replay | 仅脚本可调用，按 sequential 和 unsafe 处理 |
| 前置钩子的 action 分别为 skip 和 failed | 不执行工具，结果 status 均为 failed，诊断码区分跳过和钩子故障 |
| 顶层直接调用外部工具或脚本递归 execute | 拒绝，未触发外部执行 |
| 父 execute 已启动，子写入的前置钩子尚未返回，此时停用工具 | 迟到回执不能触发写入 |
| 两个钩子均关闭，或只启用其中一个 | 仅启用的阶段产生 Effect.hook。父 execute 与子调用按各自 Ticket 处理 |
| read 的 limit 为字符串，前置钩子修复为整数 | 先检查对象和资源上限，再调用钩子一次。按最终参数解码，沿用原 attempt |
| 参数不是对象、超过资源上限或入口不可用 | 基础检查失败，不请求钩子，不执行工具 |
| 前置钩子替换写入路径，新目录存在未见指令 | 按最终路径发现指令，本次写入不派发，下一次请求包含新要求 |
| 改参后仍有非法字段或尝试更换工具 | 拒绝执行，不重复请求钩子，不改变工具身份 |
| 仅替换 structuredOutput，或仅替换 output | 有声明的脚本值与模型内容独立变化。无声明的成功调用向脚本交付转换后文本 |
| 补丁省略 structuredOutput、显式置 null 或返回不合规值 | 依次保留原值、按可空契约交付 null、拒绝无效结果。保留真实状态和用量 |
| 后置转换失败或尝试修改 status、usage | 不泄露原始内容，不重跑工具，模型收到诊断或脚本收到拒绝 |
| 读取 A 后等待编辑 B 的前置钩子，重启期间 A 改变且 B 的目标片段消失 | 脚本复用原 A，编辑 B 匹配失败 |
| 参数相同的两次调用，第二次执行前重启 | 身份独立，第一次不重复执行 |
| 并行读取 B 已交付并提交，A 待决时重启 | race 的结果仍为 B，all 的数组仍按 A、B 排列 |
| 交付读取结果的提交成功后、脚本处理该值前崩溃 | 重建时注入已保存的值，即使文件已变也不重读，后续调用只派发一次 |
| 重放产生的调用数不同或绑定契约不兼容 | 停止重放，不派发新调用 |
| 父结果与 Store 已提交但未返回模型时重启 | 复用结果，无需创建 VM 或再次应用 Store 变更 |
| execute 重放时遇到已提交意图但无结果的 write | 不再写入，提交 interrupted 拒绝；脚本可捕获，再次重启复用同一拒绝 |
| 脚本捕获一次拒绝，随后正常返回 | 子项记录拒绝，父项只提交一次显式输出 |
| 图文交替、日志穿插并显式返回 | 图文和返回值依次出现，日志集中在末尾一次，关闭进度时结果相同 |
| 输出文本和图片后抛错 | 保留已有内容，附错误诊断，不重复执行已完成的工具 |
| 文本超限且完整文件保存失败 | 预览保留首尾，报告省略和保存失败，不提供路径 |
| 同一脚本覆盖、删除、保存 null 并修改读取副本 | keys() 顺序稳定，删除与 null 可区分，修改副本不改变值 |
| 超出容量后捕获错误，或脚本写入后未捕获异常 | 前者保留原值，后者丢弃整次脚本变更 |
| 脚本返回 null、undefined 或循环引用 | 分别得到 JSON null、无返回内容、输出错误 |
| 直接与脚本调用省略 timeout，模拟运行超过 10 分钟 | 无宿主限制时仍可运行和取消，未设置工具截止时间 |
| 指定 timeout，命令持续输出或提前关闭管道 | 到期后终止并回收进程，报告超时，不转后台 |
| argv 参数包含空格和通配符 | 原样交付目标程序，未启动解释器 |
| 覆盖、删除、设空和关闭继承 | 区分 null 和空字符串。关闭继承时不混入宿主覆盖和非交互默认值 |
| 远端超量输出，进度消费者阻塞 | 继续消费管道并保留尾部，只有目标文件完整可读时才返回完整路径 |
| 日志写满或后代持有输出管道 | 明确说明输出不完整，保留已知退出码，收尾有界 |
| 自然退出和取消竞争 | 已退出进程不被改报取消，只有一次最终回送 |
| 指定 cwd 后再省略 cwd | 后一次命令使用原工作目录，不继承前一次环境变更 |
| shell 已派发，结果提交前终止实例 | 返回 interrupted 和可能已执行的诊断，不重发命令，不合成退出码 |
| 同名工具契约不兼容、参数漂移或重放 Blob 缺失 | 停止并报告原因，无新副作用 |
| 脚本提前返回或等待永远无法完成的 Promise | 无后台遗留调用，无空转，给出诊断 |
| 计算预算充足时连续等待 2000 个已解决的 Promise | 同一次驱动完成，不产生 timer 或额外持久化游标 |
| 主 Promise 永远待决且没有子调用 | 返回无法推进的诊断，释放运行时 |
| 100 个独立 read 并行提交 | 同时执行不超过 8 个，其余排队，Promise.all 结果按输入顺序排列 |
| 长时间等待子调用后恢复 | 等待不消耗 JS 计算预算，已用额度不重置 |
| 无限循环、微任务持续增长、内存耗尽或日志过量 | 按对应预算中断或截断，释放资源，不重复输出 |
| shell 非零退出且返回合规结构化值 | 脚本可读取 exitCode，实际结果仍为 failed，诊断不混入输出 |
| 外部定义与内置工具重名 | 拒绝外部注册，原有入口不变 |
| 同一内置工具经直接调用与脚本调用 | 参数校验、调度和重放判断一致，返回类型与声明一致 |
| 并发工具声明 unsafe，恢复时改为 safe | 按 interrupted 收尾，不能因并发能力或单方策略变化而自动重放 |
| 默认值、必填可空值、越界整数和未知字段 | 内置 Zig 解码区分缺失和显式 null，拒绝越界与未知字段。生成的声明保持可选与可空语义 |
| Provider 简化了可见 Schema | 仍按内置 Zig 类型和业务约束检查，非法参数不派发 |
| 外部声明含组合约束、嵌套本地引用与递归分支 | 保留原声明，渲染可读的类型，递归部分回退到 unknown。远程引用不触发 I/O |
| 脚本传入字符串 "42" 和未声明字段，钩子修改其中一项 | 内核保留其余数据类型及字段，外部实现对最终参数作语义检查 |
| 外部工具已成功执行但宿主报告输出不可用 | 保留 completed，拒绝程序值交付并附 invalid_output，恢复不再次执行副作用 |
| 进度显示过文本，最终 output 为空 | 模型不收到临时文本，脚本不从进度推断返回值 |
| 进度中断后恢复已派发的外部调用 | 默认 unsafe 且无已提交结果时返回 interrupted，不依据进度判断成败 |
| 结果同时携带 Diff 和摘要 | UI 可显示 Diff，模型只看到摘要与必要诊断 |
