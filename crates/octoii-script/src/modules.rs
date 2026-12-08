//! Host-supplied module names and immutable source snapshots.

use std::{
    ffi::{c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
};

use super::{EntryPoint, SourceFormat, Thrown, engine, prepare};

/// Provides deterministic module resolution and source for an invocation.
/// Keep both operations fixed for the lifetime of that invocation and its replays.
pub trait ModuleLoader: std::fmt::Debug {
    fn resolve(&self, importer: &str, requested: &str) -> Option<String>;
    fn load(&self, canonical_specifier: &str) -> Result<ModuleSource, Thrown>;
}

/// Prepared JavaScript, shared with the VM when it resolves an import.
#[derive(Clone, Debug)]
pub struct ModuleSource(Rc<str>);

impl ModuleSource {
    /// Prepare a module before evaluating the invocation. TypeScript erasure
    /// retains source positions under the supplied canonical name.
    pub fn prepare(source: &str, format: SourceFormat, canonical: &str) -> Result<Self, Thrown> {
        if !valid_module_name(canonical) {
            return Err(invalid_module_name());
        }
        prepare(source, format, EntryPoint::Module, canonical).map(|source| Self(source.into()))
    }
}

#[derive(Debug)]
pub(crate) struct ModuleBinding(pub Rc<dyn ModuleLoader>);

pub(crate) fn valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 256
        && !name
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || "()<>".contains(ch))
}

pub(crate) fn invalid_module_name() -> Thrown {
    Thrown {
        name: "ModuleError".into(),
        message: "invalid canonical module name".into(),
        stack: String::new(),
        tool_error: None,
    }
}

pub(crate) unsafe extern "C" fn load_module(
    binding: *const c_void,
    name: *const c_char,
    len: usize,
    receive: engine::TextFn,
    to: *mut c_void,
) -> bool {
    // SAFETY: the VM retains the boxed binding, and QuickJS lends the name for this call.
    let loader = unsafe { &*binding.cast::<ModuleBinding>() };
    let bytes = unsafe { std::slice::from_raw_parts(name.cast::<u8>(), len) };
    let Ok(name) = str::from_utf8(bytes) else {
        return false;
    };
    match catch_unwind(AssertUnwindSafe(|| loader.0.load(name))) {
        Ok(Ok(source)) => {
            // SAFETY: QuickJS copies the source during the callback.
            unsafe { receive(to, source.0.as_ptr().cast(), source.0.len()) };
            true
        }
        Ok(Err(_)) => false,
        Err(payload) => {
            // A panic payload can itself panic on drop. Neither can unwind into QuickJS.
            std::mem::forget(payload);
            false
        }
    }
}

pub(crate) unsafe extern "C" fn normalize_module(
    binding: *const c_void,
    importer: engine::Name,
    requested: engine::Name,
    receive: engine::TextFn,
    to: *mut c_void,
) -> bool {
    // SAFETY: the VM retains the boxed binding, and QuickJS lends both names for this call.
    let loader = unsafe { &*binding.cast::<ModuleBinding>() };
    let (Some(importer), Some(requested)) =
        (unsafe { importer.as_str() }, unsafe { requested.as_str() })
    else {
        return false;
    };
    match catch_unwind(AssertUnwindSafe(|| loader.0.resolve(importer, requested))) {
        Ok(Some(canonical)) if valid_module_name(&canonical) => {
            // SAFETY: QuickJS copies the name during the callback.
            unsafe { receive(to, canonical.as_ptr().cast(), canonical.len()) };
            true
        }
        Ok(_) => false,
        Err(payload) => {
            std::mem::forget(payload);
            false
        }
    }
}
