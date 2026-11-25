use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use octoii_core::agent::ArtifactMutation;
use octoii_core::schema::{ARTIFACT_INDEX, artifact_key};
use octoii_core::view::{
    ArtifactEntry, ArtifactIndex, ArtifactManifest, ArtifactSummary, ViewPayload, ViewTarget,
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_sandbox::Executor;

use crate::browser::BrowserTarget;
use crate::{Error, Result, Session, StagedBlobs, Storage, args};

const MAX_FILES: usize = 64;
const MAX_FILE: usize = 16 * 1024 * 1024;
const MAX_BUNDLE: usize = 32 * 1024 * 1024;
const MAX_READ: usize = 256 * 1024;
const MAX_PREVIEW: u64 = 512 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum ArtifactArgs {
    Create {
        title: String,
        #[serde(default)]
        files: BTreeMap<String, String>,
        #[serde(default)]
        local_files: BTreeMap<String, PathBuf>,
    },
    Update {
        id: String,
        title: Option<String>,
        #[serde(default)]
        files: BTreeMap<String, String>,
        #[serde(default)]
        local_files: BTreeMap<String, PathBuf>,
        #[serde(default)]
        remove: Vec<String>,
    },
    Read {
        id: String,
        path: Option<String>,
        offset: Option<u64>,
        limit: Option<usize>,
    },
    List,
}

impl<E: Executor<Process: Send, Pty: Send>, S: Storage> Session<'_, E, S> {
    pub(super) async fn artifact(&mut self, arguments: Value, slot: usize) -> Result<Value> {
        match args(arguments)? {
            ArtifactArgs::Create {
                title,
                files,
                local_files,
            } => {
                let id = self.id("artifact", slot);
                let manifest = ArtifactManifest {
                    id,
                    title,
                    files: BTreeMap::new(),
                };
                self.publish_artifact(manifest, files, local_files, slot)
                    .await
            }
            ArtifactArgs::Update {
                id,
                title,
                files,
                local_files,
                remove,
            } => {
                let mut manifest = self.artifact_manifest(&id).await?;
                if let Some(title) = title {
                    manifest.title = title;
                }
                for path in remove {
                    validate_name(&path)?;
                    if manifest.files.remove(&path).is_none() {
                        return Err(Error::Missing("removed artifact file"));
                    }
                }
                self.publish_artifact(manifest, files, local_files, slot)
                    .await
            }
            ArtifactArgs::Read {
                id,
                path,
                offset,
                limit,
            } => {
                let manifest = self.artifact_manifest(&id).await?;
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
                    let bytes = self.storage.load_blob(file.blob, offset, limit).await?;
                    return Ok(json!({
                        "id": id, "path": path, "file": file, "offset": offset,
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
            ArtifactArgs::List => {
                let mut index: ArtifactIndex = self
                    .storage
                    .record(ARTIFACT_INDEX)
                    .await?
                    .unwrap_or_default();
                for ArtifactMutation::Put(manifest) in &self.output.artifacts {
                    index
                        .artifacts
                        .insert(manifest.id.clone(), ArtifactSummary::from(manifest));
                }
                Ok(serde_json::to_value(index)?)
            }
        }
    }

    async fn publish_artifact(
        &mut self,
        mut manifest: ArtifactManifest,
        files: BTreeMap<String, String>,
        local_files: BTreeMap<String, PathBuf>,
        slot: usize,
    ) -> Result<Value> {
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
            let root = self.runtime.workspace()?;
            for (name, path) in local_files {
                // Executor's PathPolicy checks regular files against opened directories.
                let contents = self.runtime.executor.read_file(&root.join(path)).await?;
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
            let (blob, pin) = self.storage.save_blob(&contents).await?;
            staged.retain(blob, pin);
            manifest.files.insert(
                name,
                ArtifactEntry {
                    media_type,
                    size,
                    blob,
                },
            );
        }
        let mut pending = self.runtime.blobs.borrow_mut();
        pending.caps.extend(staged.caps);
        pending.pins.extend(staged.pins);
        drop(pending);
        let id = manifest.id.clone();
        let view = self.put_view(
            self.id("view", slot),
            manifest.title.clone(),
            ViewPayload::Target(ViewTarget::Artifact {
                artifact_id: id.clone(),
                path: None,
            }),
        );
        let result = json!({ "id": id, "view_id": view.id, "files": manifest.files });
        self.output.artifacts.push(ArtifactMutation::Put(manifest));
        Ok(result)
    }

    async fn artifact_manifest(&self, id: &str) -> Result<ArtifactManifest> {
        if let Some(manifest) = self.output.artifacts.iter().rev().find_map(|mutation| {
            let ArtifactMutation::Put(manifest) = mutation;
            (manifest.id == id).then_some(manifest)
        }) {
            return Ok(manifest.clone());
        }
        self.storage
            .record(&artifact_key(id))
            .await?
            .ok_or(Error::Missing("artifact"))
    }

    pub(super) async fn browser_artifact(
        &self,
        id: &str,
        path: Option<&str>,
    ) -> Result<BrowserTarget> {
        let manifest = self.artifact_manifest(id).await?;
        let entry = match path {
            Some(path) => manifest.files.get(path),
            None => manifest.files.get("index.html").or_else(|| {
                (manifest.files.len() == 1)
                    .then(|| manifest.files.values().next())
                    .flatten()
            }),
        }
        .ok_or(Error::Missing("artifact preview file"))?;
        if entry.size > MAX_PREVIEW {
            return Err(Error::invalid("artifact preview exceeds 512 KiB"));
        }
        let bytes = self
            .storage
            .load_blob(entry.blob, 0, entry.size as usize)
            .await?;
        Ok(BrowserTarget::Artifact {
            media_type: entry.media_type.clone(),
            bytes,
        })
    }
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
