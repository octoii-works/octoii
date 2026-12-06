//! Derive a path-independent Memory scope with read-only Git inspection.

use std::{net::Ipv6Addr, path::Path, process::Stdio, time::Duration};

use octoii_core::memory::RepoFingerprint;
use tokio::{io::AsyncReadExt, time::timeout};

use super::worktrees::git;

pub(super) async fn fingerprint(root: &Path) -> Option<RepoFingerprint> {
    let loaded = git_output(root, &["rev-parse", "--show-toplevel"]).await?;
    if Path::new(loaded.trim_end_matches('\n')) != root {
        return None;
    }
    let remote = git_output(
        root,
        &[
            "config",
            "--local",
            "--no-includes",
            "--get-all",
            "remote.origin.url",
        ],
    )
    .await;
    if let Some(remote) = remote.as_deref().and_then(normalized_origin) {
        return Some(hash(b"remote", &remote));
    }
    if git_output(root, &["rev-parse", "--is-shallow-repository"])
        .await?
        .trim_end_matches('\n')
        != "false"
    {
        return None;
    }
    let roots = git_output(root, &["rev-list", "--max-parents=0", "HEAD"]).await?;
    let mut roots = roots.lines();
    let first = roots.next()?;
    if roots.next().is_some()
        || !matches!(first.len(), 40 | 64)
        || !first.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(hash(b"root", &first.to_ascii_lowercase()))
}

fn hash(kind: &[u8], data: &str) -> RepoFingerprint {
    let mut hasher = blake3::Hasher::new_derive_key("octoii memory repo fingerprint v1");
    hasher.update(kind);
    hasher.update(b"\0");
    hasher.update(data.as_bytes());
    RepoFingerprint(*hasher.finalize().as_bytes())
}

async fn git_output(root: &Path, args: &[&str]) -> Option<String> {
    const LIMIT: u64 = 4096;
    timeout(Duration::from_secs(2), async {
        let mut child = git(root, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() > LIMIT as usize || !child.wait().await.ok()?.success() {
            return None;
        }
        String::from_utf8(bytes).ok()
    })
    .await
    .ok()?
}

fn normalized_origin(value: &str) -> Option<String> {
    let value = value.trim_end_matches('\n');
    if value.is_empty()
        || value.contains(|character: char| character.is_whitespace() || character.is_control())
    {
        return None;
    }
    let (authority, path, port_default) = if let Some((scheme, rest)) = value.split_once("://") {
        let default = match scheme.to_ascii_lowercase().as_str() {
            "https" => 443,
            "http" => 80,
            "ssh" => 22,
            "git" => 9418,
            _ => return None,
        };
        let (host, path) = rest.split_once('/')?;
        (host, path, Some(default))
    } else {
        if value.starts_with('/') || value.starts_with('.') || value.contains('\\') {
            return None;
        }
        let (host, path) = if let Some((host, path)) = value.split_once("]:") {
            (&value[..host.len() + 1], path)
        } else {
            value.split_once(':')?
        };
        (host, path, Some(22))
    };
    let host = normalized_host(authority, port_default)?;
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if path.is_empty()
        || path.contains(['?', '#', '\\', '%'])
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    Some(format!("{host}/{path}"))
}

fn normalized_host(authority: &str, default_port: Option<u16>) -> Option<String> {
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (mut host, port) = if let Some(literal) = authority.strip_prefix('[') {
        let (ip, suffix) = literal.split_once(']')?;
        let ip: Ipv6Addr = ip.parse().ok()?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':')?)
        };
        (format!("[{ip}]"), port)
    } else {
        let (name, port) = authority
            .rsplit_once(':')
            .map_or((authority, None), |(name, port)| (name, Some(port)));
        let name = name.trim_end_matches('.');
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
        {
            return None;
        }
        (name.to_ascii_lowercase(), port)
    };
    if let Some(port) = port {
        let port: u16 = port.parse().ok()?;
        if port == 0 {
            return None;
        }
        if Some(port) != default_port {
            use std::fmt::Write;
            let _ = write!(host, ":{port}");
        }
    }
    Some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_transport_and_discards_url_credentials() {
        for remote in [
            "HTTPS://token@Git.Example:443/group/code.git",
            "git@git.example:group/code",
            "ssh://git@GIT.EXAMPLE:22/group/code.git/",
        ] {
            assert_eq!(
                normalized_origin(remote).as_deref(),
                Some("git.example/group/code")
            );
        }
        assert_eq!(
            normalized_origin("ssh://git@git.example:2222/group/code").as_deref(),
            Some("git.example:2222/group/code")
        );
        assert!(normalized_origin("../checkout").is_none());
        assert!(normalized_origin("https://git.example/group/code?token=secret").is_none());
        assert!(normalized_origin("git@elsewhere:a/x\ngit@somewhere:b/y").is_none());
        assert_eq!(
            normalized_origin("user@[fd00::1]:org/project.git"),
            normalized_origin("ssh://user@[fd00::0001]:22/org/project")
        );
    }
}
