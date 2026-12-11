use std::{
    env,
    error::Error,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

const ARCHIVE: &str = "OCTOII_STATIC_SIPHON_ARCHIVE";
const PIN: &str = "OCTOII_STATIC_SIPHON_SHA256";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rustc-check-cfg=cfg(siphon_packaged_static)");
    println!("cargo::rerun-if-env-changed={ARCHIVE}");
    println!("cargo::rerun-if-env-changed={PIN}");
    if env::var_os("CARGO_FEATURE_NATIVE").is_none() {
        return Ok(());
    }
    let (archive, pin) = match (env::var_os(ARCHIVE), env::var_os(PIN)) {
        (None, None) => return Ok(()),
        (Some(archive), Some(pin)) => (PathBuf::from(archive), pin),
        _ => return Err(format!("{ARCHIVE} and {PIN} must be provided together").into()),
    };
    let target_os = env::var("CARGO_CFG_TARGET_OS")?;
    if !matches!(target_os.as_str(), "linux" | "macos" | "ios" | "windows") {
        return Err(
            "packaged static Siphon archives require a Linux, macOS, iOS, or Windows target".into(),
        );
    }
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let archive_name = if target_os == "windows" && target_env == "msvc" {
        "siphon_pack.lib"
    } else {
        "libsiphon_pack.a"
    };

    let mut digest = [0; 32];
    let pin = pin.to_str().ok_or("invalid Siphon archive SHA-256 pin")?;
    hex::decode_to_slice(pin, &mut digest)
        .map_err(|_| format!("{PIN} must be an exact 64-digit hexadecimal SHA-256 pin"))?;
    let path = archive
        .to_str()
        .filter(|path| !path.is_empty() && !path.contains(['\n', '\r']))
        .ok_or("invalid Siphon archive path")?;
    println!("cargo::rerun-if-changed={path}");

    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?);
    stage_archive(&archive, digest, &out, archive_name)?;
    println!("cargo::rustc-link-search=native={}", out.display());
    println!("cargo::rustc-link-lib=static=siphon_pack");
    println!("cargo::rustc-cfg=siphon_packaged_static");
    Ok(())
}

fn stage_archive(path: &Path, digest: [u8; 32], out: &Path, archive_name: &str) -> io::Result<()> {
    if !path.metadata()?.is_file() {
        return Err(invalid_archive());
    }
    let mut source = File::open(path)?;
    if !source.metadata()?.is_file() {
        return Err(invalid_archive());
    }
    let mut copy = tempfile::NamedTempFile::new_in(out)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        copy.write_all(&buffer[..count])?;
    }
    if <[u8; 32]>::from(hasher.finalize()) != digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Siphon archive SHA-256 does not match",
        ));
    }
    validate_archive(copy.as_file_mut())?;
    copy.persist(out.join(archive_name))?;
    Ok(())
}

fn validate_archive(archive: &mut File) -> io::Result<()> {
    const MAGIC: &[u8; 8] = b"!<arch>\n";
    let length = archive.metadata()?.len();
    archive.rewind()?;
    let mut magic = [0; MAGIC.len()];
    if length <= MAGIC.len() as u64 || archive.read_exact(&mut magic).is_err() || &magic != MAGIC {
        return Err(invalid_archive());
    }

    let mut header = [0_u8; 60];
    while archive.stream_position()? < length {
        archive
            .read_exact(&mut header)
            .map_err(|_| invalid_archive())?;
        if &header[58..] != b"`\n" {
            return Err(invalid_archive());
        }
        let size: u64 = std::str::from_utf8(&header[48..58])
            .ok()
            .map(str::trim_ascii_end)
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse().ok())
            .ok_or_else(invalid_archive)?;
        let next = archive
            .stream_position()?
            .checked_add(size.next_multiple_of(2))
            .filter(|next| *next <= length)
            .ok_or_else(invalid_archive)?;
        archive.seek(SeekFrom::Start(next))?;
    }
    Ok(())
}

fn invalid_archive() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Siphon static archive")
}
