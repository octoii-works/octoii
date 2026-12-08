//! Signed first installation over an explicitly authorized SSH connection.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    net::Ipv6Addr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    process::{Command, Stdio},
};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;
use {
    octoii_core::AccessMode,
    octoii_protocol::peer::{PeerReply, PeerStep},
};

use crate::release::{Artifact, ReleaseManifest, VerifiedRelease};
use octoii_protocol::{
    peer::HostPublication,
    release::{CLI_EXECUTABLE, CLI_MANIFEST, DAEMON_EXECUTABLE, DAEMON_MANIFEST},
};

const TARGETS: [&str; 2] = ["aarch64-linux", "x86_64-linux"];
const MAX_REPLY: u64 = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshTarget {
    user: String,
    host: String,
    port: u16,
}

impl SshTarget {
    pub fn parse(value: &str) -> io::Result<Self> {
        let invalid = || invalid("expected an SSH address of the form ssh://user@host[:port]");
        if value.len() > 512 {
            return Err(invalid());
        }
        let (user, endpoint) = value
            .strip_prefix("ssh://")
            .and_then(|url| url.split_once('@'))
            .ok_or_else(invalid)?;
        if !user
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || !user
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        {
            return Err(invalid());
        }
        let (host, port) = if let Some(endpoint) = endpoint.strip_prefix('[') {
            let (host, suffix) = endpoint.split_once(']').ok_or_else(invalid)?;
            let host = host.parse::<Ipv6Addr>().map_err(|_| invalid())?.to_string();
            let port = if suffix.is_empty() {
                None
            } else {
                Some(suffix.strip_prefix(':').ok_or_else(invalid)?)
            };
            (host, port)
        } else {
            let (host, port) = endpoint
                .split_once(':')
                .map_or((endpoint, None), |(host, port)| (host, Some(port)));
            let valid_label = |label: &str| {
                (1..=63).contains(&label.len())
                    && label.as_bytes()[0].is_ascii_alphanumeric()
                    && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            };
            if host.len() > 253 || !host.split('.').all(valid_label) {
                return Err(invalid());
            }
            (host.to_owned(), port)
        };
        let port = if let Some(port) = port {
            if !port.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid());
            }
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(invalid)?
        } else {
            22
        };
        Ok(Self {
            user: user.into(),
            host,
            port,
        })
    }
}

impl std::fmt::Display for SshTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "ssh://{}@[{}]:{}", self.user, self.host, self.port)
        } else {
            write!(f, "ssh://{}@{}:{}", self.user, self.host, self.port)
        }
    }
}

/// An approval binds both the exact SSH address and the approved signed packages.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapPlan {
    target: String,
    packages: Vec<BootstrapPackage>,
    unlock: Unlock,
    publication: HostPublication,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BootstrapPackage {
    cli: ReleaseManifest,
    daemon: ReleaseManifest,
}

struct VerifiedPackage<'a> {
    cli: VerifiedRelease<'a>,
    daemon: VerifiedRelease<'a>,
}

impl BootstrapPackage {
    fn check_version(&self) -> io::Result<()> {
        if self.cli.version != self.daemon.version {
            return Err(invalid("CLI and daemon release versions differ"));
        }
        Ok(())
    }

    fn verify(&self, target: &str) -> io::Result<VerifiedPackage<'_>> {
        self.check_version()?;
        Ok(VerifiedPackage {
            cli: self.cli.verify_artifact(Artifact::Cli, target, None)?,
            daemon: self.daemon.verify(target, None)?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Unlock {
    Systemd,
    Manual,
}

impl BootstrapPlan {
    /// Prepares approval data without opening an SSH connection.
    pub fn prepare(
        target: &str,
        releases: &Path,
        manual_unlock: bool,
        name: Option<String>,
        ceiling: Option<AccessMode>,
    ) -> io::Result<Self> {
        let target = SshTarget::parse(target)?;
        let publication = HostPublication { name, ceiling };
        publication.validate()?;
        let mut packages = Vec::new();
        for arch in TARGETS {
            let directory = releases.join(arch);
            let daemon = match owned_file(&directory.join(DAEMON_MANIFEST)) {
                Ok(file) => ReleaseManifest::read(file)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let cli = ReleaseManifest::read(owned_file(&directory.join(CLI_MANIFEST))?)?;
            let package = BootstrapPackage { cli, daemon };
            package.verify(arch)?;
            packages.push(package);
        }
        if packages.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no signed Linux release packages are available",
            ));
        }
        Ok(Self {
            target: target.to_string(),
            packages,
            unlock: if manual_unlock {
                Unlock::Manual
            } else {
                Unlock::Systemd
            },
            publication,
        })
    }

    pub fn review_summary(&self) -> String {
        let packages = self
            .packages
            .iter()
            .map(|package| {
                let [major, minor, patch] = package.daemon.version;
                format!(
                    "{} {major}.{minor}.{patch}\n{CLI_EXECUTABLE} SHA-256 {}\n{DAEMON_EXECUTABLE} SHA-256 {}",
                    package.daemon.target,
                    hex::encode(package.cli.sha256),
                    hex::encode(package.daemon.sha256),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let unlock = match self.unlock {
            Unlock::Systemd => "Store a systemd-encrypted service credential",
            Unlock::Manual => "Unlock the daemon over SSH for this run",
        };
        let name = self
            .publication
            .name
            .as_deref()
            .unwrap_or("generated from the Host identity");
        let ceiling = self
            .publication
            .ceiling
            .map_or_else(|| "Host default".into(), |mode| format!("{mode:?}"));
        format!(
            "Install on {} and create an enrollment invitation with no workspace grants\nHost name {name}\nWorkspace grant ceiling {ceiling}\n{unlock}\n{packages}",
            self.target
        )
    }

    /// Called only after human authorization for this prepared plan.
    /// The blocking SSH transfer belongs on the daemon's blocking executor.
    pub fn install(&self, releases: &Path) -> io::Result<PeerReply> {
        let target = SshTarget::parse(&self.target)?;
        self.publication.validate()?;
        let mut ssh = OpenSsh;
        let arch = probe(&mut ssh, &target)?;
        let package = self
            .packages
            .iter()
            .find(|item| item.daemon.target == arch)
            .ok_or_else(|| invalid("the SSH host architecture has no approved release package"))?
            .verify(arch)?;
        let directory = releases.join(arch);
        let cli = owned_file(&directory.join(CLI_EXECUTABLE))?;
        let daemon = owned_file(&directory.join(DAEMON_EXECUTABLE))?;
        install_verified(
            &mut ssh,
            &target,
            &package,
            [cli, daemon],
            self.unlock,
            &self.publication,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Probe,
    Upload,
    Initialize(Unlock),
    InstallService(Unlock),
    UnlockService,
    Invite,
}

impl Step {
    fn program(self) -> &'static str {
        match self {
            Self::Probe => "exec /usr/bin/uname -sm",
            Self::Upload => include_str!("bootstrap/receive.sh"),
            Self::Initialize(Unlock::Systemd) => {
                r#"exec "$HOME/.local/bin/octoii" --data-dir "$HOME/.octoii" init --unlock-key-stdin --host-publication-stdin --seal-service-key"#
            }
            Self::Initialize(Unlock::Manual) => {
                r#"exec "$HOME/.local/bin/octoii" --data-dir "$HOME/.octoii" init --unlock-key-stdin --host-publication-stdin"#
            }
            Self::InstallService(Unlock::Systemd) => {
                r#"exec "$HOME/.local/bin/octoii" --data-dir "$HOME/.octoii" daemon install --unlock-key-stdin"#
            }
            Self::InstallService(Unlock::Manual) => {
                r#"exec "$HOME/.local/bin/octoii" --data-dir "$HOME/.octoii" daemon install --manual-unlock"#
            }
            Self::UnlockService => {
                r#"until [ -S "$HOME/.octoii/daemon-unlock.sock" ]; do sleep 0.1; done
exec "$HOME/.local/bin/octoii" --data-dir "$HOME/.octoii" daemon unlock --unlock-key-stdin"#
            }
            Self::Invite => {
                // Wait for the resident before running a CLI that can launch a daemon.
                r#"until [ -S "$HOME/.octoii/octoii.sock" ]; do sleep 0.1; done
exec "$HOME/.local/bin/octoii" --data-dir "$HOME/.octoii" peer invite --ceiling read-only"#
            }
        }
    }

    fn budget(self) -> &'static str {
        match self {
            Self::Probe => "10s",
            Self::Upload => "180s",
            Self::Initialize(_) | Self::InstallService(_) | Self::UnlockService | Self::Invite => {
                "60s"
            }
        }
    }
}

trait SshTransport {
    fn run(&mut self, target: &SshTarget, step: Step, input: &mut dyn Read) -> io::Result<Vec<u8>>;
}

struct OpenSsh;

impl OpenSsh {
    fn command(target: &SshTarget, step: Step) -> Command {
        // The SSH protocol executes a command string on the receiver. Only
        // immutable programs enter it; data travels on encrypted stdin.
        let preamble = "PATH=/usr/bin:/bin\nexport PATH\numask 077\n\
            unset OCTOII_HOME OCTOII_SOCK OCTOII_TOKEN \
            OCTOII_PROC_ID OCTOII_SESSION_ID OCTOII_SIPHON_LOCK";
        let program = format!("{preamble}\n{}", step.program()).replace('\'', "'\\''");
        let command = format!(
            "exec /usr/bin/timeout -k 5s {} /bin/sh -c '{}'",
            step.budget(),
            program
        );
        let mut ssh = Command::new("/usr/bin/ssh");
        ssh.env_clear()
            .args([
                "-F",
                "/dev/null",
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "CheckHostIP=no",
                "-o",
                "VerifyHostKeyDNS=no",
                "-o",
                "UpdateHostKeys=no",
                "-o",
                "CanonicalizeHostname=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "PermitLocalCommand=no",
                "-o",
                "ProxyCommand=none",
                "-o",
                "ProxyJump=none",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=5",
                "-o",
                "ServerAliveCountMax=2",
                "-l",
                &target.user,
                "-p",
                &target.port.to_string(),
                "--",
                &target.host,
            ])
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        ssh
    }
}

impl SshTransport for OpenSsh {
    fn run(&mut self, target: &SshTarget, step: Step, input: &mut dyn Read) -> io::Result<Vec<u8>> {
        let mut child = Self::command(target, step).spawn()?;
        let mut stdin = child.stdin.take().expect("piped SSH input requested");
        let stdout = child.stdout.take().expect("piped SSH output requested");
        std::thread::scope(|scope| {
            let read = scope.spawn(move || {
                let mut reply = Vec::new();
                stdout.take(MAX_REPLY + 1).read_to_end(&mut reply)?;
                Ok::<_, io::Error>(reply)
            });
            let written = io::copy(input, &mut stdin);
            drop(stdin);
            if written.is_err() {
                let _ = child.kill();
            }
            let status = child.wait()?;
            let reply = read
                .join()
                .map_err(|_| io::Error::other("SSH output reader failed"))??;
            written?;
            if !status.success() {
                return Err(io::Error::other(format!(
                    "SSH bootstrap {step:?} failed ({status})"
                )));
            }
            if reply.len() as u64 > MAX_REPLY {
                return Err(invalid("SSH bootstrap reply exceeds its limit"));
            }
            Ok(reply)
        })
    }
}

fn probe(ssh: &mut impl SshTransport, target: &SshTarget) -> io::Result<&'static str> {
    let reply = ssh.run(target, Step::Probe, &mut io::empty())?;
    match reply.strip_suffix(b"\n").unwrap_or(&reply) {
        b"Linux aarch64" => Ok(TARGETS[0]),
        b"Linux x86_64" => Ok(TARGETS[1]),
        _ => Err(invalid("expected a Linux aarch64 or x86_64 SSH host")),
    }
}

fn install_verified(
    ssh: &mut impl SshTransport,
    target: &SshTarget,
    package: &VerifiedPackage<'_>,
    [cli, daemon]: [impl Read; 2],
    unlock: Unlock,
    publication: &HostPublication,
) -> io::Result<PeerReply> {
    let cli = package.cli.stage_transfer(cli)?;
    let daemon = package.daemon.stage_transfer(daemon)?;
    let cli_manifest = package.cli.manifest();
    let daemon_manifest = package.daemon.manifest();
    let header = format!(
        "{}\n{}\n{}\n{}\n",
        hex::encode(cli_manifest.sha256),
        cli_manifest.size,
        hex::encode(daemon_manifest.sha256),
        daemon_manifest.size,
    );
    ssh.run(
        target,
        Step::Upload,
        &mut header.as_bytes().chain(cli).chain(daemon),
    )?;

    let mut key = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng.fill_bytes(key.as_mut());
    let mut encoded = Zeroizing::new([0u8; 65]);
    hex::encode_to_slice(key.as_ref(), &mut encoded[..64]).map_err(io::Error::other)?;
    encoded[64] = b'\n';
    let mut header = serde_json::to_vec(publication).map_err(io::Error::other)?;
    header.push(b'\n');
    ssh.run(
        target,
        Step::Initialize(unlock),
        &mut header.as_slice().chain(&encoded[..]),
    )?;
    match unlock {
        Unlock::Systemd => {
            ssh.run(target, Step::InstallService(unlock), &mut &encoded[..])?;
        }
        Unlock::Manual => {
            ssh.run(target, Step::InstallService(unlock), &mut io::empty())?;
            ssh.run(target, Step::UnlockService, &mut &encoded[..])?;
        }
    }
    let reply = ssh.run(target, Step::Invite, &mut io::empty())?;
    let enrollment = serde_json::from_slice::<PeerReply>(&reply)
        .map_err(|_| invalid("SSH host did not return a peer invite"))?;
    if !matches!(&enrollment, PeerReply::Exchange { step: PeerStep::ShareInvite, peer: None, token: Some(token), sas: None } if crate::peer_mesh::pairing::is_invite(token).unwrap_or(false))
    {
        return Err(invalid(
            "SSH host did not return a signed enrollment invite",
        ));
    }
    Ok(enrollment)
}

fn owned_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o022 != 0
    {
        return Err(invalid("release input is not an owned regular file"));
    }
    Ok(file)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use octoii_core::{AccessMode, EndpointCandidate, HostContact, HostId, HostProfile};
    use octoii_e2ee::XWingSecretKey;
    use sha2::{Digest, Sha256};

    const CLI_BINARY: &[u8] = b"the signed Linux CLI fixture";
    const DAEMON_BINARY: &[u8] = b"the signed Linux resident fixture";

    fn signed_release() -> (SigningKey, BootstrapPackage) {
        let key = SigningKey::from_bytes(&[61; 32]);
        let sign = |artifact, binary: &[u8]| {
            let mut manifest = ReleaseManifest {
                version: [1, 2, 3],
                target: TARGETS[0].into(),
                size: binary.len() as u64,
                sha256: Sha256::digest(binary).into(),
                signature: [[0; 32]; 2],
            };
            let transcript = manifest.signed_bytes(artifact).unwrap();
            manifest
                .signature
                .as_flattened_mut()
                .copy_from_slice(&key.sign(&transcript).to_bytes());
            manifest
        };
        let package = BootstrapPackage {
            cli: sign(Artifact::Cli, CLI_BINARY),
            daemon: sign(Artifact::Daemon, DAEMON_BINARY),
        };
        (key, package)
    }

    fn verify_fixture<'a>(
        key: &SigningKey,
        package: &'a BootstrapPackage,
    ) -> io::Result<VerifiedPackage<'a>> {
        package.check_version()?;
        let public = key.verifying_key();
        Ok(VerifiedPackage {
            cli: package
                .cli
                .verify_with(&public, Artifact::Cli, TARGETS[0], None)?,
            daemon: package
                .daemon
                .verify_with(&public, Artifact::Daemon, TARGETS[0], None)?,
        })
    }

    fn invite() -> PeerReply {
        let signer = SigningKey::from_bytes(&[62; 32]);
        let host_id = HostId::from_verifying_key(&signer.verifying_key());
        let profile = HostProfile {
            host_id,
            name: "fixture".into(),
            os: "linux".into(),
            arch: "aarch64".into(),
            tags: vec![],
            repos: vec![],
            online: true,
            ceiling: AccessMode::ReadOnly,
            updated_at_ms: 0,
        };
        let contact = HostContact::sign(
            profile,
            vec![EndpointCandidate::Lan("127.0.0.1:4455".parse().unwrap())],
            None,
            false,
            1_000,
            &signer,
        )
        .unwrap();
        let agreement = XWingSecretKey::from_seed(&[51; XWingSecretKey::SEED_LEN])
            .unwrap()
            .public_key();
        crate::peer_mesh::pairing::Pairing::new(signer, agreement)
            .invite(contact, vec![], 1_000)
            .unwrap()
    }

    struct Fixture {
        steps: Vec<Step>,
        enrollment: PeerReply,
        key: Zeroizing<Vec<u8>>,
        publication: Option<HostPublication>,
    }

    impl Fixture {
        fn new(enrollment: PeerReply) -> Self {
            Self {
                steps: Vec::new(),
                enrollment,
                key: Zeroizing::new(Vec::new()),
                publication: None,
            }
        }
    }

    impl SshTransport for Fixture {
        fn run(
            &mut self,
            target: &SshTarget,
            step: Step,
            input: &mut dyn Read,
        ) -> io::Result<Vec<u8>> {
            assert_eq!(target.to_string(), "ssh://operator@test.invalid:2202");
            self.steps.push(step);
            let mut bytes = Zeroizing::new(Vec::new());
            input.read_to_end(&mut bytes)?;
            match step {
                Step::Probe => {
                    assert!(bytes.is_empty());
                    return Ok(b"Linux aarch64\n".to_vec());
                }
                Step::Upload => {
                    let mut lines = bytes.splitn(5, |byte| *byte == b'\n');
                    for binary in [CLI_BINARY, DAEMON_BINARY] {
                        assert_eq!(
                            lines.next().unwrap(),
                            hex::encode(Sha256::digest(binary)).as_bytes()
                        );
                        assert_eq!(lines.next().unwrap(), binary.len().to_string().as_bytes());
                    }
                    assert_eq!(lines.next().unwrap(), [CLI_BINARY, DAEMON_BINARY].concat());
                }
                Step::Initialize(_) => {
                    let newline = bytes.iter().position(|&byte| byte == b'\n').unwrap();
                    self.publication =
                        Some(serde_json::from_slice(&bytes[..newline]).map_err(io::Error::other)?);
                    let key = &bytes[newline + 1..];
                    assert_eq!(key.len(), 65);
                    assert!(key[..64].iter().all(u8::is_ascii_hexdigit));
                    assert_eq!(key[64], b'\n');
                    self.key = Zeroizing::new(key.to_vec());
                }
                Step::InstallService(Unlock::Systemd) | Step::UnlockService => {
                    assert!(bytes == self.key);
                }
                Step::InstallService(Unlock::Manual) => assert!(bytes.is_empty()),
                Step::Invite => {
                    assert!(bytes.is_empty());
                    return serde_json::to_vec(&self.enrollment).map_err(io::Error::other);
                }
            }
            Ok(Vec::new())
        }
    }

    #[test]
    fn ssh_addresses_reject_passwords_commands_extra_urls_and_ambiguous_hosts() {
        for input in [
            "other://operator@host",
            "ssh://host",
            "ssh://@host",
            "ssh://-operator@host",
            "ssh://operator:password@host",
            "ssh://operator@host/extra",
            "ssh://operator@host?x=1",
            "ssh://operator@host#extra",
            "ssh://operator@host:0",
            "ssh://operator@host:+22",
            "ssh://operator@host:65536",
            "ssh://operator@--option",
            "ssh://operator@fd00::1",
            "ssh://operator@[fd00::1]oops",
            "ssh://operator@host\nrun",
            "ssh://operator%40host@else",
        ] {
            assert!(SshTarget::parse(input).is_err(), "accepted {input:?}");
        }
        assert_eq!(
            SshTarget::parse("ssh://operator@host").unwrap().to_string(),
            "ssh://operator@host:22"
        );
        assert_eq!(
            SshTarget::parse("ssh://operator@[fd00::1]:2202")
                .unwrap()
                .to_string(),
            "ssh://operator@[fd00::1]:2202"
        );
    }

    #[test]
    fn commands_require_known_hosts_and_only_static_receiver_programs() {
        let target = SshTarget::parse("ssh://operator@test.invalid:2202").unwrap();
        for step in [
            Step::Probe,
            Step::Upload,
            Step::Initialize(Unlock::Systemd),
            Step::Initialize(Unlock::Manual),
            Step::InstallService(Unlock::Systemd),
            Step::InstallService(Unlock::Manual),
            Step::UnlockService,
            Step::Invite,
        ] {
            let command = OpenSsh::command(&target, step);
            let args = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect::<Vec<_>>();
            assert!(args.windows(2).any(|pair| pair == ["-F", "/dev/null"]));
            assert!(args.contains(&"StrictHostKeyChecking=yes"));
            assert!(args.contains(&"ForwardAgent=no"));
            assert!(
                args.windows(4)
                    .any(|part| part == ["-l", "operator", "-p", "2202"])
            );
            assert_eq!(args[args.len() - 2], "test.invalid");
            assert!(!args.last().unwrap().contains("test.invalid"));
            assert!(command.get_envs().next().is_none());
        }
        assert!(Step::Upload.program().contains(r#"sha256sum < "$1""#));
        assert!(
            Step::Upload
                .program()
                .contains(r#"ln -L -T -- "$daemon_stage" "$daemon""#)
        );
        assert!(
            Step::Upload
                .program()
                .contains(r#"ln -L -T -- "$cli_stage" "$cli""#)
        );
    }

    #[test]
    fn prepared_review_captures_the_exact_destination_and_package() {
        let (_, manifest) = signed_release();
        let plan = BootstrapPlan {
            target: "ssh://operator@test.invalid:2202".into(),
            packages: vec![manifest],
            unlock: Unlock::Systemd,
            publication: HostPublication {
                name: Some("vps-tokyo".into()),
                ceiling: Some(AccessMode::Auto),
            },
        };
        let approved = postcard::to_stdvec(&plan).unwrap();
        let restored: BootstrapPlan = postcard::from_bytes(&approved).unwrap();
        let summary = restored.review_summary();
        assert!(summary.contains("ssh://operator@test.invalid:2202"));
        assert!(summary.contains("aarch64-linux 1.2.3"));
        assert!(summary.contains("Host name vps-tokyo"));
        assert!(summary.contains("Workspace grant ceiling Auto"));
        assert!(summary.contains(&format!(
            "{CLI_EXECUTABLE} SHA-256 {}",
            hex::encode(plan.packages[0].cli.sha256)
        )));
        assert!(summary.contains(&format!(
            "{DAEMON_EXECUTABLE} SHA-256 {}",
            hex::encode(plan.packages[0].daemon.sha256)
        )));

        let mut another_target = plan.clone();
        another_target.target = "ssh://operator@test.invalid:2203".into();
        assert_ne!(postcard::to_stdvec(&another_target).unwrap(), approved);

        let mut manual = plan.clone();
        manual.unlock = Unlock::Manual;
        assert!(
            manual
                .review_summary()
                .contains("Unlock the daemon over SSH for this run")
        );
        assert_ne!(postcard::to_stdvec(&manual).unwrap(), approved);

        let mut renamed = plan.clone();
        renamed.publication.name = Some("vps-osaka".into());
        assert_ne!(postcard::to_stdvec(&renamed).unwrap(), approved);

        let mut raised = plan.clone();
        raised.publication.ceiling = Some(AccessMode::Full);
        assert_ne!(postcard::to_stdvec(&raised).unwrap(), approved);

        let mut another_package = plan;
        another_package.packages[0].daemon.sha256[0] ^= 1;
        assert_ne!(postcard::to_stdvec(&another_package).unwrap(), approved);
    }

    #[test]
    fn fixture_rejects_tampered_release_before_upload_and_requires_real_invite() {
        let target = SshTarget::parse("ssh://operator@test.invalid:2202").unwrap();
        let (signer, manifest) = signed_release();
        let mut altered = manifest.clone();
        altered.daemon.sha256[0] ^= 1;
        assert!(verify_fixture(&signer, &altered).is_err());
        let mut swapped = manifest.clone();
        std::mem::swap(&mut swapped.cli, &mut swapped.daemon);
        assert!(verify_fixture(&signer, &swapped).is_err());
        let mut mismatched = manifest.clone();
        mismatched.cli.version[2] += 1;
        assert!(verify_fixture(&signer, &mismatched).is_err());
        let release = verify_fixture(&signer, &manifest).unwrap();
        let enrollment = invite();
        let mut fixture = Fixture::new(enrollment.clone());
        let publication = HostPublication::default();
        assert_eq!(probe(&mut fixture, &target).unwrap(), TARGETS[0]);
        assert!(
            install_verified(
                &mut fixture,
                &target,
                &release,
                [CLI_BINARY, b"tampered".as_slice()],
                Unlock::Systemd,
                &publication,
            )
            .is_err()
        );
        assert_eq!(fixture.steps, [Step::Probe]);
        assert_eq!(
            install_verified(
                &mut fixture,
                &target,
                &release,
                [CLI_BINARY, DAEMON_BINARY],
                Unlock::Systemd,
                &publication
            )
            .unwrap(),
            enrollment
        );
        assert_eq!(
            fixture.steps,
            [
                Step::Probe,
                Step::Upload,
                Step::Initialize(Unlock::Systemd),
                Step::InstallService(Unlock::Systemd),
                Step::Invite
            ]
        );

        let mut invalid = Fixture::new(PeerReply::Exchange {
            step: PeerStep::ShareInvite,
            peer: None,
            token: Some("fabricated".into()),
            sas: None,
        });
        assert!(
            install_verified(
                &mut invalid,
                &target,
                &release,
                [CLI_BINARY, DAEMON_BINARY],
                Unlock::Systemd,
                &publication
            )
            .is_err()
        );
    }

    #[test]
    fn manual_bootstrap_delivers_the_key_to_init_and_the_unlock_socket() {
        let target = SshTarget::parse("ssh://operator@test.invalid:2202").unwrap();
        let (signer, manifest) = signed_release();
        let release = verify_fixture(&signer, &manifest).unwrap();
        let enrollment = invite();
        let mut fixture = Fixture::new(enrollment.clone());
        let publication = HostPublication {
            name: Some("vps-tokyo".into()),
            ceiling: Some(AccessMode::Auto),
        };
        assert_eq!(
            install_verified(
                &mut fixture,
                &target,
                &release,
                [CLI_BINARY, DAEMON_BINARY],
                Unlock::Manual,
                &publication
            )
            .unwrap(),
            enrollment
        );
        assert_eq!(fixture.publication, Some(publication));
        assert_eq!(
            fixture.steps,
            [
                Step::Upload,
                Step::Initialize(Unlock::Manual),
                Step::InstallService(Unlock::Manual),
                Step::UnlockService,
                Step::Invite
            ]
        );
        assert!(
            !Step::Initialize(Unlock::Manual)
                .program()
                .contains("--seal-service-key")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn receiver_verifies_both_payloads_and_preserves_preexisting_executables() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let profile = tempfile::tempdir().unwrap();
        let bin = profile.path().join(".local/bin");
        let cli = bin.join(CLI_EXECUTABLE);
        let daemon = bin.join(DAEMON_EXECUTABLE);
        let upload = |program: &str, expected_daemon: &[u8]| {
            let mut child = Command::new("/bin/sh")
                .args(["-c", program])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", profile.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let header = format!(
                "{}\n{}\n{}\n{}\n",
                hex::encode(Sha256::digest(CLI_BINARY)),
                CLI_BINARY.len(),
                hex::encode(Sha256::digest(expected_daemon)),
                DAEMON_BINARY.len(),
            );
            let mut input = header.as_bytes().chain(CLI_BINARY).chain(DAEMON_BINARY);
            let written = io::copy(&mut input, &mut child.stdin.take().unwrap());
            let success = child.wait().unwrap().success();
            if success {
                written.unwrap();
            }
            success
        };
        let receiver = Step::Upload.program();
        assert!(!upload(receiver, b"a different digest"));
        assert!(!cli.exists() && !daemon.exists());

        let existing = profile.path().join(".octoii");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(existing.join("identity"), b"existing identity").unwrap();
        assert!(!upload(receiver, DAEMON_BINARY));
        assert!(!cli.exists() && !daemon.exists());
        fs::remove_dir_all(existing).unwrap();

        let competing_cli = receiver.replace(
            r#"ln -L -T -- "$cli_stage" "$cli""#,
            r#"printf 'competing CLI' > "$cli"
ln -L -T -- "$cli_stage" "$cli""#,
        );
        assert!(!upload(&competing_cli, DAEMON_BINARY));
        assert!(!daemon.exists());
        assert_eq!(fs::read(&cli).unwrap(), b"competing CLI");
        fs::remove_file(&cli).unwrap();

        let overwritten_stage = receiver.replace(
            r#"ln -L -T -- "$daemon_stage" "$daemon""#,
            r#"mv -- "$stage/daemon" "$stage/original"
printf 'wrong staged bytes' > "$stage/daemon"
ln -L -T -- "$daemon_stage" "$daemon"
rm -- "$stage/original""#,
        );
        assert!(upload(&overwritten_stage, DAEMON_BINARY));
        assert_eq!(fs::read(&cli).unwrap(), CLI_BINARY);
        assert_eq!(fs::read(&daemon).unwrap(), DAEMON_BINARY);
        assert!(!upload(receiver, DAEMON_BINARY));
        assert_eq!(fs::read(&cli).unwrap(), CLI_BINARY);
        assert_eq!(fs::read(&daemon).unwrap(), DAEMON_BINARY);
    }
}
