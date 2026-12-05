use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use bytes::Bytes;
use image::ImageReader;
use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::{Effect, ToolAccess},
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use octoii_sandbox::Executor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tool_schema::{integer, native, object, text};
use crate::{Error, Result, args};
use crate::{storage::BlobStager, tool_result, workspace::Workspace};

pub(crate) struct ReadTool<E> {
    pub(crate) workspace: Rc<Workspace<E>>,
    pub(crate) blobs: Rc<BlobStager>,
}
impl<E> Tool for ReadTool<E>
where
    E: Executor,
{
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Workspace
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "fs.read",
            ToolExposure::NativeDefault,
            ToolInvocation::Both,
            "Read workspace text (1-based lines), an image, or PDF pages.",
            object(
                json!({ "path": text(), "offset": integer(), "limit": integer(), "page": integer(), "pages": integer() }),
                &["path"],
            ),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Reads)
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let result: Result<Value> = async {
                let executor = self.workspace.executor(input.writes)?;
                let root = self.workspace.root()?;
                match read(executor, root, input.call.arguments).await? {
                    ReadResult::Content(output) => Ok(output),
                    ReadResult::Image { mut content, bytes } => {
                        let blob = self.blobs.save_blob(&bytes).await?;
                        content["blob"] = json!(hex::encode(blob.encode()));
                        Ok(content)
                    }
                }
            }
            .await;
            Ok(tool_result(result))
        })
    }
}

pub(crate) struct WriteTool<E> {
    pub(crate) workspace: Rc<Workspace<E>>,
}
impl<E> Tool for WriteTool<E>
where
    E: Executor,
{
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Workspace
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "fs.write",
            ToolExposure::NativeDefault,
            ToolInvocation::Both,
            "Write UTF-8 text to a workspace file.",
            object(
                json!({ "path": text(), "content": text() }),
                &["path", "content"],
            ),
        )
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Edits(vec![
            args::<WriteArgs>(arguments.clone())
                .map_err(|error| error.to_string())?
                .path,
        ]))
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result: Result<Value> = async {
                let executor = self.workspace.executor(input.writes)?;
                let root = self.workspace.root()?;
                write(executor, root, input.call.arguments, &mut output).await
            }
            .await;
            Ok(crate::with_result(output, result))
        })
    }
}

pub(crate) struct EditTool<E> {
    pub(crate) workspace: Rc<Workspace<E>>,
}
impl<E> Tool for EditTool<E>
where
    E: Executor,
{
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Workspace
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "fs.edit",
            ToolExposure::NativeDefault,
            ToolInvocation::Both,
            "Replace the single exact occurrence of old text in a workspace file.",
            object(
                json!({ "path": text(), "old": text(), "new": text() }),
                &["path", "old", "new"],
            ),
        )
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Edits(vec![
            args::<EditArgs>(arguments.clone())
                .map_err(|error| error.to_string())?
                .path,
        ]))
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result: Result<Value> = async {
                let executor = self.workspace.executor(input.writes)?;
                let root = self.workspace.root()?;
                edit(executor, root, input.call.arguments, &mut output).await
            }
            .await;
            Ok(crate::with_result(output, result))
        })
    }
}

pub(crate) struct GlobTool<E> {
    pub(crate) workspace: Rc<Workspace<E>>,
}
impl<E> Tool for GlobTool<E>
where
    E: Executor,
{
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Workspace
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "fs.glob",
            ToolExposure::NativeDefault,
            ToolInvocation::Both,
            "Find workspace paths matching a glob pattern.",
            search_schema(),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Reads)
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let result: Result<Value> = async {
                let executor = self.workspace.executor(input.writes)?;
                let root = self.workspace.root()?;
                glob(executor, root, input.call.arguments).await
            }
            .await;
            Ok(tool_result(result))
        })
    }
}

pub(crate) struct GrepTool<E> {
    pub(crate) workspace: Rc<Workspace<E>>,
}
impl<E> Tool for GrepTool<E>
where
    E: Executor,
{
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Workspace
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "fs.grep",
            ToolExposure::NativeDefault,
            ToolInvocation::Both,
            "Find lines containing a literal string in workspace files.",
            search_schema(),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Reads)
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let result: Result<Value> = async {
                let executor = self.workspace.executor(input.writes)?;
                let root = self.workspace.root()?;
                grep(executor, root, input.call.arguments).await
            }
            .await;
            Ok(tool_result(result))
        })
    }
}

fn search_schema() -> Value {
    object(
        json!({ "root": text(), "pattern": text(), "limit": integer() }),
        &["pattern"],
    )
}

const MAX_TEXT_BYTES: usize = 256 * 1024;
const MAX_PDF_PAGES: u32 = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: PathBuf,
    offset: Option<usize>,
    limit: Option<usize>,
    page: Option<u32>,
    pages: Option<u32>,
}

pub(crate) enum ReadResult {
    Content(Value),
    Image { content: Value, bytes: Bytes },
}

pub(crate) async fn read(
    executor: &impl Executor,
    root: &Path,
    arguments: Value,
) -> Result<ReadResult> {
    let input: ReadArgs = args(arguments)?;
    let path = root.join(&input.path);
    let bytes = executor.read_file(&path).await?;
    if bytes.starts_with(b"%PDF-") {
        return read_pdf(&input, bytes).await.map(ReadResult::Content);
    }
    if let Ok(format) = image::guess_format(&bytes) {
        let image = ImageReader::with_format(Cursor::new(bytes.as_ref()), format);
        let (width, height) = image.into_dimensions().map_err(Error::external)?;
        return Ok(ReadResult::Image {
            content: json!({
                "type": "image",
                "path": input.path,
                "media_type": format.to_mime_type(),
                "width": width,
                "height": height,
                "bytes": bytes.len(),
            }),
            bytes,
        });
    }
    if input.page.is_some() || input.pages.is_some() {
        return Err(Error::invalid("page arguments require a PDF"));
    }
    let text = str::from_utf8(&bytes).map_err(Error::external)?;
    let offset = input.offset.unwrap_or(1);
    let limit = input.limit.unwrap_or(200).clamp(1, 5_000);
    if offset == 0 {
        return Err(Error::invalid("line offsets start at 1"));
    }
    let lines = text.lines().skip(offset - 1).take(limit);
    let mut output = String::new();
    let mut truncated = false;
    for (index, line) in lines.enumerate() {
        if index != 0 {
            if output.len() == MAX_TEXT_BYTES {
                truncated = true;
                break;
            }
            output.push('\n');
        }
        let remaining = MAX_TEXT_BYTES.saturating_sub(output.len());
        if line.len() > remaining {
            output.push_str(&line[..line.floor_char_boundary(remaining)]);
            truncated = true;
            break;
        }
        output.push_str(line);
    }
    Ok(ReadResult::Content(json!({
        "type": "text",
        "path": input.path,
        "offset": offset,
        "text": output,
        "total_lines": text.lines().count(),
        "truncated": truncated,
    })))
}

async fn read_pdf(input: &ReadArgs, bytes: Bytes) -> Result<Value> {
    if input.offset.is_some() || input.limit.is_some() {
        return Err(Error::invalid("line arguments require a text file"));
    }
    let start = input.page.unwrap_or(1);
    let limit = input.pages.unwrap_or(1);
    if start == 0 || !(1..=MAX_PDF_PAGES).contains(&limit) {
        return Err(Error::invalid(
            "PDF pages are 1-based, with at most 32 per read",
        ));
    }
    tokio::task::spawn_blocking(move || {
        let document = lopdf::Document::load_mem(&bytes).map_err(Error::external)?;
        let total = document.get_pages().len() as u32;
        if start > total {
            return Err(Error::invalid("PDF page is outside the document"));
        }
        let end = start.saturating_add(limit - 1).min(total);
        let mut pages = Vec::with_capacity((end - start + 1) as usize);
        let mut remaining = MAX_TEXT_BYTES;
        for page in start..=end {
            let mut text = document.extract_text(&[page]).map_err(Error::external)?;
            let truncated = text.len() > remaining;
            text.truncate(text.floor_char_boundary(remaining));
            remaining -= text.len();
            pages.push(json!({ "page": page, "text": text, "truncated": truncated }));
            if remaining == 0 {
                break;
            }
        }
        Ok(json!({ "type": "pdf", "total_pages": total, "pages": pages }))
    })
    .await
    .map_err(Error::external)?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: PathBuf,
    content: String,
}

pub(crate) async fn write(
    executor: &impl Executor,
    root: &Path,
    arguments: Value,
    output: &mut ToolEffectOutput,
) -> Result<Value> {
    let input: WriteArgs = args(arguments)?;
    let full_path = root.join(&input.path);
    let previous = executor
        .read_file(&full_path)
        .await
        .ok()
        .and_then(|bytes| String::from_utf8(bytes.to_vec()).ok())
        .unwrap_or_default();
    executor
        .write_file(&full_path, input.content.as_bytes())
        .await?;
    output.file_diff = Some(build_step_file_diff(&input.path, &previous, &input.content));
    Ok(json!({ "path": input.path, "bytes": input.content.len() }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: PathBuf,
    old: String,
    new: String,
}

pub(crate) async fn edit(
    executor: &impl Executor,
    root: &Path,
    arguments: Value,
    output: &mut ToolEffectOutput,
) -> Result<Value> {
    let input: EditArgs = args(arguments)?;
    let path = root.join(&input.path);
    let old = executor.read_file(&path).await?;
    let old = str::from_utf8(&old).map_err(Error::external)?;
    let new = replace_unique(old, &input.old, &input.new)?;
    executor.write_file(&path, new.as_bytes()).await?;
    output.file_diff = Some(build_step_file_diff(&input.path, old, &new));
    Ok(json!({ "path": input.path }))
}

const MAX_STEP_DIFF_LINES: usize = 24;
const MAX_STEP_DIFF_LINE_CHARS: usize = 240;

fn build_step_file_diff(
    path: &Path,
    old: &str,
    new: &str,
) -> octoii_core::tool_contract::StepFileDiff {
    use octoii_core::tool_contract::{StepDiffLine, StepDiffLineKind, StepFileDiff};

    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_mid_end = old_lines.len().saturating_sub(suffix);
    let new_mid_end = new_lines.len().saturating_sub(suffix);
    let removed = (old_mid_end - prefix) as u64;
    let added = (new_mid_end - prefix) as u64;

    let mut preview = Vec::new();
    let mut total_preview_candidates = 0usize;
    let mut push_line = |kind: StepDiffLineKind, line_no: usize, raw: &str| {
        total_preview_candidates += 1;
        if preview.len() < MAX_STEP_DIFF_LINES {
            let text = if raw.chars().count() > MAX_STEP_DIFF_LINE_CHARS {
                let mut s: String = raw.chars().take(MAX_STEP_DIFF_LINE_CHARS).collect();
                s.push('…');
                s
            } else {
                raw.to_owned()
            };
            preview.push(StepDiffLine {
                kind,
                line_no: line_no as u32,
                text,
            });
        }
    };

    let ctx_before_start = prefix.saturating_sub(2);
    for (idx, line) in old_lines[ctx_before_start..prefix].iter().enumerate() {
        push_line(StepDiffLineKind::Context, ctx_before_start + idx + 1, line);
    }
    for (idx, line) in old_lines[prefix..old_mid_end].iter().enumerate() {
        push_line(StepDiffLineKind::Removed, prefix + idx + 1, line);
    }
    for (idx, line) in new_lines[prefix..new_mid_end].iter().enumerate() {
        push_line(StepDiffLineKind::Added, prefix + idx + 1, line);
    }
    let ctx_after_end = (new_mid_end + 2).min(new_lines.len());
    for (idx, line) in new_lines[new_mid_end..ctx_after_end].iter().enumerate() {
        push_line(StepDiffLineKind::Context, new_mid_end + idx + 1, line);
    }

    StepFileDiff {
        path: path.to_string_lossy().into_owned(),
        added,
        removed,
        truncated_lines: total_preview_candidates.saturating_sub(preview.len()) as u64,
        lines: preview,
    }
}

fn replace_unique(text: &str, old: &str, new: &str) -> Result<String> {
    if old.is_empty() {
        return Err(Error::invalid("edit requires nonempty old text"));
    }
    let Some(start) = text.find(old) else {
        return Err(Error::invalid("old text did not match"));
    };
    // Start after the first character so an overlapping match is ambiguous too.
    let next = start + old.chars().next().expect("checked nonempty").len_utf8();
    if text[next..].contains(old) {
        return Err(Error::invalid("old text matched more than once"));
    }
    let mut edited = text.to_owned();
    edited.replace_range(start..start + old.len(), new);
    Ok(edited)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    root: Option<PathBuf>,
    pattern: String,
    limit: Option<usize>,
}

pub(crate) async fn glob(executor: &impl Executor, root: &Path, arguments: Value) -> Result<Value> {
    let input: SearchArgs = args(arguments)?;
    let at = input
        .root
        .map_or_else(|| root.to_owned(), |path| root.join(path));
    let mut matches = executor.glob(&at, &input.pattern).await?;
    let total = matches.len();
    matches.truncate(input.limit.unwrap_or(200).min(5_000));
    let matches: Vec<_> = matches.iter().map(|path| path.to_string_lossy()).collect();
    Ok(json!({ "paths": matches, "total": total }))
}

pub(crate) async fn grep(executor: &impl Executor, root: &Path, arguments: Value) -> Result<Value> {
    let input: SearchArgs = args(arguments)?;
    let at = input
        .root
        .map_or_else(|| root.to_owned(), |path| root.join(path));
    let matches = executor.grep(&at, input.pattern.as_bytes()).await?;
    let total = matches.len();
    let matches: Vec<_> = matches
        .into_iter()
        .take(input.limit.unwrap_or(200).min(5_000))
        .map(|item| {
            let end = item.bytes.len().min(8_192);
            json!({
                "path": item.path.to_string_lossy(),
                "line": item.line,
                "text": String::from_utf8_lossy(&item.bytes[..end]),
                "truncated": end < item.bytes.len(),
            })
        })
        .collect();
    Ok(json!({ "matches": matches, "total": total }))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use octoii_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox, SandboxError};

    #[test]
    fn exact_edit_rejects_ambiguous_and_overlapping_matches() {
        assert_eq!(replace_unique("aéz", "é", "b").unwrap(), "abz");
        assert!(replace_unique("aaa", "aa", "b").is_err());
        assert!(replace_unique("hello", "missing", "").is_err());
        assert!(replace_unique("hello", "", "").is_err());
    }

    #[tokio::test]
    async fn reads_pdf_by_page_and_enforces_path_policy() {
        use lopdf::content::{Content, Operation};
        use lopdf::{Document, Object, Stream, dictionary};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let executor = LocalExecutor::new(
            PathPolicy::new([root.clone()]).unwrap(),
            PlatformSandbox::None,
        );
        let mut pdf = Document::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let font = pdf.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let mut kids = Vec::new();
        for label in ["first page", "second page"] {
            let text = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 12.into()]),
                    Operation::new("Tj", vec![Object::string_literal(label)]),
                    Operation::new("ET", vec![]),
                ],
            };
            let stream = pdf.add_object(Stream::new(dictionary! {}, text.encode().unwrap()));
            let page = pdf.add_object(dictionary! {
                "Type" => "Page", "Parent" => pages_id, "Contents" => stream,
                "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
            });
            kids.push(Object::Reference(page));
        }
        pdf.objects.insert(
            pages_id,
            dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 2 }.into(),
        );
        let catalog = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        pdf.trailer.set("Root", catalog);
        pdf.save(root.join("example.pdf")).unwrap();

        let result = read(
            &executor,
            &root,
            json!({ "path": "example.pdf", "page": 2 }),
        )
        .await
        .unwrap();
        let ReadResult::Content(result) = result else {
            panic!("expected PDF output")
        };
        assert_eq!(result["total_pages"], 2);
        assert_eq!(result["pages"].as_array().unwrap().len(), 1);
        assert!(
            result["pages"][0]["text"]
                .as_str()
                .unwrap()
                .contains("second page")
        );
        assert!(matches!(
            read(&executor, &root, json!({ "path": "/etc/hosts" })).await,
            Err(Error::Sandbox(SandboxError::Denied(_)))
        ));
    }
}
