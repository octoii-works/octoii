use std::path::Path;

pub(crate) async fn run(directory: &Path) -> crate::Result<()> {
    let profile = octoii_runtime::LocalProfile::init(directory).await?;
    println!("{}", hex::encode(profile.device_id().to_ed25519_bytes()));
    Ok(())
}
