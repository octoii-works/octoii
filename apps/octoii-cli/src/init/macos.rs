//! One-time provisioning of separate CLI and resident Keychain custody.

use std::{
    env,
    ffi::{CStr, CString, OsString},
    fs::{File, Metadata, OpenOptions},
    io::{self, ErrorKind, Write as _},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};

use nix::{
    errno::Errno,
    libc,
    spawn::{PosixSpawnAttr, PosixSpawnFileActions, PosixSpawnFlags, posix_spawn},
    sys::wait::{WaitStatus, waitpid},
    unistd::{Pid, geteuid, pipe},
};
use octoii_core::{HostId, secrets::Redacted};
use octoii_protocol::release::INIT_PROFILE_ENTRY;
use octoii_runtime::profile::{
    AUTHORITY_FILE, CredentialStore, IDENTITY_FILE,
    keychain::{ClientKind, prepare_profile, read_host_identity},
};
use rand::{RngCore as _, rngs::OsRng};

use crate::credentials::OsCredentialStore;

pub(crate) async fn run(directory: &Path) -> crate::Result<()> {
    let directory = directory.to_owned();
    let identity = tokio::task::spawn_blocking(move || initialize(&directory)).await??;
    println!("{}", hex::encode(identity.0));
    Ok(())
}

fn initialize(directory: &Path) -> io::Result<HostId> {
    let directory = prepare_profile(directory)?;
    let credentials = OsCredentialStore::selected();
    let slot = ClientKind::Cli.slot(&directory);
    if credentials.load(slot)?.is_none() {
        for name in [IDENTITY_FILE, AUTHORITY_FILE] {
            match directory.join(name).symlink_metadata() {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        "existing profile has no CLI provisioning record",
                    ));
                }
            }
        }
        let mut token = vec![0; 32];
        OsRng.fill_bytes(&mut token);
        credentials.store(slot, &Redacted::new(token))?;
    }
    let winner = credentials.load(slot)?.ok_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            "profile lost its CLI provisioning record",
        )
    })?;
    if !winner.with(|secret| secret.len() == 32 && secret.iter().any(|byte| *byte != 0)) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid CLI provisioning record",
        ));
    }
    invoke_initializer(&directory, winner)?;
    read_host_identity(&directory)
}

fn invoke_initializer(directory: &Path, token: Redacted<Vec<u8>>) -> io::Result<()> {
    let sibling = crate::commands::daemon_ctl::launcher()?;
    let executable = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&sibling)?;
    let metadata = executable.metadata()?;
    let current = env::current_exe()?.canonicalize()?;
    let parent = current.parent().ok_or_else(untrusted_initializer)?;
    let parent_metadata = parent.metadata()?;
    let user = geteuid().as_raw();
    if sibling.parent() != Some(parent)
        || !metadata.is_file()
        || metadata.uid() != current.metadata()?.uid()
        || !trusted_mode(&metadata, user)
        || !trusted_mode(&parent_metadata, user)
        || !same_file(&metadata, &sibling.symlink_metadata()?)
    {
        return Err(untrusted_initializer());
    }

    let (read, write) = pipe()?;
    let stdout = OpenOptions::new().write(true).open("/dev/null")?;
    let mut actions = PosixSpawnFileActions::init()?;
    actions.add_dup2(read.as_raw_fd(), libc::STDIN_FILENO)?;
    actions.add_dup2(stdout.as_raw_fd(), libc::STDOUT_FILENO)?;
    actions.add_dup2(libc::STDERR_FILENO, libc::STDERR_FILENO)?;
    let mut spawn = PosixSpawnAttr::init()?;
    spawn.set_flags(PosixSpawnFlags::from_bits_retain(
        libc::POSIX_SPAWN_CLOEXEC_DEFAULT,
    ))?;
    let argv = [
        c_string(sibling.as_os_str().as_bytes())?,
        c_string(INIT_PROFILE_ENTRY.as_bytes())?,
        c_string(b"--data-dir")?,
        c_string(directory.as_os_str().as_bytes())?,
    ];
    let mut envp = Vec::new();
    for key in ["HOME", "CFFIXED_USER_HOME", "OCTOII_PROFILE_KEYCHAIN"] {
        if let Some(value) = env::var_os(key) {
            let mut assignment = OsString::from(format!("{key}="));
            assignment.push(value);
            envp.push(c_string(assignment.as_os_str().as_bytes())?);
        }
    }
    let pid = posix_spawn(&sibling, &actions, &spawn, &argv, &envp)?;
    drop(read);
    let written = (|| {
        if !same_file(&metadata, &sibling.symlink_metadata()?) || !process_executes(pid, &sibling) {
            return Err(untrusted_initializer());
        }
        token.with(|secret| File::from(write).write_all(secret))
    })();
    drop(token);
    let exited = wait_for_initializer(pid);
    written?;
    exited
}

fn same_file(expected: &Metadata, current: &Metadata) -> bool {
    current.is_file()
        && expected.dev() == current.dev()
        && expected.ino() == current.ino()
        && expected.uid() == current.uid()
        && expected.mode() == current.mode()
        && expected.ctime() == current.ctime()
        && expected.ctime_nsec() == current.ctime_nsec()
}

fn trusted_mode(metadata: &Metadata, user: u32) -> bool {
    (metadata.uid() == 0 || metadata.uid() == user) && metadata.mode() & 0o022 == 0
}

fn process_executes(pid: Pid, path: &Path) -> bool {
    let mut buffer = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: pid identifies the newly spawned child and the output buffer is writable.
    let length = unsafe {
        libc::proc_pidpath(
            pid.as_raw(),
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    length > 0
        && CStr::from_bytes_until_nul(&buffer)
            .is_ok_and(|actual| actual.to_bytes() == path.as_os_str().as_bytes())
}

fn wait_for_initializer(pid: Pid) -> io::Result<()> {
    loop {
        match waitpid(pid, None) {
            Ok(WaitStatus::Exited(_, 0)) => return Ok(()),
            Err(Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(io::Error::other("resident profile initializer failed")),
        }
    }
}

fn untrusted_initializer() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "profile initializer is not the installed sibling executable",
    )
}

fn c_string(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(io::Error::other)
}
