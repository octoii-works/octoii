use std::path::Path;

pub(crate) async fn run(directory: &Path) -> crate::Result<()> {
    let profile = octoii_runtime::LocalProfile::init(directory).await?;
    println!("{}", hex::encode(profile.device_id().0));
    Ok(())
}
