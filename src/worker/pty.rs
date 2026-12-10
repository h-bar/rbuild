//! POSIX PTY allocation, termios, poll descriptor, and signal helpers.
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::process::Stdio;
use std::ptr;

use anyhow::{Result, anyhow};

pub(super) struct Pty {
    pub(super) master: File,
    slave: File,
}

impl Pty {
    pub(super) fn open(size: &libc::winsize) -> io::Result<Self> {
        let mut master = -1;
        let mut slave = -1;
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                ptr::null_mut(),
                ptr::null_mut(),
                size,
            )
        };
        #[cfg(not(target_os = "linux"))]
        let result = {
            let mut size = *size;
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut size,
                )
            }
        };
        syscall(result)?;
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        for file in [&master, &slave] {
            syscall(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
        }
        let fd = slave.as_raw_fd();
        let mut attributes = terminal_attributes(fd)?;
        // The receiving terminal applies output processing when its settings request it.
        attributes.c_oflag &= !libc::OPOST;
        syscall(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &attributes) })?;
        Ok(Self { master, slave })
    }

    pub(super) fn stdio(pty: Option<&Self>) -> io::Result<Stdio> {
        match pty {
            Some(pty) => pty.slave.try_clone().map(Stdio::from),
            None => Ok(Stdio::piped()),
        }
    }
}

pub(super) fn terminal_attributes(fd: RawFd) -> io::Result<libc::termios> {
    let mut attributes = std::mem::MaybeUninit::uninit();
    syscall(unsafe { libc::tcgetattr(fd, attributes.as_mut_ptr()) })?;
    Ok(unsafe { attributes.assume_init() })
}

pub(super) fn window_size(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

pub(super) fn poll_descriptor(fd: Option<RawFd>, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: fd.unwrap_or(-1),
        events,
        revents: 0,
    }
}

pub(super) fn set_nonblocking(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let flags = syscall(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
    syscall(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
    Ok(())
}

pub(super) fn syscall(result: libc::c_int) -> io::Result<libc::c_int> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

pub(super) fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

pub(super) fn signal_number(name: &[u8]) -> Result<libc::c_int> {
    match name {
        b"INT" => Ok(libc::SIGINT),
        b"TERM" => Ok(libc::SIGTERM),
        b"HUP" => Ok(libc::SIGHUP),
        b"QUIT" => Ok(libc::SIGQUIT),
        b"TSTP" => Ok(libc::SIGTSTP),
        b"CONT" => Ok(libc::SIGCONT),
        _ => Err(anyhow!(
            "unknown signal {:?}",
            String::from_utf8_lossy(name)
        )),
    }
}
