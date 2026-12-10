//! Remote child process group spawning, nonblocking I/O polling, and clean teardown.
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};

use super::StdoutMode;
use super::pty::{
    Pty, poll_descriptor, retryable, set_nonblocking, signal_number, syscall, terminal_attributes,
    window_size,
};
use crate::protocol::{
    Frame, FrameReader, RESIZE, SIGNAL, STDERR, STDIN, STDIN_CREDIT, STDIN_EOF, STDOUT, TTY,
    TerminalSize, TerminalState, write_frame,
};

pub(super) const INITIAL_STDIN_CREDIT: u32 = 64 * 1024;
const MAX_PENDING_STDIN: usize = 1024 * 1024;

pub(super) struct NonblockingGuard {
    fd: RawFd,
    original_flags: libc::c_int,
}

impl NonblockingGuard {
    pub(super) fn new(file: &File) -> io::Result<Self> {
        let fd = file.as_raw_fd();
        let original_flags = syscall(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
        syscall(unsafe { libc::fcntl(fd, libc::F_SETFL, original_flags | libc::O_NONBLOCK) })?;
        Ok(Self { fd, original_flags })
    }
}

impl Drop for NonblockingGuard {
    fn drop(&mut self) {
        let _ = unsafe { libc::fcntl(self.fd, libc::F_SETFL, self.original_flags) };
    }
}

pub(super) struct Process {
    child: Child,
    stdin: Option<CommandInput>,
    outputs: Vec<CommandOutput>,
    pub(super) captured_stdout: Vec<u8>,
    controlling: Option<RawFd>,
    reaped: bool,
}

impl Process {
    pub(super) fn spawn(
        mut command: Command,
        state: &TerminalState,
        stdout_mode: StdoutMode,
    ) -> io::Result<Self> {
        let size = window_size(state.rows, state.cols);
        let stdout = state.stdout_tty.then(|| Pty::open(&size)).transpose()?;
        let stderr = state.stderr_tty.then(|| Pty::open(&size)).transpose()?;
        let input_only = (state.stdin_tty && stdout.is_none() && stderr.is_none())
            .then(|| Pty::open(&size))
            .transpose()?;
        let stdin = state.stdin_tty.then(|| {
            stdout
                .as_ref()
                .or(stderr.as_ref())
                .or(input_only.as_ref())
                .unwrap()
        });
        command.stdin(Pty::stdio(stdin)?);
        command.stdout(Pty::stdio(stdout.as_ref())?);
        command.stderr(Pty::stdio(stderr.as_ref())?);

        let control = stdin
            .map(|pty| (libc::STDIN_FILENO, pty))
            .or_else(|| stdout.as_ref().map(|pty| (libc::STDOUT_FILENO, pty)))
            .or_else(|| stderr.as_ref().map(|pty| (libc::STDERR_FILENO, pty)));
        let controlling = control.map(|(_, pty)| pty.master.as_raw_fd());
        let terminal_fd = control.map(|(fd, _)| fd);
        let input_master = stdin.map(|pty| pty.master.try_clone()).transpose()?;

        // The child has its final standard descriptors by the time pre_exec runs.
        // Keeping the child in its own group allows signals to reach its foreground job.
        unsafe {
            command.pre_exec(move || {
                if let Some(fd) = terminal_fd {
                    syscall(libc::setsid())?;
                    syscall(libc::ioctl(fd, libc::TIOCSCTTY as _, 0))?;
                } else {
                    syscall(libc::setpgid(0, 0))?;
                }
                Ok(())
            });
        }

        let mut child = command.spawn()?;
        set_up_process(
            &mut child,
            input_master,
            stdout,
            stderr,
            input_only,
            stdout_mode,
        )
        .map(|(stdin, outputs)| Self {
            child,
            stdin: Some(stdin),
            outputs,
            captured_stdout: Vec::new(),
            controlling,
            reaped: false,
        })
    }

    pub(super) fn relay(&mut self, input: &mut File, wire: &mut impl Write) -> Result<ExitStatus> {
        write_frame(wire, STDIN_CREDIT, &INITIAL_STDIN_CREDIT.to_be_bytes())?;
        let mut reader = FrameReader::default();
        let mut descriptors = Vec::with_capacity(2 + self.outputs.len());
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.reaped = true;
                // A descendant can still hold a stream open after the command has exited.
                // Drain bytes already readable without waiting for that handle to close.
                for output in &mut self.outputs {
                    while output.read_into(wire, &mut self.captured_stdout)? {}
                }
                return Ok(status);
            }

            if self.stdin.as_ref().is_some_and(CommandInput::finished) {
                self.stdin = None;
            }
            descriptors.clear();
            descriptors.push(poll_descriptor(Some(input.as_raw_fd()), libc::POLLIN));
            descriptors.push(poll_descriptor(
                self.stdin.as_ref().and_then(CommandInput::write_fd),
                libc::POLLOUT,
            ));
            descriptors.extend(self.outputs.iter().map(|output| {
                poll_descriptor(output.open.then_some(output.file.as_raw_fd()), libc::POLLIN)
            }));

            // Periodically reap the command even when another process holds its streams open.
            let polled =
                unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, 50) };
            if let Err(error) = syscall(polled) {
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error).context("poll command streams");
            }

            for (output, descriptor) in self.outputs.iter_mut().zip(&descriptors[2..]) {
                if descriptor.revents != 0 {
                    output.read_into(wire, &mut self.captured_stdout)?;
                }
            }
            if descriptors[1].revents != 0
                && let Some(command_input) = self.stdin.as_mut()
            {
                let delivered = command_input.write_pending()?;
                if delivered != 0 {
                    write_frame(wire, STDIN_CREDIT, &delivered.to_be_bytes())?;
                }
            }
            if descriptors[0].revents != 0 {
                match reader.read(input) {
                    Ok(Some(frame)) => self.receive(frame)?,
                    Ok(None) => {
                        if let Some(status) = self.child.try_wait()? {
                            self.reaped = true;
                            for output in &mut self.outputs {
                                while output.read_into(wire, &mut self.captured_stdout)? {}
                            }
                            return Ok(status);
                        }
                        self.terminate();
                        bail!("client connection closed while remote command was running");
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error).context("read worker input"),
                }
            }
        }
    }

    fn receive(&mut self, frame: Frame) -> Result<()> {
        match frame.kind {
            STDIN => {
                if let Some(stdin) = self.stdin.as_mut().filter(|stdin| !stdin.eof) {
                    ensure!(
                        stdin.pending.len() + frame.payload.len() <= MAX_PENDING_STDIN,
                        "client sent too much pending input"
                    );
                    stdin.pending.extend(frame.payload);
                }
            }
            STDIN_EOF => self.close_stdin()?,
            SIGNAL => self.signal(signal_number(&frame.payload)?)?,
            RESIZE => {
                let size: TerminalSize = serde_json::from_slice(&frame.payload)?;
                let size = window_size(size.rows, size.cols);
                // Updating the controlling terminal also notifies its foreground process group.
                // Its handler can read the new size on any of the terminal descriptors.
                let other_terminals = self.outputs.iter().filter_map(|output| {
                    let fd = output.file.as_raw_fd();
                    (output.tty && Some(fd) != self.controlling).then_some(fd)
                });
                for fd in other_terminals.chain(self.controlling) {
                    syscall(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) })
                        .context("resize command terminal")?;
                }
            }
            kind => return Err(anyhow!("unexpected worker input frame {kind}")),
        }
        Ok(())
    }

    fn close_stdin(&mut self) -> io::Result<()> {
        if let Some(stdin) = self.stdin.as_mut() {
            stdin.end()?;
        }
        Ok(())
    }

    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        let group = self
            .controlling
            .map(|fd| unsafe { libc::tcgetpgrp(fd) })
            .filter(|&pid| pid > 0)
            .unwrap_or(self.child.id() as libc::pid_t);
        let result = syscall(unsafe { libc::kill(-group, signal) });
        match result {
            Ok(_) => Ok(()),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn terminate(&mut self) {
        if self.reaped {
            return;
        }
        let group = self.child.id() as libc::pid_t;
        let _ = unsafe { libc::kill(-group, libc::SIGTERM) };
        for _ in 0..10 {
            if !self.reaped && matches!(self.child.try_wait(), Ok(Some(_))) {
                self.reaped = true;
            }
            let alive = unsafe { libc::kill(-group, 0) } == 0
                || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
            if self.reaped && !alive {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = unsafe { libc::kill(-group, libc::SIGKILL) };
        if !self.reaped {
            let _ = self.child.wait();
            self.reaped = true;
        }
        // Wait briefly for killed descendants in the process group to exit and be reaped.
        for _ in 0..20 {
            let alive = unsafe { libc::kill(-group, 0) } == 0
                || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
            if !alive {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn set_up_process(
    child: &mut Child,
    input: Option<File>,
    stdout: Option<Pty>,
    stderr: Option<Pty>,
    input_only: Option<Pty>,
    stdout_mode: StdoutMode,
) -> io::Result<(CommandInput, Vec<CommandOutput>)> {
    let tty = input.is_some();
    let file = input.unwrap_or_else(|| File::from(OwnedFd::from(child.stdin.take().unwrap())));
    set_nonblocking(&file)?;
    let stdin = CommandInput {
        file,
        tty,
        pending: VecDeque::new(),
        eof: false,
    };
    let (capture_stdout, relay_stdout) = match stdout_mode {
        StdoutMode::RelayOnly => (false, true),
        StdoutMode::CaptureOnly => (true, false),
        StdoutMode::CaptureAndRelay => (true, true),
    };
    let mut outputs = vec![
        CommandOutput::new(
            STDOUT,
            stdout,
            child.stdout.take().map(OwnedFd::from),
            capture_stdout,
            relay_stdout,
        )?,
        CommandOutput::new(
            STDERR,
            stderr,
            child.stderr.take().map(OwnedFd::from),
            false,
            true,
        )?,
    ];
    if let Some(pty) = input_only {
        outputs.push(CommandOutput::new(TTY, Some(pty), None, false, true)?);
    }
    Ok((stdin, outputs))
}

struct CommandInput {
    file: File,
    tty: bool,
    pending: VecDeque<u8>,
    eof: bool,
}

impl CommandInput {
    fn finished(&self) -> bool {
        self.eof && self.pending.is_empty()
    }

    fn write_fd(&self) -> Option<RawFd> {
        (!self.pending.is_empty()).then_some(self.file.as_raw_fd())
    }

    fn write_pending(&mut self) -> io::Result<u32> {
        match self.file.write(self.pending.as_slices().0) {
            Ok(written) => {
                self.pending.drain(..written);
                if !self.eof {
                    return Ok(written as u32);
                }
            }
            Err(error) if retryable(&error) => {}
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe || self.hung_up(&error) => {
                self.eof = true;
                self.pending.clear();
            }
            Err(error) => return Err(error),
        }
        Ok(0)
    }

    fn end(&mut self) -> io::Result<()> {
        if self.tty && !self.eof {
            let fd = self.file.as_raw_fd();
            match terminal_attributes(fd) {
                Ok(attributes) if attributes.c_lflag & libc::ICANON != 0 => {
                    let eof = attributes.c_cc[libc::VEOF];
                    let disabled = unsafe { libc::fpathconf(fd, libc::_PC_VDISABLE) };
                    if libc::c_long::from(eof) != disabled {
                        // The first EOF can complete an unterminated line.
                        self.pending.extend([eof, eof]);
                    }
                }
                Ok(_) => {}
                Err(error) if self.hung_up(&error) => {}
                Err(error) => return Err(error),
            }
        }
        self.eof = true;
        Ok(())
    }

    fn hung_up(&self, error: &io::Error) -> bool {
        self.tty && error.raw_os_error() == Some(libc::EIO)
    }
}

struct CommandOutput {
    file: File,
    kind: u8,
    tty: bool,
    open: bool,
    capture: bool,
    relay: bool,
}

impl CommandOutput {
    fn new(
        kind: u8,
        pty: Option<Pty>,
        pipe: Option<OwnedFd>,
        capture: bool,
        relay: bool,
    ) -> io::Result<Self> {
        let tty = pty.is_some();
        let file = match pty {
            Some(pty) => pty.master,
            None => File::from(pipe.unwrap()),
        };
        set_nonblocking(&file)?;
        Ok(Self {
            file,
            kind,
            tty,
            open: true,
            capture,
            relay,
        })
    }

    fn read_into(&mut self, wire: &mut impl Write, captured: &mut Vec<u8>) -> io::Result<bool> {
        if !self.open {
            return Ok(false);
        }
        let mut buffer = [0; 32 * 1024];
        match self.file.read(&mut buffer) {
            Ok(0) => self.open = false,
            Ok(read) => {
                if self.capture {
                    captured.extend_from_slice(&buffer[..read]);
                }
                if self.relay {
                    write_frame(wire, self.kind, &buffer[..read])?;
                }
                return Ok(true);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) if self.tty && error.raw_os_error() == Some(libc::EIO) => self.open = false,
            Err(error) => return Err(error),
        }
        Ok(false)
    }
}
