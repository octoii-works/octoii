//! Verified release transfer on the existing authenticated execution tunnel.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use bytes::Bytes;
use octoii_protocol::release::{DAEMON_EXECUTABLE, DAEMON_MANIFEST};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use {
    octoii_core::{GateError, HostId, ProcHost},
    octoii_protocol::peer::PeerUpgradeResult,
};

use crate::{
    exec::{ProcManager, Result},
    peer_mesh::transport::{ExecConnection, ExecEndpoint},
    release::{ReleaseManifest, build_version, local_target},
    store::host_error,
};

pub(crate) const RELEASE_TAG: &[u8] = b"octoii/exec/v1/release\0";
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);
const RESTART_TIMEOUT: Duration = Duration::from_secs(20);
const CHUNK_SIZE: usize = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PeerUpgrade {
    pub(crate) host: HostId,
    pub(crate) manifest: ReleaseManifest,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Version,
    Install {
        target: HostId,
        manifest: ReleaseManifest,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Version([u32; 3]),
    Ready,
    Installed,
    Rejected,
}

pub(crate) fn peer_release(
    profile_root: &Path,
    profile: &octoii_core::HostProfile,
) -> Result<PeerUpgrade> {
    let platform = format!("{}-{}", profile.arch, profile.os);
    let package = package_path(profile_root, &platform).map_err(host_error)?;
    let manifest =
        ReleaseManifest::read(File::open(package.join(DAEMON_MANIFEST)).map_err(host_error)?)
            .map_err(host_error)?;
    manifest.verify(&platform, None).map_err(host_error)?;
    let binary = std::fs::symlink_metadata(package.join(DAEMON_EXECUTABLE)).map_err(host_error)?;
    if !binary.is_file() || binary.len() != manifest.size {
        return Err(host_error(
            "The staged release binary does not match the signed manifest size",
        ));
    }
    Ok(PeerUpgrade {
        host: profile.host_id,
        manifest,
    })
}

impl ProcManager {
    pub(super) async fn prepare_upgrades(
        &self,
        selection: Option<ProcHost>,
    ) -> Result<Vec<PeerUpgrade>> {
        let (root, local, selected) = {
            let state = self.state.clone();
            state.ensure_writer()?;
            let selected = selection
                .map(|selection| match selection {
                    ProcHost::Id(host) => Ok(host),
                    ProcHost::Name(name) => state
                        .host_directory
                        .get()
                        .resolve(&name)
                        .map_err(|_| GateError::UnknownHost),
                })
                .transpose()?;
            (state.profile_root.clone(), state.kernel.host(), selected)
        };
        let peers = self.host_profiles().await?;
        tokio::task::spawn_blocking(move || {
            let upgrades = peers
                .iter()
                .filter(|profile| {
                    profile.host_id != local && selected.is_none_or(|host| profile.host_id == host)
                })
                .map(|profile| peer_release(&root, profile))
                .collect::<Result<Vec<_>>>()?;
            if upgrades.is_empty() {
                return Err(GateError::UnknownHost.into());
            }
            Ok(upgrades)
        })
        .await
        .map_err(host_error)?
    }

    pub(crate) fn release_restart(&self) -> watch::Receiver<()> {
        self.release_restart.subscribe()
    }

    pub(super) async fn upgrade_peers(&self, releases: Vec<PeerUpgrade>) -> Vec<PeerUpgradeResult> {
        let root = self.state.clone().profile_root.clone();
        let mut results = Vec::with_capacity(releases.len());
        for release in releases {
            let result = self.push_release(&root, &release).await;
            results.push(PeerUpgradeResult {
                host: release.host,
                version: release.manifest.version,
                error: result.err().map(|error| error.to_string()),
            });
        }
        results
    }

    async fn push_release(&self, root: &Path, release: &PeerUpgrade) -> Result<()> {
        let endpoint = self.exec_endpoint().ok_or(GateError::UnknownHost)?;
        let path = package_path(root, &release.manifest.target)
            .map_err(host_error)?
            .join(DAEMON_EXECUTABLE);
        let manifest = release.manifest.clone();
        let binary = tokio::task::spawn_blocking(move || {
            manifest
                .verify(&manifest.target, None)?
                .stage_transfer(File::open(path)?)
        })
        .await
        .map_err(host_error)?
        .map_err(host_error)?;

        tokio::time::timeout(TRANSFER_TIMEOUT, send_binary(endpoint, release, binary))
            .await
            .map_err(host_error)??;
        tokio::time::timeout(RESTART_TIMEOUT, async {
            loop {
                let probe = tokio::time::timeout(Duration::from_secs(3), async {
                    let mut connection = endpoint.dial(release.host).await.map_err(host_error)?;
                    send_request(&mut connection, Request::Version).await?;
                    receive(&mut connection).await
                }).await;
                if matches!(probe, Ok(Ok(Reply::Version(version))) if version == release.manifest.version) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }).await.map_err(|_| host_error("verified release installed, but restart was not confirmed"))?
    }

    pub(crate) async fn serve_release(
        &self,
        mut connection: ExecConnection,
        wire: &[u8],
    ) -> io::Result<()> {
        if wire.len() > 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized release request",
            ));
        }
        let (request, rest) = postcard::take_from_bytes(wire).map_err(io::Error::other)?;
        if !rest.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid release request",
            ));
        }
        match request {
            Request::Version => {
                send_reply(&mut connection, &Reply::Version(build_version()?)).await?;
                let _ = tokio::time::timeout(Duration::from_secs(3), connection.recv()).await;
                Ok(())
            }
            Request::Install { target, manifest } => {
                let local = self.state.clone().kernel.host();
                if target != local {
                    return send_reply(&mut connection, &Reply::Rejected).await;
                }
                let Ok(_permit) = self.release_install.try_lock() else {
                    return send_reply(&mut connection, &Reply::Rejected).await;
                };
                let result =
                    tokio::time::timeout(TRANSFER_TIMEOUT, install(&mut connection, manifest))
                        .await;
                match result {
                    Ok(Ok(())) => {
                        let response = send_reply(&mut connection, &Reply::Installed).await;
                        if response.is_ok() {
                            let _ = tokio::time::timeout(Duration::from_secs(3), connection.recv())
                                .await;
                        }
                        self.release_restart.send_replace(());
                        response
                    }
                    outcome => {
                        tracing::warn!(?outcome, "remote release was rejected before replacement");
                        send_reply(&mut connection, &Reply::Rejected).await?;
                        let _ =
                            tokio::time::timeout(Duration::from_secs(3), connection.recv()).await;
                        Ok(())
                    }
                }
            }
        }
    }
}

fn package_path(root: &Path, platform: &str) -> io::Result<PathBuf> {
    match platform {
        "aarch64-macos" | "x86_64-macos" | "aarch64-linux" | "x86_64-linux" => {
            Ok(root.join("releases").join(platform))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported release platform",
        )),
    }
}

async fn send_binary(
    endpoint: &ExecEndpoint,
    release: &PeerUpgrade,
    mut binary: File,
) -> Result<()> {
    let mut connection = endpoint.dial(release.host).await.map_err(host_error)?;
    send_request(
        &mut connection,
        Request::Install {
            target: release.host,
            manifest: release.manifest.clone(),
        },
    )
    .await?;
    if !matches!(receive(&mut connection).await?, Reply::Ready) {
        return Err(host_error("peer rejected the release manifest"));
    }
    let mut chunk = vec![0; CHUNK_SIZE];
    loop {
        let n = binary.read(&mut chunk).map_err(host_error)?;
        if n == 0 {
            break;
        }
        connection
            .send(Bytes::copy_from_slice(&chunk[..n]))
            .await
            .map_err(host_error)?;
    }
    if !matches!(receive(&mut connection).await?, Reply::Installed) {
        return Err(host_error("peer rejected the verified release transfer"));
    }
    Ok(())
}

async fn install(connection: &mut ExecConnection, manifest: ReleaseManifest) -> io::Result<()> {
    let current = build_version()?;
    let verified = manifest.verify(&local_target(), Some(current))?;
    let executable = std::env::current_exe()?;
    if executable.file_name() != Some(std::ffi::OsStr::new(DAEMON_EXECUTABLE)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "running executable is not the canonical resident binary",
        ));
    }
    let mut staged = tempfile::tempfile()?;
    send_reply(connection, &Reply::Ready).await?;
    let mut remaining = manifest.size;
    while remaining > 0 {
        let frame = connection
            .recv()
            .await
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "release transfer incomplete")
            })?;
        if frame.is_empty() || frame.len() > CHUNK_SIZE || frame.len() as u64 > remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid release chunk",
            ));
        }
        staged.write_all(&frame)?;
        remaining -= frame.len() as u64;
    }
    staged.seek(SeekFrom::Start(0))?;
    verified.install_guarded(staged, &executable, || {
        connection.verify_active_grant().map_err(io::Error::other)
    })
}

async fn send_request(connection: &mut ExecConnection, request: Request) -> Result<()> {
    let mut wire = RELEASE_TAG.to_vec();
    wire.extend(postcard::to_stdvec(&request).map_err(host_error)?);
    connection.send(wire.into()).await.map_err(host_error)
}

async fn send_reply(connection: &mut ExecConnection, reply: &Reply) -> io::Result<()> {
    let wire = postcard::to_stdvec(reply).map_err(io::Error::other)?;
    connection.send(wire.into()).await.map_err(io::Error::other)
}

async fn receive(connection: &mut ExecConnection) -> Result<Reply> {
    let wire = connection
        .recv()
        .await
        .map_err(host_error)?
        .ok_or_else(|| host_error("peer closed the release stream"))?;
    if wire.len() > 32 {
        return Err(host_error("invalid release response"));
    }
    postcard::from_bytes(&wire).map_err(host_error)
}
