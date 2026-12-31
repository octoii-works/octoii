//! Public API of the portable Octoii kernel.
const ids = @import("ids.zig");

pub const ThreadId = ids.ThreadId;
pub const EntryId = ids.EntryId;
pub const CallId = ids.CallId;
pub const Ticket = ids.Ticket;
pub const IdSequence = ids.IdSequence;
pub const RequestId = ids.RequestId;

const message = @import("message.zig");
pub const Message = message.Message;
pub const Content = message.Content;
pub const AssistantContent = message.AssistantContent;
pub const ToolCall = message.ToolCall;
pub const ToolStatus = @import("tools.zig").ToolStatus;
pub const ToolDefinition = @import("tools.zig").ToolDefinition;
pub const ImageInput = @import("model.zig").ImageInput;
pub const ModelBinding = @import("model.zig").Binding;
pub const ModelRef = @import("model.zig").ModelRef;
pub const Usage = @import("model.zig").Usage;

test {
    _ = @import("model/tests.zig");
    _ = @import("codemode.zig");
    _ = @import("host/config.zig");
    if (@import("builtin").os.tag != .wasi) {
        _ = @import("mcp.zig");
        _ = @import("native/auth.zig");
        _ = NativeShell;
        _ = oauth;
    }
    _ = ids;
    _ = message;
    _ = thread;
    _ = embedding;
    _ = extensions.skills;
    _ = extensions.heuristics;
    _ = @import("tools.zig");
    _ = @import("storage.zig");
}

const thread = @import("thread.zig");
pub const embedding = @import("embedding.zig");
pub const Thread = thread.Thread;
pub const ConfigPatch = thread.ConfigPatch;
pub const ThreadConfig = @import("storage.zig").ThreadConfig;
pub const ThreadOptions = thread.Options;
pub const ThreadStatus = thread.ThreadStatus;
pub const Prompt = thread.Prompt;
pub const Input = thread.Input;
pub const Output = thread.Output;
pub const Event = @import("event.zig").Event;
pub const Effect = @import("effect.zig").Effect;
pub const Receipt = @import("event.zig").Receipt;
pub const InputError = @import("event.zig").InputError;
pub const ModelEvent = @import("model/stream.zig").ModelEvent;
pub const ModelRequest = @import("model/stream.zig").Request;
pub const Entry = @import("storage.zig").Entry;
pub const Position = @import("storage.zig").Position;
pub const TurnStatus = @import("storage.zig").TurnStatus;

pub const State = @import("storage.zig").State;
pub const AttachmentImport = @import("storage/outputs.zig").Import;
pub const AttachmentStream = @import("storage/outputs.zig").Stream;
pub const Attachment = @import("storage.zig").Attachment;
pub const Commit = @import("storage.zig").Commit;
pub const Load = @import("storage.zig").Load;
pub const Loaded = @import("storage.zig").Loaded;
pub const DiskStore = @import("native/store.zig").DiskStore;
pub const Store = @import("storage.zig").Store;
pub const CommitReceipt = @import("storage.zig").Receipt;
pub const CommitFailure = @import("storage.zig").Failure;
pub const Snapshot = @import("storage.zig").Snapshot;

pub const ExecutionEnv = @import("env.zig").ExecutionEnv;
pub const FileSystem = @import("env.zig").FileSystem;
pub const FileReader = @import("env.zig").FileReader;
pub const DirReader = @import("env.zig").DirReader;
pub const MemoryFS = @import("env/memory.zig").MemoryFS;
pub const NativeFS = @import("native/fs.zig").NativeFS;
pub const Shell = @import("env/shell.zig").Shell;
pub const Invocation = @import("tools.zig").Invocation;
pub const ToolResult = @import("tools.zig").ToolResult;
pub const executeTool = @import("tools.zig").execute;
pub const Hook = @import("tools.zig").Hook;
pub const Hooks = @import("tools.zig").Hooks;
pub const HookAction = @import("tools.zig").HookAction;
pub const ToolResultPatch = @import("tools.zig").ToolResultPatch;
pub const NativeShell = @import("native/shell.zig").NativeShell;
pub const Command = @import("env/shell.zig").Command;
pub const ExecOptions = @import("env/shell.zig").ExecOptions;
pub const ExecResult = @import("env/shell.zig").ExecResult;
pub const ToolProgress = @import("tools.zig").Progress;
pub const OutputCapture = @import("env/output.zig").Capture;

pub const FileInfo = @import("env.zig").Info;
pub const FileKind = @import("env.zig").Kind;
pub const DirEntry = @import("env.zig").DirEntry;
pub const PathStyle = @import("env.zig").PathStyle;
pub const EnvEntry = @import("env/shell.zig").EnvEntry;
pub const ShellProgress = @import("env/shell.zig").Progress;

pub const Provider = @import("model/provider.zig").Provider;
pub const ProviderDefinition = @import("model.zig").ProviderDefinition;
pub const ModelDefinition = @import("model.zig").ModelDefinition;
pub const Reasoning = @import("model.zig").Reasoning;
pub const ModelOptions = @import("model.zig").ModelOptions;
pub const ModelError = @import("model.zig").ModelError;
pub const RetryPolicy = @import("model.zig").RetryPolicy;
pub const Protocol = @import("model.zig").Protocol;
pub const Pricing = @import("model.zig").Pricing;
pub const ModelResponse = @import("model/stream.zig").Finished;
pub const ModelFragment = @import("model/provider.zig").Fragment;
pub const TextObserver = @import("model/provider.zig").Observer;
pub const HttpProvider = @import("native/http.zig").HttpProvider;
pub const Credentials = @import("native/http.zig").Credentials;
pub const SSEDecoder = @import("model/sse.zig").Decoder;
pub const encodeRequest = @import("model/provider.zig").encode;
pub const decodeResponse = @import("model/provider.zig").decode;

pub const UsageTotals = @import("model.zig").UsageTotals;
pub const ImageResolver = @import("model/images.zig").Resolver;
pub const encodeRequestWithImages = @import("model/provider.zig").encodeWithImages;
pub const provider_presets = @import("model.zig").presets;

const discovery = @import("env/discovery.zig");
pub const DiscoverRequest = discovery.Request;
pub const Discovery = discovery.Discovery;
pub const Materials = discovery.Materials;
pub const Instruction = discovery.Instruction;
pub const Skill = discovery.Skill;
pub const discover = discovery.discover;
pub const extensions = struct {
    pub const skills = @import("extensions/skills.zig");
    pub const heuristics = @import("extensions/heuristics.zig");
};

pub const ContextBudget = @import("context.zig").Budget;
pub const Location = @import("storage.zig").Location;
pub const native_driver = @import("native/driver.zig");
pub const McpElicitation = @import("mcp/elicitation.zig");
pub const McpClient = @import("mcp.zig").Client;
pub const NativeDriver = native_driver.Driver;
pub const oauth = @import("native/oauth.zig");
pub const CredentialRefresh = @import("native/auth.zig").Refresh;
pub const CredentialStore = @import("native/auth.zig").Store;
pub const native_config = @import("host/config.zig");
pub const decodeState = @import("storage.zig").codec.decodeState;
