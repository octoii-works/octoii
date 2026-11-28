use std::path::Path;

use octoii_client::DeviceId;
use octoii_runtime::LocalProfile;

use crate::Result;

pub(crate) async fn run(directory: &Path) -> Result<()> {
    let profile = LocalProfile::init(directory).await?;
    println!("{}", hex::encode(profile.device_id().0));
    Ok(())
}

pub(crate) fn request_device(directory: &Path, name: String) -> Result<()> {
    let request = LocalProfile::device_request(directory, name)?;
    println!("{}", serde_json::to_string(&request)?);
    Ok(())
}

pub(crate) async fn join_device(directory: &Path, grant: &Path, authority: DeviceId) -> Result<()> {
    let grant = serde_json::from_slice(&std::fs::read(grant)?)?;
    let profile = LocalProfile::join(directory, grant, authority).await?;
    println!("{}", hex::encode(profile.device_id().0));
    Ok(())
}
