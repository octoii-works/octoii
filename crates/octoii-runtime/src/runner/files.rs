use std::collections::BTreeMap;

use bytes::Bytes;
use octoii_core::llm::{Files, InputContent, InputLimits, LlmMessage};
use siphon_db::BlobCap;

use crate::{Error, Result};

use super::ThreadRunner;

impl ThreadRunner {
    pub(super) async fn files(
        &self,
        messages: &mut [LlmMessage],
        limits: InputLimits,
    ) -> Result<InlineFiles> {
        let mut files = BTreeMap::new();
        for message in messages {
            if let LlmMessage::Content(content)
            | LlmMessage::Tool {
                output: content, ..
            } = message
            {
                for part in content {
                    let file = match part {
                        InputContent::InputImage { file, .. }
                        | InputContent::InputFile { file } => file,
                        _ => continue,
                    };
                    let encoded =
                        file.reference
                            .strip_prefix("blob:")
                            .ok_or(Error::InvalidService(
                                "file reference needs an encrypted blob capability",
                            ))?;
                    let cap =
                        BlobCap::decode(&hex::decode(encoded).map_err(std::io::Error::other)?)?;
                    let data = self
                        .profile
                        .read_blob_range(
                            self.scope.id(),
                            &cap,
                            (0, 32 * 1024 * 1024 + 1),
                            self.hub.as_ref(),
                        )
                        .await?;
                    if data.len() > 32 * 1024 * 1024 {
                        return Err(Error::InvalidService(
                            "file exceeds the model attachment budget; read pages or byte ranges",
                        ));
                    }
                    let reference = file.reference.clone();
                    match part {
                        InputContent::InputImage { file, .. } => {
                            let prepared = octoii_ext_std::prepare_image(data, limits).await?;
                            file.media_type = prepared.media_type;
                            files.insert(reference, prepared.bytes);
                        }
                        InputContent::InputFile { .. } => {
                            files.insert(reference, data);
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(InlineFiles(files))
    }
}

pub(super) struct InlineFiles(BTreeMap<String, Bytes>);
impl Files for InlineFiles {
    fn read(&self, reference: &str) -> std::result::Result<Bytes, octoii_ai::host::NoSuchFile> {
        self.0
            .get(reference)
            .cloned()
            .ok_or_else(|| octoii_ai::host::NoSuchFile(reference.into()))
    }
}
