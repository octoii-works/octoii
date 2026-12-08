//! Scoped raw terminal input and physical terminal dimensions.

use nix::{
    sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr},
    unistd::{read, ttyname},
};
use octoii_core::PtySize;
use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
};
use tokio::io::{Interest, unix::AsyncFd};

pub(crate) fn size(fd: impl AsRawFd) -> io::Result<PtySize> {
    let mut winsize = nix::libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: fd remains open for this call and TIOCGWINSZ writes an initialized winsize.
    let status = unsafe { nix::libc::ioctl(fd.as_raw_fd(), nix::libc::TIOCGWINSZ, &mut winsize) };
    if status < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PtySize {
        cols: winsize.ws_col,
        rows: winsize.ws_row,
    })
}

pub(crate) struct RawInput {
    fd: File,
    modes: Termios,
}

impl RawInput {
    pub(crate) fn activate() -> io::Result<AsyncFd<Self>> {
        // A fresh file description keeps nonblocking input independent of shell stdio.
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY)
            .open(ttyname(io::stdin())?)?;
        let state = Self {
            modes: tcgetattr(&fd)?,
            fd,
        };
        let mut raw = state.modes.clone();
        cfmakeraw(&mut raw);
        tcsetattr(&state.fd, SetArg::TCSANOW, &raw)?;
        // SAFETY: RawInput owns a stable open descriptor for the registration's lifetime.
        unsafe { AsyncFd::register_with_interest(state, Interest::READABLE) }
            .map_err(io::Error::from)
    }

    pub(crate) async fn read(input: &AsyncFd<Self>, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = input.readable().await?;
            if let Ok(read) =
                ready.try_io(|fd| read(&fd.get_ref().fd, buffer).map_err(io::Error::from))
            {
                return read;
            }
        }
    }
}

impl AsRawFd for RawInput {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Drop for RawInput {
    fn drop(&mut self) {
        let _ = tcsetattr(&self.fd, SetArg::TCSANOW, &self.modes);
    }
}
