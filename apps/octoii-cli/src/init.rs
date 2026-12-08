#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::run;

#[cfg(target_os = "linux")]
mod linux {
    use std::{path::Path, sync::Arc};

    use octoii_runtime::profile::CredentialStore;

    pub(crate) async fn run(
        directory: &Path,
        credentials: Arc<dyn CredentialStore>,
    ) -> crate::Result<()> {
        let profile = octoii_runtime::LocalProfile::init(directory, credentials).await?;
        println!("{}", hex::encode(profile.device_id().to_ed25519_bytes()));
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::run;
