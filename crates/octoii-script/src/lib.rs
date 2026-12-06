//! Scripts: JavaScript run on QuickJS, each on an engine of its own, as the body of an async function, with the host's
//! functions under a global object it names, a call of one a promise the host settles. A script is stepped until it
//! waits on the calls it made, returns, throws or spends its steps, each step at the time its host gives; bounded by
//! steps and memory; its clock and its random numbers the host's. Given the same times, seed, search binding and
//! settlements, a script runs alike, as a host that replays it needs. A script stays on the thread it was started on.

#[cfg(unix)]
pub mod config;
mod engine;
mod typescript;

use std::collections::BTreeMap;
use std::ffi::{c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::rc::Rc;

/// What a script may spend: the bytes of its memory, and its steps — the engine's interrupt ticks and searches,
/// counted so a script stops at the same point every time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub memory_max: usize,
    pub steps_max: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_max: 64 << 20,
            steps_max: 1_000_000,
        }
    }
}

/// A synchronous search of data fixed for the script and its replays.
pub trait Search: std::fmt::Debug {
    /// Returns up to `limit` matches as a serialized JSON array, without side effects.
    fn search(&self, query: &str, limit: usize) -> String;
}

/// Format selected by the host before the invocation starts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    #[default]
    JavaScript,
    TypeScript,
}

/// How the entry point exports a result. An ES module uses its default export.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum EntryPoint {
    #[default]
    AsyncBody,
    Module,
}

/// Pinned ES modules keyed by the BLAKE3 digest of their original bytes.
#[derive(Debug, Default)]
pub struct ModuleCatalog {
    sources: BTreeMap<String, String>,
    relative: bool,
}

impl ModuleCatalog {
    pub fn insert(&mut self, source: &str, format: SourceFormat) -> Result<String, Thrown> {
        let specifier = format!("blake3:{}", blake3::hash(source.as_bytes()));
        let std::collections::btree_map::Entry::Vacant(entry) =
            self.sources.entry(specifier.clone())
        else {
            return Err(Thrown {
                name: "ModuleError".into(),
                message: "duplicate script module identity".into(),
                stack: String::new(),
                tool_error: None,
            });
        };
        entry.insert(prepare(source, format, EntryPoint::Module, &specifier)?);
        Ok(specifier)
    }
}

#[derive(Debug, Default)]
pub struct RunOptions<'a> {
    pub format: SourceFormat,
    pub entry: EntryPoint,
    pub modules: Option<Rc<ModuleCatalog>>,
    pub state: Option<&'a str>,
    pub call_base: u32,
}

/// What a script is given: the global object the host's functions are under, by its name, as Math holds its own, and
/// the functions, each `group.name` under it; what it may spend; the seed of its random numbers; optionally `search`.
#[derive(Debug, Clone, Copy)]
pub struct Host<'a> {
    pub namespace: &'a str,
    pub functions: &'a [&'a str],
    pub limits: Limits,
    pub seed: u64,
    /// Installs synchronous `search(query, limit?)`. The query holds up to 1024 UTF-8 bytes and may be empty to
    /// list matches. The limit defaults to 5 and clamps finite integers to 1 through 20.
    pub search: Option<&'a dyn Search>,
}

/// A call a script made: its id, which settles it; the function, `group.name` under the namespace; its argument, as
/// JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub id: u32,
    pub function: String,
    pub arguments: String,
}

/// What a script threw: an error's name, message and stack, the stack's places in `script.js` as the script's own
/// lines and columns; any other value its JSON as the message, named `Thrown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thrown {
    pub name: String,
    pub message: String,
    pub stack: String,
    pub tool_error: Option<String>,
}

/// Where a step left a script: waiting on calls, returned optional JSON, threw, or ran past its steps.
/// An undefined return produces no value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Waiting(Vec<Call>),
    Returned(Option<String>),
    Threw(Thrown),
    OutOfSteps,
    Continued(String),
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressEvent {
    pub id: u32,
    pub json: String,
}

/// The call a settlement names is none the script waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no-such-call")]
pub struct NoSuchCall;

/// One host outcome in a deterministic settlement batch.
#[derive(Debug, Clone, Copy)]
pub struct Settlement<'a> {
    pub id: u32,
    pub outcome: SettlementOutcome<'a>,
}

#[derive(Debug, Clone, Copy)]
pub enum SettlementOutcome<'a> {
    Fulfilled(&'a str),
    Rejected(&'a str),
    RejectedDetails(&'a str),
}

/// A script on an engine of its own.
#[derive(Debug)]
pub struct Script<'a> {
    engine: Option<NonNull<engine::Engine>>,
    // The engine keeps a pointer to this allocation while it is live.
    _search: Option<Box<SearchBinding<'a>>>,
    _modules: Option<Rc<ModuleCatalog>>,
}

#[derive(Debug)]
enum SearchBinding<'a> {
    Borrowed(&'a dyn Search),
    Owned(Rc<dyn Search>),
}

impl Script<'static> {
    /// Starts a VM that can live between independent host dispatches.
    #[must_use]
    pub fn start_resident(
        source: &str,
        host: &Host<'_>,
        search: Rc<dyn Search>,
        options: RunOptions<'_>,
        time_ms: i64,
    ) -> (Self, Progress) {
        Self::start_with(
            source,
            host,
            Some(SearchBinding::Owned(search)),
            options,
            time_ms,
        )
    }
}

impl<'a> Script<'a> {
    /// Starts `source`, JavaScript, as `host` says, its clock telling `time_ms` — milliseconds since 1970 — and runs it
    /// to where its first step leaves it.
    ///
    /// Initialization that exceeds the memory budget returns a thrown memory error.
    #[must_use]
    pub fn start(source: &str, host: &Host<'a>, time_ms: i64) -> (Self, Progress) {
        Self::start_configured(source, host, RunOptions::default(), time_ms)
    }

    #[must_use]
    pub fn start_configured(
        source: &str,
        host: &Host<'a>,
        options: RunOptions<'_>,
        time_ms: i64,
    ) -> (Self, Progress) {
        Self::start_with(
            source,
            host,
            host.search.map(SearchBinding::Borrowed),
            options,
            time_ms,
        )
    }

    fn start_with(
        source: &str,
        host: &Host<'_>,
        search: Option<SearchBinding<'a>>,
        options: RunOptions<'_>,
        time_ms: i64,
    ) -> (Self, Progress) {
        let empty = Self {
            engine: None,
            _search: None,
            _modules: None,
        };
        if host.limits.memory_max == 0 {
            return (empty, out_of_memory());
        }
        let relative = options
            .modules
            .as_ref()
            .is_some_and(|modules| modules.relative);
        let filename = if relative {
            c"scripts/init.ts"
        } else {
            c"script.js"
        };
        let source = match prepare(
            source,
            options.format,
            options.entry,
            filename.to_str().expect("ASCII entry name"),
        ) {
            Ok(source) => source,
            Err(error) => return (empty, Progress::Threw(error)),
        };
        let functions: Vec<engine::Name> = host
            .functions
            .iter()
            .map(|function| engine::Name::of(function))
            .collect();
        let search = search.map(Box::new);
        let binding = search
            .as_deref()
            .map_or(ptr::null(), |binding| ptr::from_ref(binding).cast());
        let module_binding = options
            .modules
            .as_ref()
            .map_or(ptr::null(), |modules| Rc::as_ptr(modules).cast());
        const HOST_TOOLS: &str = concat!(include_str!("host.js"), "\0");
        // SAFETY: the names are copied during this call. The module and search bindings outlive the engine.
        let made = unsafe {
            engine::engine_new(
                engine::Name::of(host.namespace),
                functions.as_ptr(),
                functions.len(),
                host.limits.memory_max,
                host.limits.steps_max,
                host.seed,
                search_host,
                binding,
                load_module,
                module_binding,
                relative.then_some(normalize_module),
                engine::Name::of(&HOST_TOOLS[..HOST_TOOLS.len() - 1]),
            )
        };
        let mut script = Self {
            engine: NonNull::new(made),
            _search: search,
            _modules: options.modules,
        };
        let Some(engine) = script.engine else {
            return (script, out_of_memory());
        };
        // SAFETY: the engine is the script's, and the source outlives the call.
        let status = unsafe {
            engine::engine_run(
                engine.as_ptr(),
                engine::Name::of(&source),
                options.entry == EntryPoint::Module,
                filename.as_ptr(),
                engine::Name::of(options.state.unwrap_or_default()),
                time_ms,
                options.call_base,
            )
        };
        let step = script.progress_of(status);
        (script, step)
    }

    /// Runs it on, its clock telling `time_ms`, until it waits on calls, returns, throws or spends its steps. A script
    /// that came to an end stays as it ended.
    pub fn resume(&mut self, time_ms: i64) -> Progress {
        let Some(engine) = self.engine else {
            return out_of_memory();
        };
        // SAFETY: the engine is the script's.
        let status = unsafe { engine::engine_step(engine.as_ptr(), time_ms) };
        self.progress_of(status)
    }

    /// Stops the VM and aborts every unsettled child call.
    pub fn abort(&mut self) {
        if let Some(engine) = self.engine {
            // SAFETY: this script owns the engine.
            unsafe { engine::engine_abort(engine.as_ptr()) };
        }
    }

    /// Drains the progress emitted since the previous acknowledgement.
    pub fn progress_events(&mut self) -> Vec<ProgressEvent> {
        let mut events = Vec::new();
        if let Some(engine) = self.engine {
            // SAFETY: the callback receives a pointer to the live buffer only for this call.
            unsafe {
                engine::engine_progress(engine.as_ptr(), push_progress, (&raw mut events).cast())
            };
        }
        events
    }

    /// Drains the IDs of reported child calls that the VM subsequently aborted.
    pub fn cancelled_calls(&mut self) -> Vec<u32> {
        let mut ids = Vec::new();
        if let Some(engine) = self.engine {
            // SAFETY: the callback receives a pointer to the live buffer only for this call.
            unsafe { engine::engine_cancelled(engine.as_ptr(), push_id, (&raw mut ids).cast()) };
        }
        ids
    }

    #[must_use]
    pub fn call_cursor(&self) -> u32 {
        // SAFETY: the engine is the script's.
        self.engine.map_or(0, |engine| unsafe {
            engine::engine_call_cursor(engine.as_ptr())
        })
    }

    /// The source position of a pending host call.
    #[must_use]
    pub fn call_location(&self, id: u32) -> Option<(u32, u32)> {
        let engine = self.engine?;
        let mut line = 0;
        let mut col = 0;
        // SAFETY: the engine and output slots are live for this call.
        unsafe { engine::engine_call_location(engine.as_ptr(), id, &raw mut line, &raw mut col) }
            .then_some((line, col))
    }

    #[cfg(unix)]
    fn call_source(&self, id: u32) -> Option<String> {
        let engine = self.engine?;
        let mut source = Vec::new();
        // SAFETY: the engine and destination outlive the callback.
        unsafe {
            engine::engine_call_source(engine.as_ptr(), id, push_text, (&raw mut source).cast())
        };
        source.pop()
    }

    /// Settles call `id`: with the JSON `Ok` holds, or rejected with an Error whose message `Err` holds. JSON that does
    /// not parse rejects it with what parsing threw.
    ///
    /// # Errors
    /// `NoSuchCall` where the script waits on no call of that id.
    fn resolve(&mut self, id: u32, outcome: SettlementOutcome<'_>) -> Result<(), NoSuchCall> {
        let Some(engine) = self.engine else {
            return Err(NoSuchCall);
        };
        let (status, text) = match outcome {
            SettlementOutcome::Fulfilled(json) => (engine::SettlementStatus::Fulfilled, json),
            SettlementOutcome::Rejected(message) => (engine::SettlementStatus::Rejected, message),
            SettlementOutcome::RejectedDetails(details) => {
                (engine::SettlementStatus::Details, details)
            }
        };
        // SAFETY: the engine is the script's, and the text outlives the call, which copies it.
        let settled = unsafe {
            engine::engine_settle(
                engine.as_ptr(),
                id,
                status,
                text.as_ptr().cast::<c_char>(),
                text.len(),
            )
        };
        if settled == 0 {
            Ok(())
        } else {
            Err(NoSuchCall)
        }
    }

    /// Settle a batch atomically at the host's clock, then drain ready jobs.
    pub fn settle(
        &mut self,
        settlements: &[Settlement<'_>],
        time_ms: i64,
    ) -> Result<Progress, NoSuchCall> {
        let mut seen = std::collections::BTreeSet::new();
        for settlement in settlements {
            let Some(engine) = self.engine else {
                return Err(NoSuchCall);
            };
            // SAFETY: this only inspects the live engine's pending-call list.
            if !seen.insert(settlement.id)
                || unsafe { engine::engine_has_call(engine.as_ptr(), settlement.id) } == 0
            {
                return Err(NoSuchCall);
            }
        }
        for settlement in settlements {
            self.resolve(settlement.id, settlement.outcome)?;
        }
        Ok(self.resume(time_ms))
    }

    /// The lines it wrote to its console since they were last taken.
    pub fn output(&mut self) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let Some(engine) = self.engine else {
            return lines;
        };
        // SAFETY: the engine is the script's; `push_text` is handed `lines`, which outlives the call.
        unsafe {
            engine::engine_output(
                engine.as_ptr(),
                push_text,
                (&raw mut lines).cast::<c_void>(),
            )
        };
        lines
    }

    /// Image blocks explicitly emitted by the script, as JSON snapshots.
    pub fn images(&mut self) -> Vec<String> {
        let mut images = Vec::new();
        let Some(engine) = self.engine else {
            return images;
        };
        // SAFETY: the engine is live and the callback receives the vector for this call only.
        unsafe {
            engine::engine_images(
                engine.as_ptr(),
                push_text,
                (&raw mut images).cast::<c_void>(),
            )
        };
        images
    }

    /// The steps it spent.
    #[must_use]
    pub fn steps(&self) -> u64 {
        // SAFETY: the engine is the script's.
        self.engine
            .map_or(0, |engine| unsafe { engine::engine_steps(engine.as_ptr()) })
    }

    fn progress_of(&mut self, status: i32) -> Progress {
        let Some(engine) = self.engine else {
            return out_of_memory();
        };
        let engine = engine.as_ptr();
        match status {
            engine::WAITING => {
                let mut calls: Vec<Call> = Vec::new();
                // SAFETY: the engine is the script's; `push_call` is handed `calls`, which outlives the call.
                unsafe {
                    engine::engine_calls(engine, push_call, (&raw mut calls).cast::<c_void>())
                };
                Progress::Waiting(calls)
            }
            engine::RETURNED => {
                let mut returned: Vec<String> = Vec::new();
                // SAFETY: as above.
                unsafe {
                    engine::engine_returned(engine, push_text, (&raw mut returned).cast::<c_void>())
                };
                Progress::Returned(returned.pop())
            }
            engine::THREW => {
                let mut thrown = None;
                let mut details = Vec::<String>::new();
                // SAFETY: as above.
                unsafe {
                    engine::engine_thrown(engine, keep_thrown, (&raw mut thrown).cast::<c_void>());
                    engine::engine_thrown_details(engine, push_text, (&raw mut details).cast());
                };
                let mut thrown = thrown.unwrap_or_else(|| Thrown {
                    name: String::new(),
                    message: String::new(),
                    stack: String::new(),
                    tool_error: None,
                });
                thrown.tool_error = details.pop();
                Progress::Threw(thrown)
            }
            engine::CONTINUED => {
                let mut states: Vec<String> = Vec::new();
                // SAFETY: as above.
                unsafe { engine::engine_continued(engine, push_text, (&raw mut states).cast()) };
                Progress::Continued(states.pop().expect("the sealed generation has state"))
            }
            engine::ABORTED => Progress::Aborted,
            _ => Progress::OutOfSteps,
        }
    }
}

fn prepare(
    source: &str,
    format: SourceFormat,
    entry: EntryPoint,
    filename: &str,
) -> Result<String, Thrown> {
    match format {
        SourceFormat::JavaScript => Ok(source.to_owned()),
        SourceFormat::TypeScript => typescript::strip(source, entry, filename),
    }
}

impl Drop for Script<'_> {
    fn drop(&mut self) {
        // SAFETY: the engine is the script's, and freed once, here.
        if let Some(engine) = self.engine {
            unsafe { engine::engine_free(engine.as_ptr()) };
        }
    }
}

fn out_of_memory() -> Progress {
    Progress::Threw(Thrown {
        name: "OutOfMemory".into(),
        message: "script runtime exceeds its memory budget".into(),
        stack: String::new(),
        tool_error: None,
    })
}

unsafe extern "C" fn search_host(
    binding: *const c_void,
    query: *const c_char,
    query_len: usize,
    limit: usize,
    receive: engine::TextFn,
    to: *mut c_void,
) -> engine::SearchStatus {
    // SAFETY: the script holds the binding until the engine is freed, and the engine holds the query for this call.
    let search = match unsafe { &*binding.cast::<SearchBinding<'_>>() } {
        SearchBinding::Borrowed(search) => *search,
        SearchBinding::Owned(search) => search.as_ref(),
    };
    // SAFETY: QuickJS gave the engine a non-null string of this length, which it has yet to free.
    let bytes = unsafe { std::slice::from_raw_parts(query.cast::<u8>(), query_len) };
    let Ok(query) = std::str::from_utf8(bytes) else {
        return engine::SearchStatus::InvalidQuery;
    };
    match catch_unwind(AssertUnwindSafe(|| search.search(query, limit))) {
        Ok(json) => {
            // SAFETY: the engine copies the result during this call.
            unsafe { receive(to, json.as_ptr().cast::<c_char>(), json.len()) };
            engine::SearchStatus::Ok
        }
        Err(payload) => {
            // A panic payload can itself panic on drop. Neither panic can unwind into the engine.
            std::mem::forget(payload);
            engine::SearchStatus::Failed
        }
    }
}

unsafe extern "C" fn load_module(
    binding: *const c_void,
    name: *const c_char,
    len: usize,
    receive: engine::TextFn,
    to: *mut c_void,
) -> bool {
    // SAFETY: the VM holds the catalog for this callback and names are read only for the call.
    let catalog = unsafe { &*binding.cast::<ModuleCatalog>() };
    let Ok(name) = str::from_utf8(unsafe { std::slice::from_raw_parts(name.cast::<u8>(), len) })
    else {
        return false;
    };
    let Some(source) = catalog.sources.get(name) else {
        return false;
    };
    // SAFETY: the engine copies module bytes during the callback.
    unsafe { receive(to, source.as_ptr().cast(), source.len()) };
    true
}

unsafe extern "C" fn normalize_module(
    base: engine::Name,
    name: engine::Name,
    receive: engine::TextFn,
    to: *mut c_void,
) -> bool {
    // SAFETY: the host owns both C strings for this call.
    let (Some(base), Some(name)) = (unsafe { base.as_str() }, unsafe { name.as_str() }) else {
        return false;
    };
    if !(name.starts_with("./") || name.starts_with("../")) || name.len() > 240 {
        return false;
    }
    let Some(base) = base.strip_prefix("scripts/") else {
        return false;
    };
    let base = base.rsplit_once('/').map_or("", |(parent, _)| parent);
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in name.split('/') {
        match part {
            "." => {}
            ".." if parts.pop().is_some() => {}
            part if valid_module_component(part) => parts.push(part),
            _ => return false,
        }
    }
    let Some(file) = parts.last() else {
        return false;
    };
    if !file.ends_with(".ts") || file.ends_with(".d.ts") {
        return false;
    }
    let normalized = format!("scripts/{}", parts.join("/"));
    if normalized.len() >= 256 {
        return false;
    }
    // SAFETY: the engine copies these bytes during the callback.
    unsafe { receive(to, normalized.as_ptr().cast(), normalized.len()) };
    true
}

fn valid_module_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// The text of `len` bytes at `bytes`, as UTF-8, what is not read as U+FFFD.
///
/// # Safety
/// `bytes` points to `len` bytes, or `len` is 0.
unsafe fn text(bytes: *const c_char, len: usize) -> String {
    if len == 0 {
        return String::new();
    }
    // SAFETY: as the caller says.
    String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), len) })
        .into_owned()
}

unsafe extern "C" fn push_text(to: *mut c_void, bytes: *const c_char, len: usize) {
    // SAFETY: the engine hands back what it was given, a `Vec<String>`, and bytes of `len`.
    unsafe { (*to.cast::<Vec<String>>()).push(text(bytes, len)) };
}

unsafe extern "C" fn push_progress(to: *mut c_void, id: u32, bytes: *const c_char, len: usize) {
    // SAFETY: the engine returns the live event buffer and valid text of the supplied length.
    unsafe {
        (*to.cast::<Vec<ProgressEvent>>()).push(ProgressEvent {
            id,
            json: text(bytes, len),
        })
    };
}

unsafe extern "C" fn push_id(to: *mut c_void, id: u32) {
    // SAFETY: the engine returns the buffer for this callback only.
    unsafe { (*to.cast::<Vec<u32>>()).push(id) };
}

unsafe extern "C" fn push_call(
    to: *mut c_void,
    id: u32,
    function: *const c_char,
    function_len: usize,
    arguments: *const c_char,
    arguments_len: usize,
) {
    // SAFETY: the engine hands back what it was given, a `Vec<Call>`, and texts of their lengths.
    unsafe {
        (*to.cast::<Vec<Call>>()).push(Call {
            id,
            function: text(function, function_len),
            arguments: text(arguments, arguments_len),
        });
    }
}

unsafe extern "C" fn keep_thrown(
    to: *mut c_void,
    name: *const c_char,
    name_len: usize,
    message: *const c_char,
    message_len: usize,
    stack: *const c_char,
    stack_len: usize,
) {
    // SAFETY: the engine hands back what it was given, an `Option<Thrown>`, and texts of their lengths.
    unsafe {
        *to.cast::<Option<Thrown>>() = Some(Thrown {
            name: text(name, name_len),
            message: text(message, message_len),
            stack: text(stack, stack_len),
            tool_error: None,
        });
    }
}

#[cfg(test)]
mod tests {
    //! Scripts on their engines: calls made and settled, values returned, errors thrown, steps spent, and a clock and
    //! random numbers that are the host's, so a replay runs alike.

    use super::{
        Call, Host, Limits, NoSuchCall, Progress, Script, Search, Settlement, SettlementOutcome,
        Thrown,
    };

    /// The time a test's scripts start at: 2026-11-05, 00:00 UTC.
    const TIME: i64 = 1_793_836_800_000;

    fn host<'a>(functions: &'a [&'a str], limits: Limits) -> Host<'a> {
        Host {
            namespace: "host",
            functions,
            limits,
            seed: 1,
            search: None,
        }
    }

    fn started<'a>(source: &str, functions: &'a [&'a str]) -> (Script<'a>, Progress) {
        Script::start(source, &host(functions, Limits::default()), TIME)
    }

    fn call(id: u32, function: &str, arguments: &str) -> Call {
        Call {
            id,
            function: function.into(),
            arguments: arguments.into(),
        }
    }

    fn thrown(step: Progress) -> Thrown {
        match step {
            Progress::Threw(thrown) => thrown,
            other => panic!("it did not throw: {other:?}"),
        }
    }

    /// What `source` comes to, run with no functions.
    fn ran(source: &str) -> Progress {
        started(source, &[]).1
    }

    #[derive(Debug)]
    struct Catalog<'a>(&'a str);

    impl Search for Catalog<'_> {
        fn search(&self, query: &str, limit: usize) -> String {
            format!(
                r#"[{{"tool":"{}","bytes":{},"limit":{limit}}}]"#,
                self.0,
                query.len()
            )
        }
    }

    #[test]
    fn searches_are_synchronous_before_and_after_a_settlement() {
        assert_eq!(
            ran("return typeof search;"),
            Progress::Returned(Some(r#""undefined""#.into()))
        );
        let tool = String::from("t.get");
        let catalog = Catalog(&tool);
        let source = r"
JSON.parse = () => { throw new Error('script replaced JSON.parse'); };
const [first] = search('🦑');
const limit = await host.t.get(first);
return search('', limit);";
        let replay = || {
            let mut script = {
                let host = Host {
                    search: Some(&catalog),
                    ..host(&["t.get"], Limits::default())
                };
                let (script, step) = Script::start(source, &host, TIME);
                assert_eq!(
                    step,
                    Progress::Waiting(vec![call(
                        1,
                        "t.get",
                        r#"{"tool":"t.get","bytes":4,"limit":5}"#
                    )])
                );
                script
            };
            script
                .resolve(1, SettlementOutcome::Fulfilled("20"))
                .expect("waits on it");
            let step = script.resume(TIME + 5);
            assert_eq!(
                step,
                Progress::Returned(Some(r#"[{"tool":"t.get","bytes":0,"limit":20}]"#.into()))
            );
            (step, script.steps())
        };
        assert_eq!(replay(), replay());
    }

    #[test]
    fn search_requires_primitive_arguments_within_its_bounds() {
        let catalog = Catalog("t.get");
        let host = Host {
            search: Some(&catalog),
            ..host(&[], Limits::default())
        };
        let run = |source| Script::start(source, &host, TIME).1;
        assert_eq!(
            run("return search('é'.repeat(512), undefined)[0].bytes;"),
            Progress::Returned(Some("1024".into()))
        );
        for source in [
            "search()",
            "search(new String('x'))",
            r"search('\uD800')",
            "search('', '1')",
            "search('', null)",
        ] {
            assert_eq!(thrown(run(source)).name, "TypeError", "{source}");
        }
        assert_eq!(
            run("return [search('',0)[0].limit,search('',200)[0].limit];"),
            Progress::Returned(Some("[1,20]".into()))
        );
        for source in [
            "search('é'.repeat(513))",
            "search('x'.repeat(1025))",
            "search('', NaN)",
            "search('', Infinity)",
            "search('', 1.5)",
        ] {
            let error = thrown(run(source));
            assert_eq!(error.name, "RangeError", "{source}");
            assert!(error.stack.contains("script.js:1:1"), "{}", error.stack);
        }
    }

    #[test]
    fn searches_spend_steps() {
        let catalog = Catalog("t.get");
        let host = Host {
            search: Some(&catalog),
            ..host(
                &[],
                Limits {
                    steps_max: 5,
                    ..Limits::default()
                },
            )
        };
        assert_eq!(
            Script::start(
                "try { for (let i = 0; i < 10; i++) search(''); } catch { return 'caught'; }",
                &host,
                TIME
            )
            .1,
            Progress::OutOfSteps
        );
    }

    #[test]
    fn search_results_are_parsed_as_arrays_within_the_memory_limit() {
        #[derive(Debug)]
        struct Response(String);

        impl Search for Response {
            fn search(&self, _: &str, _: usize) -> String {
                self.0.clone()
            }
        }

        let run = |json| {
            let response = Response(json);
            let host = Host {
                search: Some(&response),
                ..host(
                    &[],
                    Limits {
                        memory_max: 4 << 20,
                        ..Limits::default()
                    },
                )
            };
            thrown(Script::start("return search('');", &host, TIME).1)
        };
        assert_eq!(run("[".into()).name, "SyntaxError");
        assert_eq!(run("{}".into()).name, "TypeError");
        assert_eq!(
            run(format!(r#"["{}"]"#, "x".repeat(4 << 20))).message,
            "out of memory"
        );
    }

    #[test]
    fn a_script_calls_its_hosts_functions_awaits_them_logs_and_returns_a_value() {
        let source = r#"
const page = await host.coding.read({ path: "a.md" });
const [x, y] = await Promise.all([host.math.add({ a: 1, b: 2 }), host.math.add({ a: 3, b: 4 })]);
console.log("read", page.lines, { x });
return { first: page.lines[0], sum: x + y };"#;
        let (mut script, step) = started(source, &["coding.read", "math.add"]);
        assert_eq!(
            step,
            Progress::Waiting(vec![call(1, "coding.read", r#"{"path":"a.md"}"#)])
        );
        script
            .resolve(1, SettlementOutcome::Fulfilled(r##"{"lines":["# A"]}"##))
            .expect("waits on it");
        assert_eq!(
            script.resume(TIME),
            Progress::Waiting(vec![
                call(2, "math.add", r#"{"a":1,"b":2}"#),
                call(3, "math.add", r#"{"a":3,"b":4}"#)
            ])
        );
        script
            .resolve(3, SettlementOutcome::Fulfilled("7"))
            .expect("waits on it");
        // A step with a call still unsettled waits on, telling no call it told before.
        assert_eq!(script.resume(TIME), Progress::Waiting(vec![]));
        script
            .resolve(2, SettlementOutcome::Fulfilled("3"))
            .expect("waits on it");
        assert_eq!(
            script.resume(TIME),
            Progress::Returned(Some(r##"{"first":"# A","sum":10}"##.into()))
        );
        assert_eq!(script.output(), [r##"read ["# A"] {"x":3}"##]);
        assert_eq!(script.output(), Vec::<String>::new());
        assert_eq!(
            script.resolve(2, SettlementOutcome::Fulfilled("3")),
            Err(NoSuchCall)
        );
        // A script that came to an end stays as it ended.
        assert_eq!(
            script.resume(TIME),
            Progress::Returned(Some(r##"{"first":"# A","sum":10}"##.into()))
        );
    }

    #[test]
    fn a_rejected_call_is_thrown_into_the_script_and_json_that_does_not_parse_rejects_it_too() {
        let (mut caught, _) = started(
            "try { await host.t.fail({}); } catch (e) { return 'caught ' + e.message; }",
            &["t.fail"],
        );
        caught
            .resolve(1, SettlementOutcome::Rejected("no such file"))
            .expect("waits on it");
        assert_eq!(
            caught.resume(TIME),
            Progress::Returned(Some(r#""caught no such file""#.into()))
        );
        let (mut garbled, _) = started(
            "try { await host.t.get(); } catch (e) { return e.name; }",
            &["t.get"],
        );
        garbled
            .resolve(1, SettlementOutcome::Fulfilled("{not json"))
            .expect("waits on it");
        assert_eq!(
            garbled.resume(TIME),
            Progress::Returned(Some(r#""SyntaxError""#.into()))
        );
        // A call with no argument, or one JSON cannot hold, is made with null.
        assert_eq!(
            started("await host.t.get(() => 1);", &["t.get"]).1,
            Progress::Waiting(vec![call(1, "t.get", "null")])
        );
    }

    #[test]
    fn a_script_throws_its_errors_and_its_steps_bound_it() {
        let error = thrown(ran("throw new TypeError('bad');"));
        assert_eq!(
            (error.name.as_str(), error.message.as_str()),
            ("TypeError", "bad")
        );
        assert_eq!(thrown(ran("let = ;")).name, "SyntaxError");
        let other = thrown(ran("throw { code: 7 };"));
        assert_eq!(
            (other.name.as_str(), other.message.as_str()),
            ("Thrown", r#"{"code":7}"#)
        );
        let bounded = |source: &str| {
            Script::start(
                source,
                &host(
                    &[],
                    Limits {
                        steps_max: 100,
                        ..Limits::default()
                    },
                ),
                TIME,
            )
            .1
        };
        assert_eq!(bounded("while (true) {}"), Progress::OutOfSteps);
        assert_eq!(bounded("await 0; while (true) {}"), Progress::OutOfSteps);
        assert_eq!(
            bounded("try { while (true) {} } catch { return 'caught'; }"),
            Progress::OutOfSteps,
            "no script catches its bound"
        );
        assert!(
            thrown(ran("await new Promise(() => {});"))
                .message
                .contains("waits on nothing")
        );
        assert_eq!(
            thrown(ran("return 10n;")).name,
            "TypeError",
            "a value JSON cannot hold is thrown as saying so threw"
        );
        assert_eq!(ran("return;"), Progress::Returned(None));
    }

    #[test]
    fn a_scripts_memory_is_bounded() {
        let source = "const kept = []; for (let i = 0; i < 8192; i++) kept.push('x'.repeat(1024)); return kept.length;";
        let run = |memory_max| {
            Script::start(
                source,
                &host(
                    &[],
                    Limits {
                        memory_max,
                        steps_max: u64::MAX,
                    },
                ),
                TIME,
            )
            .1
        };
        let limited = run(4 << 20);
        assert!(
            matches!(limited, Progress::Threw(_)),
            "the allocation exceeds its memory budget: {limited:?}"
        );
        assert_eq!(run(64 << 20), Progress::Returned(Some("8192".into())));
    }

    #[test]
    fn scripts_run_each_on_its_engine_what_one_does_another_knows_not() {
        let (mut first, _) = started("const n = await host.t.get({}); return n * 2;", &["t.get"]);
        let (mut second, step) = started(
            "globalThis.mine = 1; const n = await host.t.get({}); return [n, typeof globalThis.mine];",
            &["t.get"],
        );
        assert_eq!(step, Progress::Waiting(vec![call(1, "t.get", "{}")]));
        second
            .resolve(1, SettlementOutcome::Fulfilled("7"))
            .expect("waits on it");
        first
            .resolve(1, SettlementOutcome::Fulfilled("21"))
            .expect("waits on it");
        assert_eq!(
            second.resume(TIME),
            Progress::Returned(Some(r#"[7,"number"]"#.into()))
        );
        assert_eq!(first.resume(TIME), Progress::Returned(Some("42".into())));
        assert_eq!(
            ran("return typeof globalThis.mine;"),
            Progress::Returned(Some(r#""undefined""#.into()))
        );
    }

    #[test]
    fn a_script_has_the_whole_language_quickjs_gives() {
        let source = r#"const made = [eval("1 + 1"), new Function("return 2")()];
return { made, kinds: [typeof Proxy, typeof WeakRef, typeof BigInt, typeof Reflect] };"#;
        assert_eq!(
            ran(source),
            Progress::Returned(Some(
                r#"{"made":[2,2],"kinds":["function","function","function","object"]}"#.into()
            ))
        );
    }

    #[test]
    fn a_scripts_clock_tells_the_hosts_time_each_step_and_its_random_numbers_come_of_its_seed() {
        let source = r"
const before = [Date.now(), new Date().getTime(), typeof Date(), new Date(0).getTime(), new Date() instanceof Date];
await host.t.wait();
class Later extends Date {}
return [before, Date.now(), new Later() instanceof Date, Date.UTC(2026, 0, 1), Date.name, Date.length];";
        let (mut script, _) = started(source, &["t.wait"]);
        script
            .resolve(1, SettlementOutcome::Fulfilled("null"))
            .expect("waits on it");
        assert_eq!(
            script.resume(TIME + 5),
            Progress::Returned(Some(format!(
                r#"[[{TIME},{TIME},"string",0,true],{},true,1767225600000,"Date",7]"#,
                TIME + 5
            )))
        );
        let random = |seed| {
            let host = Host {
                seed,
                ..host(&[], Limits::default())
            };
            Script::start("return [Math.random(), Math.random()];", &host, TIME).1
        };
        assert_eq!(random(1), random(1), "the same seed, the same numbers");
        assert_ne!(random(1), random(2));
        let Progress::Returned(Some(numbers)) = random(7) else {
            panic!("it returned")
        };
        assert!(numbers.starts_with("[0."), "{numbers}");
    }

    #[test]
    fn a_failures_stack_tells_the_scripts_places_its_lines_and_on_its_first_line_its_columns_as_on_any_other()
     {
        for (source, stack) in [
            ("null.x;", "    at <anonymous> (script.js:1:1)\n"),
            ("\nnull.x;", "    at <anonymous> (script.js:2:1)\n"),
            ("1;  null.x;", "    at <anonymous> (script.js:1:5)\n"),
            ("\n1;  null.x;", "    at <anonymous> (script.js:2:5)\n"),
            (
                "function f() { null.z; }\nf();",
                "    at f (script.js:1:16)\n    at <anonymous> (script.js:2:1)\n",
            ),
            (
                "\nfunction f() { null.z; }\nf();",
                "    at f (script.js:2:16)\n    at <anonymous> (script.js:3:1)\n",
            ),
        ] {
            assert_eq!(thrown(ran(source)).stack, stack, "{source:?}");
        }
    }

    #[test]
    fn absent_returns_are_distinct_from_json_values() {
        for code in ["", "return;", "return undefined;"] {
            let (mut script, progress) = started(code, &[]);
            assert_eq!(progress, Progress::Returned(None), "{code}");
            assert_eq!(script.resume(TIME), progress);
        }
        for value in ["null", "false", "0", "\"\"", "{}", "[]"] {
            assert_eq!(
                ran(&format!("return {value};")),
                Progress::Returned(Some(value.into()))
            );
        }
        for code in [
            "return () => 1;",
            "return Symbol('value');",
            "return { toJSON() {} };",
        ] {
            assert_eq!(thrown(ran(code)).name, "TypeError", "{code}");
        }
    }
    #[test]
    fn tiny_memory_and_invalid_settlement_batches_return_errors_without_partial_progress() {
        let limits = Limits {
            memory_max: 0,
            ..Default::default()
        };
        let (mut empty, progress) = Script::start("return 1;", &host(&[], limits), TIME);
        assert!(matches!(progress, Progress::Threw(_)));
        assert_eq!(empty.resume(TIME), progress);
        let host = host(&["t.get"], Limits::default());
        let (mut script, progress) = Script::start("return await host.t.get({});", &host, TIME);
        let Progress::Waiting(calls) = progress else {
            panic!("not waiting")
        };
        let id = calls[0].id;
        assert_eq!(
            script.settle(
                &[
                    Settlement {
                        id,
                        outcome: SettlementOutcome::Fulfilled("1")
                    },
                    Settlement {
                        id: id + 999,
                        outcome: SettlementOutcome::Fulfilled("2")
                    }
                ],
                TIME
            ),
            Err(NoSuchCall)
        );
        assert_eq!(
            script
                .settle(
                    &[Settlement {
                        id,
                        outcome: SettlementOutcome::Fulfilled("3")
                    }],
                    TIME
                )
                .unwrap(),
            Progress::Returned(Some("3".into()))
        );
    }
    #[test]
    fn module_catalog_loads_only_content_pinned_es_modules() {
        use super::{EntryPoint, ModuleCatalog, RunOptions, SourceFormat};
        use std::rc::Rc;

        let mut modules = ModuleCatalog::default();
        let nested = modules
            .insert("export const n: number = 7;", SourceFormat::TypeScript)
            .unwrap();
        let module = modules
            .insert(
                &format!("import {{ n }} from '{nested}'; export default n + 5;"),
                SourceFormat::JavaScript,
            )
            .unwrap();
        let (_, progress) = Script::start_configured(
            &format!("import result from '{module}'; export default await result;"),
            &host(&[], Limits::default()),
            RunOptions {
                entry: EntryPoint::Module,
                modules: Some(Rc::new(modules)),
                ..Default::default()
            },
            TIME,
        );
        assert_eq!(progress, Progress::Returned(Some("12".into())));
        let (_, progress) = Script::start(
            "return await import('file:///tmp/octoii-script-module.js');",
            &host(&[], Limits::default()),
            TIME,
        );
        assert_eq!(thrown(progress).name, "ReferenceError");
    }

    #[test]
    fn typescript_erases_without_changing_source_positions() {
        use super::{RunOptions, SourceFormat};

        let run = |source| {
            Script::start_configured(
                source,
                &host(&[], Limits::default()),
                RunOptions {
                    format: SourceFormat::TypeScript,
                    ..Default::default()
                },
                TIME,
            )
            .1
        };
        assert_eq!(
            run(
                "type Count = number;\nconst next = (value: Count): Count => value + 1;\nreturn next(6 as Count);"
            ),
            Progress::Returned(Some("7".into()))
        );
        let syntax = thrown(run("\nenum Direction { Up }\nreturn Direction.Up;"));
        assert_eq!(syntax.name, "SyntaxError");
        assert!(syntax.stack.contains("script.js:2:"));
        let error = thrown(run("const x: null = null; x.missing;"));
        assert!(error.stack.contains("script.js:1:24"), "{error:?}");
    }

    #[test]
    fn race_signals_pending_losers_without_cancelling_the_winner() {
        let (mut script, first) = Script::start(
            "const won = await Promise.race([host.read('a'), host.read('b').then(x => x)]); progress(won); return won;",
            &host(&["read"], Limits::default()),
            TIME,
        );
        assert_eq!(
            first,
            Progress::Waiting(vec![call(1, "read", "\"a\""), call(2, "read", "\"b\"")])
        );
        let final_step = script
            .settle(
                &[Settlement {
                    id: 1,
                    outcome: SettlementOutcome::Fulfilled("8"),
                }],
                TIME + 1,
            )
            .unwrap();
        assert_eq!(final_step, Progress::Returned(Some("8".into())));
        assert_eq!(script.cancelled_calls(), vec![2]);
        assert_eq!(
            script.progress_events(),
            vec![super::ProgressEvent {
                id: 1,
                json: "8".into()
            }]
        );
        assert!(script.progress_events().is_empty());
    }

    #[test]
    fn explicit_abort_cancels_an_unreported_call_and_stop_aborts_reported_calls() {
        let (mut script, step) = Script::start(
            r#"
            const controller = new AbortController();
            const cancelled = host.read("never", { signal: controller.signal });
            controller.abort();
            try { await cancelled; } catch (error) { progress(error.name); }
            return await host.read("pending");
            "#,
            &host(&["read"], Limits::default()),
            TIME,
        );
        assert_eq!(
            step,
            Progress::Waiting(vec![call(2, "read", "\"pending\"")])
        );
        assert!(script.cancelled_calls().is_empty());
        assert_eq!(script.progress_events()[0].json, "\"AbortError\"");
        script.abort();
        assert_eq!(script.cancelled_calls(), vec![2]);
        assert_eq!(script.resume(TIME), Progress::Aborted);
    }

    #[test]
    fn continue_seals_a_generation_and_keeps_only_explicit_state() {
        use super::RunOptions;

        let source = r#"
            if (typeof state === 'undefined') {
                const value = await host.read("first");
                progress(value);
                continue_as_new({ value });
                await host.read("unreachable");
            }
            return await host.read(state.value);
        "#;
        let host = host(&["read"], Limits::default());
        let (mut first, progress) = Script::start(source, &host, TIME);
        assert!(matches!(progress, Progress::Waiting(_)));
        let continued = first
            .settle(
                &[Settlement {
                    id: 1,
                    outcome: SettlementOutcome::Fulfilled("123"),
                }],
                TIME + 1,
            )
            .unwrap();
        let Progress::Continued(state) = continued else {
            panic!("{continued:?}");
        };
        assert_eq!(state, r#"{"value":123}"#);
        assert_eq!(first.call_cursor(), 1);
        assert_eq!(first.progress_events()[0].id, 1);
        let (_, next) = Script::start_configured(
            source,
            &host,
            RunOptions {
                state: Some(&state),
                call_base: first.call_cursor(),
                ..Default::default()
            },
            TIME + 2,
        );
        assert_eq!(next, Progress::Waiting(vec![call(2, "read", "123")]));
    }

    #[test]
    fn detailed_tool_failures_keep_their_durable_fields() {
        let (mut script, first) = Script::start(
            "try { return await host.read({}); } catch (error) { return [error.code, error.status, error.effect_id]; }",
            &host(&["read"], Limits::default()),
            TIME,
        );
        assert!(matches!(first, Progress::Waiting(_)));
        let details =
            r#"{"error":"interrupted","code":"unknown","status":"unknown","effect_id":"abc"}"#;
        let step = script
            .settle(
                &[Settlement {
                    id: 1,
                    outcome: SettlementOutcome::RejectedDetails(details),
                }],
                TIME,
            )
            .unwrap();
        assert_eq!(
            step,
            Progress::Returned(Some(r#"["unknown","unknown","abc"]"#.into()))
        );

        let (mut script, _) = Script::start(
            "return await host.read({});",
            &host(&["read"], Limits::default()),
            TIME,
        );
        let step = script
            .settle(
                &[Settlement {
                    id: 1,
                    outcome: SettlementOutcome::RejectedDetails(details),
                }],
                TIME,
            )
            .unwrap();
        assert_eq!(thrown(step).tool_error.as_deref(), Some(details));
    }

    #[test]
    fn missing_tools_stay_undefined_and_report_the_mistyped_path() {
        let host = host(&["fs.read"], Limits::default());
        assert_eq!(
            Script::start("return typeof host.hidden;", &host, TIME).1,
            Progress::Returned(Some(r#""undefined""#.into())),
        );
        let error = thrown(Script::start("await host.fs.raed({});", &host, TIME).1);
        assert_eq!(
            (&*error.name, &*error.message),
            ("UnknownToolError", "fs.raed"),
            "{error:?}"
        );
        let error = thrown(Script::start("typeof host.hidden; null.x;", &host, TIME).1);
        assert_eq!(error.name, "TypeError");
    }

    #[test]
    fn the_script_clock_has_no_ambient_date_or_timezone() {
        let step = Script::start(
            r#"return [typeof Object.getPrototypeOf(Date).now, new Date(0).getTimezoneOffset(),
                new Date(2020, 0, 2).toISOString(), new Date('2020-01-02T12:00').toISOString(),
                new Date('2020-01-02T12:00+01:00').getHours()];"#,
            &host(&[], Limits::default()),
            TIME,
        )
        .1;
        assert_eq!(
            step,
            Progress::Returned(Some(
                r#"["undefined",0,"2020-01-02T00:00:00.000Z","2020-01-02T12:00:00.000Z",11]"#
                    .into()
            ))
        );
    }

    #[test]
    #[ignore = "wall-clock startup measurement"]
    fn vm_startup_without_modules_or_calls() {
        const SAMPLES: u32 = 2_000;
        let host = host(&[], Limits::default());
        let began = std::time::Instant::now();
        for _ in 0..SAMPLES {
            let (script, step) = Script::start("return 0;", &host, TIME);
            assert!(matches!(step, Progress::Returned(_)));
            std::hint::black_box(script);
        }
        println!(
            "QuickJS create, evaluate, and free without modules or effects: {:?} mean",
            began.elapsed() / SAMPLES
        );
    }
}
