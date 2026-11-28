use std::{
    io::{self, Write},
    path::Path,
};

use clap::Args;
use octoii_client::ReadProfile;

use crate::{Result, connect};

#[derive(Args)]
pub(crate) struct Views {
    thread_id: String,
    /// Read a file from the specified artifact.
    #[arg(long, requires = "file")]
    artifact: Option<String>,
    #[arg(long, requires = "artifact")]
    file: Option<String>,
    #[arg(long, default_value_t = 0, requires = "artifact")]
    offset: u64,
    #[arg(long, default_value_t = 1024 * 1024, requires = "artifact", value_parser = clap::value_parser!(u64).range(1..=64 * 1024 * 1024))]
    limit: u64,
    /// Lazily fetch missing encrypted chunks from this hub.
    #[arg(long, requires = "artifact")]
    hub: Option<String>,
}

impl Views {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let Self {
            thread_id,
            artifact,
            file,
            offset,
            limit,
            hub,
        } = self;
        if let (Some(artifact), Some(path)) = (artifact, file) {
            let range = (offset, usize::try_from(limit)?);
            if let Some(endpoint) = hub {
                let bytes = connect(directory)
                    .await?
                    .artifact_file_from_hub(&thread_id, &artifact, &path, range, &endpoint)
                    .await?;
                io::stdout().lock().write_all(&bytes)?;
            } else {
                let bytes = ReadProfile::open(directory)
                    .await?
                    .read_artifact_file(&thread_id, &artifact, &path, range)
                    .await?;
                io::stdout().lock().write_all(&bytes)?;
            }
        } else {
            for view in ReadProfile::open(directory)
                .await?
                .views(&thread_id)
                .await?
            {
                println!("{}", serde_json::to_string_pretty(&view)?);
            }
        }
        Ok(())
    }
}
