use std::{cell::RefCell, rc::Rc};

use swc_common::{
    SourceMap,
    errors::{DiagnosticBuilder, Handler, emitter::Emitter},
    sync::Lrc,
};
use swc_ts_fast_strip::{Options, operate};

use crate::{EntryPoint, Thrown};

const OPEN: &str = "(async () => {";
const CLOSE: &str = "\n})";

struct Diagnostics {
    source_map: Lrc<SourceMap>,
    first: Rc<RefCell<Option<Thrown>>>,
    filename: String,
    first_column_offset: usize,
}

impl Emitter for Diagnostics {
    fn emit(&mut self, diagnostic: &mut DiagnosticBuilder<'_>) {
        let mut first = self.first.borrow_mut();
        if first.is_some() {
            return;
        }
        let stack = diagnostic
            .span
            .primary_span()
            .filter(|span| !span.is_dummy())
            .map(|span| {
                let location = self.source_map.lookup_char_pos(span.lo());
                let offset = if location.line == 1 {
                    self.first_column_offset
                } else {
                    0
                };
                let column = location.col.0.saturating_sub(offset) + 1;
                format!("    at {}:{}:{column}\n", self.filename, location.line)
            })
            .unwrap_or_default();
        *first = Some(Thrown {
            name: "SyntaxError".into(),
            message: diagnostic.message(),
            stack,
            tool_error: None,
        });
    }
}

pub(crate) fn strip(source: &str, entry: EntryPoint, filename: &str) -> Result<String, Thrown> {
    if source.len() > 1024 * 1024 {
        return Err(Thrown {
            name: "SyntaxError".into(),
            message: "TypeScript source exceeds its 1 MiB erasure budget".into(),
            stack: String::new(),
            tool_error: None,
        });
    }
    let body = entry == EntryPoint::AsyncBody;
    let input = if body {
        format!("{OPEN}{source}{CLOSE}")
    } else {
        source.to_owned()
    };
    let source_map = Lrc::new(SourceMap::default());
    let first = Rc::new(RefCell::new(None));
    let handler = Handler::with_emitter(
        false,
        false,
        Box::new(Diagnostics {
            source_map: source_map.clone(),
            first: first.clone(),
            filename: filename.into(),
            first_column_offset: if body { OPEN.len() } else { 0 },
        }),
    );
    let options = Options {
        module: Some(!body),
        filename: Some(filename.into()),
        deprecated_ts_module_as_error: Some(true),
        ..Options::default()
    };
    let output = operate(&source_map, &handler, input, options)
        .map_err(|error| {
            first.borrow_mut().take().unwrap_or_else(|| Thrown {
                name: "SyntaxError".into(),
                message: error.message,
                stack: String::new(),
                tool_error: None,
            })
        })?
        .code;
    if !body {
        return Ok(output);
    }
    output
        .strip_prefix(OPEN)
        .and_then(|output| output.strip_suffix(CLOSE))
        .map(str::to_owned)
        .ok_or_else(|| Thrown {
            name: "SyntaxError".into(),
            message: "TypeScript erasure modified the entry wrapper".into(),
            stack: String::new(),
            tool_error: None,
        })
}
