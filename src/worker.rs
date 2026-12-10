use crate::protocol::{
    CargoMessageFormat, Frame, FrameReader, REQUEST, RESIZE, RESPONSE, RunRequest, SIGNAL, STDERR,
    STDIN, STDIN_CREDIT, STDIN_EOF, STDOUT, TTY, TerminalSize, TerminalState, WorkerRequest,
    WorkerResponse, read_frame, write_frame,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::ptr;
use std::thread;
use std::time::Duration;

const INITIAL_STDIN_CREDIT: u32 = 64 * 1024;
const MAX_PENDING_STDIN: usize = 1024 * 1024;

pub fn run() -> Result<()> {
    // The transport is a pipe. Reading it directly also lets poll see all pending input.
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut output = io::stdout().lock();
    let mut _lock = None;
    let mut handled = false;
    while let Some(frame) = read_frame(&mut input)? {
        handled = true;
        ensure!(frame.kind == REQUEST, "expected a worker request");
        let request = serde_json::from_slice(&frame.payload).context("decode worker request")?;
        let response = match request {
            WorkerRequest::Prepare { root, project } => match prepare(root.as_deref(), &project) {
                Ok((response, lock)) => {
                    _lock = Some(lock);
                    response
                }
                Err(error) => error_response("prepare", error),
            },
            WorkerRequest::Run { request } => execute(&request, &mut input, &mut output),
            WorkerRequest::Cleanup { base, root } => {
                let result = crate::workspace::remove(Path::new(&base), Path::new(&root));
                _lock = None;
                result
                    .map(|()| WorkerResponse::Cleaned)
                    .unwrap_or_else(|error| error_response("cleanup", error))
            }
        };
        write_frame(&mut output, RESPONSE, &serde_json::to_vec(&response)?)?;
    }
    ensure!(handled, "worker input closed before a request");
    Ok(())
}

fn prepare(
    root: Option<&str>,
    project: &str,
) -> Result<(WorkerResponse, crate::workspace::WorkspaceLock)> {
    let locations = crate::locations::resolve(root, project, |name| std::env::var_os(name))?;
    crate::locations::create_private(&locations.root)?;
    let (root, lock) = crate::workspace::create(&locations.root)?;
    crate::locations::create_private(&locations.cache)?;
    let executable = std::env::current_exe()
        .ok()
        .and_then(|path| fs::canonicalize(&path).ok().or(Some(path)))
        .and_then(|path| crate::paths::path_string(&path).ok());
    Ok((
        WorkerResponse::Prepared {
            base: crate::paths::path_string(&locations.root.canonicalize()?)?,
            cache_root: crate::paths::path_string(&locations.cache.canonicalize()?)?,
            root: crate::paths::path_string(&root)?,
            version: Some(env!("RBUILD_VERSION_STRING").to_owned()),
            target: Some(env!("RBUILD_TARGET").to_owned()),
            executable,
        },
        lock,
    ))
}

fn workspace_root(root: &Path) -> Result<std::path::PathBuf> {
    ensure!(root.is_absolute(), "remote root must be absolute");
    let root = fs::canonicalize(root).with_context(|| format!("resolve {}", root.display()))?;
    ensure!(
        root.parent().is_some(),
        "remote root cannot be the filesystem root"
    );
    Ok(root)
}

#[derive(Clone, Copy)]
enum StdoutMode {
    RelayOnly,
    CaptureOnly,
    CaptureAndRelay,
}

fn execute(request: &RunRequest, input: &mut File, output: &mut impl Write) -> WorkerResponse {
    let mut request = request.clone();
    let prepared = match crate::cache::prepare(&request) {
        Ok(prepared) => prepared,
        Err(error) => return error_response("execution", error),
    };
    for (name, value) in prepared.env {
        request.env.entry(name).or_insert(value);
    }
    let (exec_argv, stdout_mode) = match &request.cargo_run {
        Some(run_options) => {
            let argv = match crate::cargo::prepare_run_build_argv(&request, run_options) {
                Ok(argv) => argv,
                Err(error) => return error_response("execution", error),
            };
            let mode = match run_options.message_format {
                CargoMessageFormat::InjectJson => StdoutMode::CaptureOnly,
                CargoMessageFormat::UserJson => StdoutMode::CaptureAndRelay,
                CargoMessageFormat::NonJson => StdoutMode::RelayOnly,
            };
            (argv, mode)
        }
        None => (request.argv.clone(), StdoutMode::RelayOnly),
    };
    // Execution and collection must see the same resolved target and cache settings.
    let (status, captured_stdout) =
        match run_command(&request, &exec_argv, stdout_mode, input, output) {
            Ok(result) => result,
            Err(error) => return error_response("execution", error),
        };
    let exit_code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    let (files, run_artifact) = if status.success() {
        let mut artifact = match &request.cargo_run {
            Some(run_options) => {
                match crate::cargo::resolve_run_artifact(&request, run_options, &captured_stdout) {
                    Ok(artifact) => Some(artifact),
                    Err(error) => return error_response("collection", error),
                }
            }
            None => None,
        };
        if prepared.flatten_cargo_default_target
            && !crate::cargo::is_no_op_invocation(&request.argv)
            && let Err(error) =
                crate::cargo::flatten_default_target_output(&request, artifact.as_mut())
        {
            return error_response("collection", error);
        }
        let files = match crate::collection::collect_with_flatten(
            &request,
            prepared.flatten_cargo_default_target,
        ) {
            Ok(files) => files,
            Err(error) => return error_response("collection", error),
        };
        (files, artifact)
    } else {
        (Vec::new(), None)
    };
    WorkerResponse::Finished {
        exit_code,
        files,
        run_artifact,
    }
}

fn error_response(phase: &str, error: anyhow::Error) -> WorkerResponse {
    WorkerResponse::Error {
        phase: phase.to_owned(),
        message: format!("{error:#}"),
    }
}

fn run_command(
    request: &RunRequest,
    argv: &[String],
    stdout_mode: StdoutMode,
    input: &mut File,
    output: &mut impl Write,
) -> Result<(ExitStatus, Vec<u8>)> {
    let root = workspace_root(Path::new(&request.root))?;
    let cwd = Path::new(&request.cwd);
    ensure!(
        cwd.is_absolute(),
        "remote working directory must be absolute"
    );
    let cwd = fs::canonicalize(cwd).with_context(|| format!("resolve {}", cwd.display()))?;
    crate::paths::require_within(&cwd, &root)?;
    let (program, args) = argv.split_first().context("missing command")?;
    let mut command = Command::new(program);
    command.args(args).current_dir(&cwd);
    let mut state = request.terminal.clone();
    if matches!(
        stdout_mode,
        StdoutMode::CaptureOnly | StdoutMode::CaptureAndRelay
    ) {
        // Keep captured Cargo JSON output on a raw pipe without PTY line mangling.
        state.stdout_tty = false;
    }
    if (state.stdin_tty || state.stdout_tty || state.stderr_tty)
        && let Some(term) = &state.term
    {
        command.env("TERM", term);
    }
    command.envs(&request.env).env("PWD", &cwd);
    let _nonblocking = NonblockingGuard::new(input).context("configure worker input")?;
    let mut process = Process::spawn(command, &state, stdout_mode)
        .with_context(|| format!("launch {program:?} in {}", cwd.display()))?;
    let status = process.relay(input, output)?;
    Ok((status, std::mem::take(&mut process.captured_stdout)))
}

struct NonblockingGuard {
    fd: RawFd,
    original_flags: libc::c_int,
}

impl NonblockingGuard {
    fn new(file: &File) -> io::Result<Self> {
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

struct Process {
    child: Child,
    stdin: Option<CommandInput>,
    outputs: Vec<CommandOutput>,
    captured_stdout: Vec<u8>,
    controlling: Option<RawFd>,
    reaped: bool,
}

impl Process {
    fn spawn(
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

    fn relay(&mut self, input: &mut File, wire: &mut impl Write) -> Result<ExitStatus> {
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

struct Pty {
    master: File,
    slave: File,
}

impl Pty {
    fn open(size: &libc::winsize) -> io::Result<Self> {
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

    fn stdio(pty: Option<&Self>) -> io::Result<Stdio> {
        match pty {
            Some(pty) => pty.slave.try_clone().map(Stdio::from),
            None => Ok(Stdio::piped()),
        }
    }
}

fn terminal_attributes(fd: RawFd) -> io::Result<libc::termios> {
    let mut attributes = std::mem::MaybeUninit::uninit();
    syscall(unsafe { libc::tcgetattr(fd, attributes.as_mut_ptr()) })?;
    Ok(unsafe { attributes.assume_init() })
}

fn window_size(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn poll_descriptor(fd: Option<RawFd>, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: fd.unwrap_or(-1),
        events,
        revents: 0,
    }
}

fn set_nonblocking(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let flags = syscall(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
    syscall(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
    Ok(())
}

fn syscall(result: libc::c_int) -> io::Result<libc::c_int> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn signal_number(name: &[u8]) -> Result<libc::c_int> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::thread::JoinHandle;

    fn request(cwd: &Path, args: &[&str], terminal: TerminalState) -> RunRequest {
        let cwd = cwd.to_str().unwrap().to_owned();
        RunRequest {
            root: cwd.clone(),
            cache_root: None,
            client_target: None,
            cwd,
            argv: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: Default::default(),
            terminal,
            cargo_run: None,
        }
    }

    fn launch(request: RunRequest) -> (UnixStream, UnixStream, JoinHandle<Result<ExitStatus>>) {
        let (control, input) = UnixStream::pair().unwrap();
        let (output, wire) = UnixStream::pair().unwrap();
        let timeout = Some(Duration::from_secs(5));
        output.set_read_timeout(timeout).unwrap();
        control.set_write_timeout(timeout).unwrap();
        let handle = thread::spawn(move || {
            let argv = request.argv.clone();
            run_command(
                &request,
                &argv,
                StdoutMode::RelayOnly,
                &mut File::from(OwnedFd::from(input)),
                &mut File::from(OwnedFd::from(wire)),
            )
            .map(|(status, _)| status)
        });
        (control, output, handle)
    }

    fn read_outputs(output: &mut UnixStream) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let (mut stdout, mut stderr, mut tty) = (Vec::new(), Vec::new(), Vec::new());
        while let Some(frame) = read_output_frame(output) {
            let stream = match frame.kind {
                STDOUT => &mut stdout,
                STDERR => &mut stderr,
                TTY => &mut tty,
                _ => panic!("unexpected output frame {}", frame.kind),
            };
            stream.extend(frame.payload);
        }
        (stdout, stderr, tty)
    }

    fn read_output_frame(output: &mut UnixStream) -> Option<Frame> {
        loop {
            let frame = read_frame(output).unwrap()?;
            if frame.kind != STDIN_CREDIT {
                return Some(frame);
            }
        }
    }

    #[test]
    fn preserves_exact_arguments_environment_binary_streams_and_exit_code() {
        let cwd = tempfile::tempdir().unwrap();
        let args = ["a'b\"c", "$(false)\n; literal", ""];
        let environment = "literal \"$var\";\n.*";
        let mut request = request(
            cwd.path(),
            &[
                "/bin/sh",
                "-c",
                "test ! -t 0 && test ! -t 1 && test ! -t 2 || exit 98
                 printf '%s\\0' \"$1\" \"$2\" \"$3\" \"$RBUILD_TEST_VALUE\" \"$PWD\"
                 printf '\\000\\377\\n' >&2
                 /bin/cat
                 exit 23",
                "sh",
                args[0],
                args[1],
                args[2],
            ],
            TerminalState::default(),
        );
        request
            .env
            .insert("RBUILD_TEST_VALUE".into(), environment.into());
        request
            .env
            .insert("PWD".into(), "/deliberately-wrong".into());
        let (mut control, mut output, handle) = launch(request);
        let payload: Vec<u8> = (0..256 * 1024).map(|byte| byte as u8).collect();
        let mut expected = Vec::new();
        for value in args.into_iter().chain([
            environment,
            cwd.path().canonicalize().unwrap().to_str().unwrap(),
        ]) {
            expected.extend(value.as_bytes());
            expected.push(0);
        }
        expected.extend(&payload);

        let sender = thread::spawn(move || {
            for chunk in payload.chunks(32 * 1024) {
                write_frame(&mut control, STDIN, chunk).unwrap();
            }
            write_frame(&mut control, STDIN_EOF, &[]).unwrap();
            control
        });
        let (stdout, stderr, tty) = read_outputs(&mut output);
        let _open_transport = sender.join().unwrap();
        assert_eq!(handle.join().unwrap().unwrap().code(), Some(23));
        assert_eq!(stdout, expected);
        assert_eq!(stderr, [0, 255, b'\n']);
        assert!(tty.is_empty());
    }

    #[test]
    fn tty_streams_keep_their_identity_and_resize() {
        let cwd = tempfile::tempdir().unwrap();
        let request = request(
            cwd.path(),
            &[
                "/bin/sh",
                "-c",
                "test -t 0 && test -t 1 && test -t 2 || exit 97
                 stty size 2>/dev/null || exit 96
                 IFS= read -r line || exit 98
                 printf 'input=%s term=%s\\n' \"$line\" \"$TERM\"
                 size=$(stty size <&2 2>/dev/null) || exit 99
                 printf '%s\\n' \"$size\" >&2",
            ],
            TerminalState {
                stdin_tty: true,
                stdout_tty: true,
                stderr_tty: true,
                rows: 42,
                cols: 72,
                term: Some("rbuild-test".into()),
            },
        );
        let (mut control, mut output, handle) = launch(request);
        let mut initial = Vec::new();
        while !initial.ends_with(b"\n") {
            let frame = read_output_frame(&mut output).unwrap();
            assert_eq!(
                frame.kind,
                STDOUT,
                "{:?}",
                String::from_utf8_lossy(&frame.payload)
            );
            initial.extend(frame.payload);
        }
        assert_eq!(initial, b"42 72\n");
        let resized = serde_json::to_vec(&TerminalSize { rows: 34, cols: 87 }).unwrap();
        write_frame(&mut control, RESIZE, &resized).unwrap();
        write_frame(&mut control, STDIN, b"hello\n").unwrap();
        let (stdout, stderr, tty) = read_outputs(&mut output);
        assert!(handle.join().unwrap().unwrap().success());
        assert_eq!(stdout, b"hello\ninput=hello term=rbuild-test\n");
        assert_eq!(stderr, b"34 87\n");
        assert!(tty.is_empty());
    }

    #[test]
    fn tty_only_stdin_sends_echo_without_touching_redirected_outputs() {
        let cwd = tempfile::tempdir().unwrap();
        let request = request(
            cwd.path(),
            &[
                "/bin/sh",
                "-c",
                "test -t 0 && test ! -t 1 && test ! -t 2 || exit 97
                 IFS= read -r line || exit 98
                 printf '%s' \"$line\"
                 if IFS= read -r line; then exit 99; fi",
            ],
            TerminalState {
                stdin_tty: true,
                ..TerminalState::default()
            },
        );
        let (mut control, mut output, handle) = launch(request);
        write_frame(&mut control, STDIN, b"hello\n").unwrap();
        write_frame(&mut control, STDIN_EOF, &[]).unwrap();
        let (stdout, stderr, tty) = read_outputs(&mut output);
        assert!(handle.join().unwrap().unwrap().success());
        assert_eq!(stdout, b"hello");
        assert!(tty.starts_with(b"hello\n"));
        assert!(stderr.is_empty());
    }

    #[test]
    fn prepare_rejects_a_symlink_to_the_filesystem_root() {
        let root = tempfile::tempdir().unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink("/", &alias).unwrap();
        let Err(error) = prepare(alias.to_str(), "") else {
            panic!("expected filesystem root rejection");
        };
        assert_eq!(
            error.to_string(),
            "remote root cannot be the filesystem root"
        );
    }

    #[test]
    fn propagates_signal_while_the_command_does_not_read_stdin() {
        let cwd = tempfile::tempdir().unwrap();
        let request = request(
            cwd.path(),
            &["/bin/sh", "-c", "printf ready; exec /bin/sleep 30"],
            TerminalState::default(),
        );
        let (mut control, mut output, handle) = launch(request);
        let credit = read_frame(&mut output).unwrap().unwrap();
        assert_eq!(credit.kind, STDIN_CREDIT);
        assert_eq!(credit.payload, INITIAL_STDIN_CREDIT.to_be_bytes());
        let frame = read_output_frame(&mut output).unwrap();
        assert_eq!(frame.kind, STDOUT);
        assert_eq!(frame.payload, b"ready");
        let queued = vec![0; INITIAL_STDIN_CREDIT as usize];
        write_frame(&mut control, STDIN, &queued).unwrap();
        write_frame(&mut control, SIGNAL, b"TERM").unwrap();
        assert!(read_output_frame(&mut output).is_none());
        assert_eq!(
            handle.join().unwrap().unwrap().signal(),
            Some(libc::SIGTERM)
        );
    }

    #[test]
    fn terminates_process_group_including_grandchildren_on_transport_disconnect() {
        let cwd = tempfile::tempdir().unwrap();
        let pid_file = cwd.path().join("grandchild.pid");
        let request = request(
            cwd.path(),
            &[
                "/bin/sh",
                "-c",
                "trap '' TERM; /bin/sleep 60 & echo $! > \"$1\"; printf ready; wait",
                "sh",
                pid_file.to_str().unwrap(),
            ],
            TerminalState::default(),
        );
        let (control, mut output, handle) = launch(request);
        let frame = read_output_frame(&mut output).unwrap();
        assert_eq!(frame.payload, b"ready");
        let grandchild: libc::pid_t = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(grandchild, 0) }, 0);

        drop(control);
        drop(output);
        let error = handle.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("client connection closed"));
        let mut gone = false;
        for _ in 0..100 {
            if unsafe { libc::kill(grandchild, 0) } == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            gone,
            "grandchild {grandchild} remained alive after transport disconnect"
        );
    }
}
