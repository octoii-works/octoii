//! The engine `engine.c` makes of QuickJS, as Rust declares its calls.

use std::ffi::{c_char, c_int, c_void};

pub(crate) const WAITING: c_int = 0;
pub(crate) const RETURNED: c_int = 1;
pub(crate) const THREW: c_int = 2;
pub(crate) const CONTINUED: c_int = 4;
pub(crate) const ABORTED: c_int = 5;

/// An engine, `engine.c`'s own.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct Engine {
    _private: [u8; 0],
}

/// Bytes the host gives, not ended by a NUL.
#[repr(C)]
pub(crate) struct Name {
    bytes: *const c_char,
    len: usize,
}

impl Name {
    pub(crate) fn of(text: &str) -> Self {
        Self {
            bytes: text.as_ptr().cast::<c_char>(),
            len: text.len(),
        }
    }

    /// The caller owns the bytes for the duration of the borrow.
    pub(crate) unsafe fn as_str(&self) -> Option<&str> {
        let bytes = unsafe { std::slice::from_raw_parts(self.bytes.cast::<u8>(), self.len) };
        str::from_utf8(bytes).ok()
    }
}

pub(crate) type TextFn = unsafe extern "C" fn(to: *mut c_void, bytes: *const c_char, len: usize);

#[repr(C)]
pub(crate) enum SearchStatus {
    Ok,
    InvalidQuery,
    Failed,
}

#[repr(C)]
pub(crate) enum SettlementStatus {
    Rejected,
    Fulfilled,
    Details,
}

pub(crate) type SearchFn = unsafe extern "C" fn(
    binding: *const c_void,
    query: *const c_char,
    query_len: usize,
    limit: usize,
    receive: TextFn,
    to: *mut c_void,
) -> SearchStatus;
pub(crate) type CallFn = unsafe extern "C" fn(
    to: *mut c_void,
    id: u32,
    function: *const c_char,
    function_len: usize,
    arguments: *const c_char,
    arguments_len: usize,
);
pub(crate) type ModuleFn = unsafe extern "C" fn(
    binding: *const c_void,
    name: *const c_char,
    name_len: usize,
    receive: TextFn,
    to: *mut c_void,
) -> bool;
pub(crate) type NormalizeModuleFn = unsafe extern "C" fn(
    binding: *const c_void,
    base: Name,
    name: Name,
    receive: TextFn,
    to: *mut c_void,
) -> bool;
pub(crate) type ProgressFn =
    unsafe extern "C" fn(to: *mut c_void, id: u32, bytes: *const c_char, len: usize);
pub(crate) type IdFn = unsafe extern "C" fn(to: *mut c_void, id: u32);
pub(crate) type ThrownFn = unsafe extern "C" fn(
    to: *mut c_void,
    name: *const c_char,
    name_len: usize,
    message: *const c_char,
    message_len: usize,
    stack: *const c_char,
    stack_len: usize,
);

unsafe extern "C" {
    pub(crate) fn engine_new(
        namespace: Name,
        functions: *const Name,
        function_count: usize,
        memory_max: usize,
        steps_max: u64,
        seed: u64,
        search: SearchFn,
        search_binding: *const c_void,
        module: ModuleFn,
        module_binding: *const c_void,
        normalize_module: NormalizeModuleFn,
        host_tools: Name,
    ) -> *mut Engine;
    pub(crate) fn engine_run(
        engine: *mut Engine,
        source: Name,
        module: bool,
        filename: *const c_char,
        state: Name,
        time: i64,
        call_base: u32,
    ) -> c_int;
    pub(crate) fn engine_step(engine: *mut Engine, time: i64) -> c_int;
    pub(crate) fn engine_abort(engine: *mut Engine);
    pub(crate) fn engine_calls(engine: *mut Engine, each: CallFn, to: *mut c_void);
    pub(crate) fn engine_has_call(engine: *const Engine, id: u32) -> c_int;
    pub(crate) fn engine_call_location(
        engine: *const Engine,
        id: u32,
        line: *mut u32,
        col: *mut u32,
    ) -> bool;
    pub(crate) fn engine_call_source(
        engine: *const Engine,
        id: u32,
        receive: TextFn,
        to: *mut c_void,
    );
    pub(crate) fn engine_settle(
        engine: *mut Engine,
        id: u32,
        status: SettlementStatus,
        text: *const c_char,
        len: usize,
    ) -> c_int;
    pub(crate) fn engine_returned(engine: *mut Engine, each: TextFn, to: *mut c_void);
    pub(crate) fn engine_continued(engine: *mut Engine, each: TextFn, to: *mut c_void);
    pub(crate) fn engine_thrown(engine: *mut Engine, each: ThrownFn, to: *mut c_void);
    pub(crate) fn engine_thrown_details(engine: *mut Engine, each: TextFn, to: *mut c_void);
    pub(crate) fn engine_output(engine: *mut Engine, each: TextFn, to: *mut c_void);
    pub(crate) fn engine_images(engine: *mut Engine, each: TextFn, to: *mut c_void);
    pub(crate) fn engine_progress(engine: *mut Engine, each: ProgressFn, to: *mut c_void);
    pub(crate) fn engine_cancelled(engine: *mut Engine, each: IdFn, to: *mut c_void);
    pub(crate) fn engine_call_cursor(engine: *const Engine) -> u32;
    pub(crate) fn engine_steps(engine: *const Engine) -> u64;
    pub(crate) fn engine_free(engine: *mut Engine);
}
