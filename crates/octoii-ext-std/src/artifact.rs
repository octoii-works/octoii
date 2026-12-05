use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use octoii_core::proc_kernel::DispatchId;
use octoii_core::tool_contract::ArtifactMutation;
use octoii_core::view::{ArtifactEntry, ArtifactIndex, ArtifactManifest, ViewPayload, ViewTarget};
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::{Effect, ToolAccess},
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use octoii_core::{
    memory::TextEdit,
    schema::{ARTIFACT_INDEX, artifact_key},
};
use octoii_sandbox::Executor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Error, Result, args,
    storage::{BlobStager, StagedBlobs},
};
use crate::{
    effect_resource_id,
    memory::text_edit_schema,
    present_view,
    storage::{ToolReadView, ToolStorage},
    tool_schema::{array, integer, native, object, text},
    with_result,
    workspace::ConfinedWorkspace,
};

#[derive(Clone, Copy)]
pub(crate) enum ArtifactOperation {
    List,
    Read,
    Create,
    Update,
}

pub(crate) struct ArtifactTool<E> {
    pub(crate) operation: ArtifactOperation,
    pub(crate) workspace: Rc<ConfinedWorkspace<E>>,
    pub(crate) storage: Rc<dyn ToolStorage>,
    pub(crate) blobs: Rc<BlobStager>,
}

impl<E: Executor> Tool for ArtifactTool<E> {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        let edit_op = object(
            json!({ "path": text(), "operation": text_edit_schema() }),
            &["path", "operation"],
        );
        let (name, description, schema) = match self.operation {
            ArtifactOperation::List => (
                "artifact.list",
                "List artifacts published in this thread.",
                object(json!({}), &[]),
            ),
            ArtifactOperation::Create => (
                "artifact.create",
                "Publish immutable files as a new Siphon artifact.",
                object(
                    json!({ "title": text(), "files": named_strings(), "local_files": named_strings() }),
                    &["title"],
                ),
            ),
            ArtifactOperation::Read => (
                "artifact.read",
                "Read an artifact manifest or a range of an immutable artifact file.",
                object(
                    json!({ "id": text(), "path": text(), "offset": integer(), "limit": integer() }),
                    &["id"],
                ),
            ),
            ArtifactOperation::Update => (
                "artifact.update",
                "Atomically edit UTF-8 files, add/replace files, or remove files in an existing artifact.",
                object(
                    json!({
                        "id": text(),
                        "title": text(),
                        "expected_rev": integer(),
                        "edits": array(edit_op),
                        "files": named_strings(),
                        "local_files": named_strings(),
                        "remove": array(text())
                    }),
                    &["id"],
                ),
            ),
        };
        native(
            name,
            ToolExposure::Platform,
            ToolInvocation::Script,
            description,
            schema,
        )
    }
    fn access(&self) -> ToolAccess {
        match self.operation {
            ArtifactOperation::List | ArtifactOperation::Read => ToolAccess::All,
            ArtifactOperation::Create | ArtifactOperation::Update => ToolAccess::Working,
        }
    }
    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        match self.operation {
            ArtifactOperation::List => args::<Empty>(arguments.clone()).map(|_| Effect::Reads),
            ArtifactOperation::Create => args::<Create>(arguments.clone()).map(|_| Effect::Calls),
            ArtifactOperation::Read => args::<Read>(arguments.clone()).map(|_| Effect::Reads),
            ArtifactOperation::Update => args::<Update>(arguments.clone()).map(|_| Effect::Calls),
        }
        .map_err(|error| error.to_string())
    }
    fn exec<'a>(
        &'a self,
        id: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = self.run(id, input.call.arguments, &mut output).await;
            Ok(with_result(output, result))
        })
    }
}

const MAX_FILES: usize = 64;
const MAX_FILE: usize = 16 * 1024 * 1024;
const MAX_BUNDLE: usize = 32 * 1024 * 1024;
const MAX_READ: usize = 256 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    title: String,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    local_files: BTreeMap<String, PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    id: String,
    path: Option<String>,
    offset: Option<u64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileEdit {
    path: String,
    operation: TextEdit,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    id: String,
    title: Option<String>,
    expected_rev: Option<u64>,
    #[serde(default)]
    edits: Vec<FileEdit>,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    local_files: BTreeMap<String, PathBuf>,
    #[serde(default)]
    remove: Vec<String>,
}

impl<E: Executor> ArtifactTool<E> {
    async fn run(
        &self,
        effect_id: DispatchId,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let storage = self.storage.snapshot().await?;
        let storage = storage.as_ref();
        match self.operation {
            ArtifactOperation::List => {
                args::<Empty>(arguments)?;
                let index: ArtifactIndex =
                    storage.record(ARTIFACT_INDEX).await?.unwrap_or_default();
                Ok(serde_json::to_value(
                    index.artifacts.into_values().collect::<Vec<_>>(),
                )?)
            }
            ArtifactOperation::Create => {
                let Create {
                    title,
                    files,
                    local_files,
                } = args(arguments)?;
                let manifest = self
                    .prepare_artifact(
                        ArtifactManifest {
                            id: effect_resource_id("artifact", effect_id),
                            title,
                            revision: 1,
                            files: BTreeMap::new(),
                        },
                        files,
                        local_files,
                        storage,
                    )
                    .await?;
                let view = present_view(
                    output,
                    effect_resource_id("view", effect_id),
                    manifest.title.clone(),
                    ViewPayload::Target(ViewTarget::Artifact {
                        artifact_id: manifest.id.clone(),
                        path: None,
                    }),
                );
                let result = json!({ "id": manifest.id, "view_id": view.id, "revision": manifest.revision, "files": manifest.files });
                output.artifacts.push(ArtifactMutation::Put(manifest));
                Ok(result)
            }
            ArtifactOperation::Update => {
                let Update {
                    id,
                    title,
                    expected_rev,
                    edits,
                    files,
                    local_files,
                    remove,
                } = args(arguments)?;
                let mut manifest = artifact_manifest(storage, &id).await?;
                let base_rev = advance_revision(&mut manifest, expected_rev)?;
                if let Some(title) = title {
                    manifest.title = title;
                }
                for path in remove {
                    validate_name(&path)?;
                    if manifest.files.remove(&path).is_none() {
                        return Err(Error::Missing("removed artifact file"));
                    }
                }
                for FileEdit { path, operation } in edits {
                    let file = manifest
                        .files
                        .get(&path)
                        .ok_or(Error::Missing("artifact file"))?;
                    let size = usize::try_from(file.size)
                        .ok()
                        .filter(|size| *size <= MAX_FILE)
                        .ok_or_else(|| Error::invalid("artifact file exceeds 16 MiB"))?;
                    let bytes = storage.load_blob(&file.blob, 0, size).await?;
                    if bytes.len() != size {
                        return Err(Error::invalid(
                            "artifact file length does not match its manifest",
                        ));
                    }
                    let mut body = String::from_utf8(bytes.to_vec())
                        .map_err(|_| Error::invalid("artifact file is not UTF-8"))?;
                    operation.apply(&mut body).map_err(Error::invalid)?;
                    let mut remaining = MAX_BUNDLE as u64;
                    for (name, entry) in &manifest.files {
                        if name != &path {
                            remaining = remaining
                                .checked_sub(entry.size)
                                .ok_or_else(|| Error::invalid("artifact exceeds 32 MiB"))?;
                        }
                    }
                    charge(&mut remaining, body.len())?;
                    let pending = storage.stage_blob(body.as_bytes()).await?;
                    let mut staged = StagedBlobs::default();
                    let blob = staged.retain(pending);
                    self.blobs.retain(staged);
                    let file = manifest
                        .files
                        .get_mut(&path)
                        .expect("existing file was loaded");
                    file.size = body.len() as u64;
                    file.blob = blob;
                }
                let manifest = self
                    .prepare_artifact(manifest, files, local_files, storage)
                    .await?;
                Ok(updated_artifact(output, manifest, base_rev))
            }
            ArtifactOperation::Read => {
                let Read {
                    id,
                    path,
                    offset,
                    limit,
                } = args(arguments)?;
                let manifest = artifact_manifest(storage, &id).await?;
                if let Some(path) = path {
                    let file = manifest
                        .files
                        .get(&path)
                        .ok_or(Error::Missing("artifact file"))?;
                    let offset = offset.unwrap_or(0);
                    if offset > file.size {
                        return Err(Error::invalid("artifact read offset exceeds file size"));
                    }
                    let limit = limit.unwrap_or(MAX_READ).clamp(1, MAX_READ);
                    let bytes = storage.load_blob(&file.blob, offset, limit).await?;
                    return Ok(json!({
                        "id": id, "path": path, "revision": manifest.revision, "file": file, "offset": offset,
                        "next_offset": offset.saturating_add(bytes.len() as u64).min(file.size),
                        "base64": STANDARD.encode(bytes),
                    }));
                }
                if offset.is_some() || limit.is_some() {
                    return Err(Error::invalid(
                        "reading a byte range requires an artifact path",
                    ));
                }
                Ok(serde_json::to_value(manifest)?)
            }
        }
    }

    async fn prepare_artifact(
        &self,
        mut manifest: ArtifactManifest,
        files: BTreeMap<String, String>,
        local_files: BTreeMap<String, PathBuf>,
        storage: &dyn ToolReadView,
    ) -> Result<ArtifactManifest> {
        if manifest.title.trim().is_empty() || manifest.title.len() > 512 {
            return Err(Error::invalid(
                "artifact title must be nonempty and at most 512 bytes",
            ));
        }
        if files.len() + local_files.len() > MAX_FILES
            || files.keys().any(|name| local_files.contains_key(name))
        {
            return Err(Error::invalid("artifact supports up to 64 distinct files"));
        }
        let mut remaining = MAX_BUNDLE as u64;
        let mut file_count = files.len() + local_files.len();
        for (name, entry) in &manifest.files {
            if !files.contains_key(name) && !local_files.contains_key(name) {
                remaining = remaining
                    .checked_sub(entry.size)
                    .ok_or_else(|| Error::invalid("artifact is too large"))?;
                file_count += 1;
            }
        }
        if !(1..=MAX_FILES).contains(&file_count) {
            return Err(Error::invalid("artifact requires between 1 and 64 files"));
        }
        for name in files.keys().chain(local_files.keys()) {
            validate_name(name)?;
        }

        let mut added = BTreeMap::new();
        for (name, contents) in files {
            let media_type = mime_guess::from_path(&name).first_or(mime_guess::mime::TEXT_PLAIN);
            charge(&mut remaining, contents.len())?;
            added.insert(
                name,
                (media_type.essence_str().to_owned(), Bytes::from(contents)),
            );
        }
        if !local_files.is_empty() {
            let root = self.workspace.root()?;
            for (name, path) in local_files {
                // Executor's PathPolicy checks regular files against opened directories.
                let contents = self.workspace.executor.read_file(&root.join(path)).await?;
                let media_type = mime_guess::from_path(&name).first_or_octet_stream();
                charge(&mut remaining, contents.len())?;
                added.insert(name, (media_type.essence_str().to_owned(), contents));
            }
        }
        for (media_type, contents) in added.values() {
            if media_type.starts_with("text/") && str::from_utf8(contents).is_err() {
                return Err(Error::invalid("a text artifact file is not UTF-8"));
            }
        }
        let mut staged = StagedBlobs::default();
        for (name, (media_type, contents)) in added {
            let size = contents.len() as u64;
            let pending = storage.stage_blob(&contents).await?;
            let blob = staged.retain(pending);
            manifest.files.insert(
                name,
                ArtifactEntry {
                    media_type,
                    size,
                    blob,
                },
            );
        }
        self.blobs.retain(staged);
        Ok(manifest)
    }
}

fn advance_revision(manifest: &mut ArtifactManifest, expected_rev: Option<u64>) -> Result<u64> {
    let current = manifest.revision;
    if let Some(expected) = expected_rev
        && expected != current
    {
        return Err(Error::RevisionConflict(current));
    }
    manifest.revision = current
        .checked_add(1)
        .ok_or_else(|| Error::invalid("artifact revision exhausted"))?;
    Ok(current)
}

fn updated_artifact(
    output: &mut ToolEffectOutput,
    manifest: ArtifactManifest,
    base_rev: u64,
) -> Value {
    let result =
        json!({ "id": manifest.id, "revision": manifest.revision, "files": manifest.files });
    output.artifacts.push(ArtifactMutation::Update {
        manifest,
        expected_rev: base_rev,
    });
    result
}

async fn artifact_manifest(storage: &dyn ToolReadView, id: &str) -> Result<ArtifactManifest> {
    storage
        .record(&artifact_key(id))
        .await?
        .ok_or(Error::Missing("artifact"))
}

fn named_strings() -> Value {
    json!({ "type": "object", "additionalProperties": text() })
}

fn validate_name(name: &str) -> Result<()> {
    let parts = name.split('/');
    let invalid_path = name.is_empty()
        || name.len() > 512
        || name.contains('\\')
        || name.chars().any(char::is_control)
        || parts
            .clone()
            .any(|part| part.is_empty() || part == "." || part == "..")
        || !Path::new(name)
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
    if invalid_path {
        return Err(Error::invalid(
            "artifact paths must be canonical, relative file names",
        ));
    }
    Ok(())
}

fn charge(remaining: &mut u64, bytes: usize) -> Result<()> {
    if bytes > MAX_FILE {
        return Err(Error::invalid("artifact file exceeds 16 MiB"));
    }
    *remaining = remaining
        .checked_sub(bytes as u64)
        .ok_or_else(|| Error::invalid("artifact exceeds 32 MiB"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_cannot_escape_bundle() {
        assert!(validate_name("assets/report.png").is_ok());
        for name in ["/x", "../x", "a/../x", "x//y", "x\\y", "x/.", "x/"] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }
}
