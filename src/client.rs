use std::collections::BTreeMap;
use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::fd::FromRawFd;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use signal_hook::consts::signal::{SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGTSTP, SIGWINCH};
use signal_hook::iterator::Signals;

use crate::config::{Project, prepare_invocation};
use crate::protocol::{
    REQUEST, RESIZE, RESPONSE, SIGNAL, STDERR, STDIN, STDIN_CREDIT, STDIN_EOF, STDOUT, TTY,
    TerminalSize, TerminalState, WorkerRequest, WorkerResponse, read_frame, write_frame,
};
use crate::sync;

pub fn run(argv: Vec<String>) -> Result<i32> {
    let cwd = env::current_dir().context("read current directory")?;
    let mut project = Project::discover(&cwd)?;
    let environment: BTreeMap<String, String> = env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let terminal = terminal_state(environment.get("TERM").cloned());
    let ignore = sync::read_ignore(&project.root)?;
    let local_excludes = sync::excluded_paths(&project.root, ignore.as_deref())?;
    let mut worker = WorkerConnection::connect(
        &project,
        &WorkerRequest::Prepare {
            root: project.config.remote.root.clone(),
            project: crate::locations::project_key(&project.root),
        },
    )?;
    let prepared = worker.receive(None);
    drop(worker.stdin.take());
    let WorkerResponse::Prepared {
        base,
        root,
        cache_root,
    } = worker.finish(prepared)?
    else {
        bail!("unexpected response while preparing remote workspace");
    };
    project.config.remote.root = Some(root);
    let mut request = prepare_invocation(&project, &cwd, &argv, &environment, terminal)?;
    request.cache_root = Some(cache_root);
    sync::upload(&project, &local_excludes)?;

    let TerminalSize { rows, cols } = terminal_size();
    request.terminal.rows = rows;
    request.terminal.cols = cols;
    let terminal = request.terminal.clone();
    let mut worker = WorkerConnection::connect(&project, &WorkerRequest::Run { request })?;
    let finished = run_command(&mut worker, &terminal)?;
    let WorkerResponse::Finished { exit_code, files } = finished else {
        bail!("unexpected response after remote command");
    };
    if exit_code == 0 {
        sync::download(&project, &files)?;
        let mut cleanup = WorkerConnection::connect(
            &project,
            &WorkerRequest::Cleanup {
                base,
                root: project
                    .config
                    .remote
                    .root
                    .clone()
                    .context("missing prepared workspace")?,
            },
        )?;
        let response = cleanup.receive(None);
        drop(cleanup.stdin.take());
        ensure!(
            matches!(cleanup.finish(response)?, WorkerResponse::Cleaned),
            "unexpected response while removing completed workspace"
        );
    }
    Ok(exit_code)
}

struct WorkerConnection {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
}

impl WorkerConnection {
    fn connect(project: &Project, request: &WorkerRequest) -> Result<Self> {
        let remote = &project.config.remote;
        let bootstrap = format!("exec {} worker", runner_command(&remote.runner));
        let mut child = Command::new("ssh")
            .args(["-T", "--", &remote.host, &bootstrap])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("start SSH connection to {}", remote.host))?;
        let mut connection = Self {
            stdin: child.stdin.take(),
            stdout: child.stdout.take().expect("piped SSH stdout"),
            child,
        };
        let payload = serde_json::to_vec(request)?;
        write_frame(
            connection.stdin.as_mut().expect("piped SSH stdin"),
            REQUEST,
            &payload,
        )
        .context("send request to remote worker")?;
        Ok(connection)
    }

    fn receive(&mut self, credit: Option<&InputCredit>) -> Result<WorkerResponse> {
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        let mut tty = None;
        while let Some(frame) = read_frame(&mut self.stdout).context("read remote worker output")? {
            let output: &mut dyn Write = match frame.kind {
                STDOUT => &mut stdout,
                STDERR => &mut stderr,
                TTY => {
                    if tty.is_none() {
                        tty = Some(open_terminal_output().context("open local terminal")?);
                    }
                    tty.as_mut().expect("open local terminal")
                }
                RESPONSE => {
                    return serde_json::from_slice(&frame.payload)
                        .context("decode worker response");
                }
                STDIN_CREDIT if credit.is_some() => {
                    credit
                        .expect("stdin credit receiver")
                        .replenish(&frame.payload)?;
                    continue;
                }
                kind => bail!("unexpected worker frame {kind}"),
            };
            output
                .write_all(&frame.payload)
                .and_then(|()| output.flush())
                .context("write local command output")?;
        }
        bail!("SSH connection closed before the remote worker responded")
    }

    fn finish(&mut self, response: Result<WorkerResponse>) -> Result<WorkerResponse> {
        let response = response?;
        let status = self.child.wait().context("wait for SSH connection")?;
        if let WorkerResponse::Error { phase, message } = response {
            bail!("{phase}: {message}");
        }
        ensure!(status.success(), "SSH connection failed ({status})");
        Ok(response)
    }

    fn terminate(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn runner_command(runner: &str) -> String {
    match runner.strip_prefix("~/") {
        Some(path) => format!(
            "\"${{HOME:?remote HOME is unset}}\"/{}",
            sync::shell_quote(path)
        ),
        None => sync::shell_quote(runner),
    }
}

impl Drop for WorkerConnection {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn run_command(worker: &mut WorkerConnection, terminal: &TerminalState) -> Result<WorkerResponse> {
    let start = read_frame(&mut worker.stdout)
        .context("read remote worker startup")?
        .context("SSH connection closed before the remote worker started the command")?;
    if start.kind == RESPONSE {
        drop(worker.stdin.take());
        let response = serde_json::from_slice(&start.payload).context("decode worker response");
        return worker.finish(response);
    }
    ensure!(
        start.kind == STDIN_CREDIT,
        "unexpected worker startup frame {}",
        start.kind
    );
    let credit = InputCredit::default();
    credit.replenish(&start.payload)?;

    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP, SIGQUIT, SIGTSTP, SIGCONT, SIGWINCH])
        .context("listen for local terminal events")?;
    let signal_handle = signals.handle();
    let raw = terminal.stdin_tty.then(RawTerminal::new).transpose()?;
    let writer = Mutex::new(worker.stdin.take().expect("piped SSH stdin"));
    thread::scope(|scope| {
        let input = scope.spawn(|| forward_input(&writer, &credit));
        let control = scope.spawn(|| forward_signals(&writer, &mut signals, raw.as_ref()));
        let response = worker.receive(Some(&credit));
        credit.close();
        signal_handle.close();
        if response.is_err() {
            worker.terminate();
        }
        let response = worker.finish(response);
        input.join().expect("stdin relay");
        control.join().expect("signal relay");
        response
    })
}

struct InputCredit {
    remaining: Mutex<Option<usize>>,
    wake: Condvar,
}

impl Default for InputCredit {
    fn default() -> Self {
        Self {
            remaining: Mutex::new(Some(0)),
            wake: Condvar::new(),
        }
    }
}

impl InputCredit {
    fn replenish(&self, payload: &[u8]) -> Result<()> {
        let count = u32::from_be_bytes(payload.try_into().context("invalid stdin credit")?);
        let mut credit = self.remaining.lock().expect("stdin credit lock");
        if let Some(remaining) = credit.as_mut() {
            ensure!(
                count > 0 && count as usize <= 64 * 1024 - *remaining,
                "worker exceeded the stdin credit window"
            );
            *remaining += count as usize;
            self.wake.notify_one();
        }
        Ok(())
    }

    fn available(&self) -> Option<usize> {
        let credit = self.remaining.lock().expect("stdin credit lock");
        *self
            .wake
            .wait_while(credit, |credit| *credit == Some(0))
            .expect("stdin credit lock")
    }

    fn spend(&self, count: usize) -> bool {
        let mut credit = self.remaining.lock().expect("stdin credit lock");
        if let Some(remaining) = credit.as_mut() {
            *remaining -= count;
            return true;
        }
        false
    }

    fn close(&self) {
        *self.remaining.lock().expect("stdin credit lock") = None;
        self.wake.notify_one();
    }
}

fn forward_input(writer: &Mutex<ChildStdin>, credit: &InputCredit) {
    let mut input = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut buffer = [0_u8; 16 * 1024];
    while let Some(available) = credit.available() {
        // A bounded poll lets the relay shut down even if the local pipe or
        // terminal is still open and the remote command has already exited.
        let ready = unsafe { libc::poll(&mut input, 1, 50) };
        if ready == 0
            || (ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted)
        {
            continue;
        }
        let count = if ready < 0 {
            -1
        } else {
            let length = available.min(buffer.len());
            unsafe { libc::read(input.fd, buffer.as_mut_ptr().cast(), length) }
        };
        if count < 0
            && ready >= 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {
            continue;
        }
        let mut writer = writer.lock().expect("SSH input lock");
        if count <= 0 {
            let _ = write_frame(&mut *writer, STDIN_EOF, &[]);
            return;
        }
        if !credit.spend(count as usize) {
            return;
        }
        if write_frame(&mut *writer, STDIN, &buffer[..count as usize]).is_err() {
            return;
        }
    }
}

fn forward_signals(writer: &Mutex<ChildStdin>, signals: &mut Signals, raw: Option<&RawTerminal>) {
    for signal in signals.forever() {
        let (kind, payload) = match signal {
            SIGWINCH => {
                let size = terminal_size();
                (
                    RESIZE,
                    serde_json::to_vec(&size).expect("serialize terminal size"),
                )
            }
            SIGINT => (SIGNAL, b"INT".to_vec()),
            SIGTERM => (SIGNAL, b"TERM".to_vec()),
            SIGHUP => (SIGNAL, b"HUP".to_vec()),
            SIGQUIT => (SIGNAL, b"QUIT".to_vec()),
            SIGTSTP => (SIGNAL, b"TSTP".to_vec()),
            SIGCONT => (SIGNAL, b"CONT".to_vec()),
            _ => continue,
        };
        if write_frame(&mut *writer.lock().expect("SSH input lock"), kind, &payload).is_err() {
            return;
        }
        if signal == SIGTSTP {
            if let Some(raw) = raw {
                let _ = raw.set(&raw.original);
            }
            unsafe { libc::raise(libc::SIGSTOP) };
            if let Some(raw) = raw {
                let _ = raw.set(&raw.relay);
            }
        }
    }
}

fn terminal_state(term: Option<String>) -> TerminalState {
    let TerminalSize { rows, cols } = terminal_size();
    TerminalState {
        stdin_tty: io::stdin().is_terminal(),
        stdout_tty: io::stdout().is_terminal(),
        stderr_tty: io::stderr().is_terminal(),
        rows,
        cols,
        term,
    }
}

fn terminal_size() -> TerminalSize {
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        let mut size = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0 {
            return TerminalSize {
                rows: size.ws_row,
                cols: size.ws_col,
            };
        }
    }
    TerminalSize { rows: 24, cols: 80 }
}

struct RawTerminal {
    original: libc::termios,
    relay: libc::termios,
}

impl RawTerminal {
    fn new() -> Result<Self> {
        let mut original = std::mem::MaybeUninit::uninit();
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error()).context("read local terminal mode");
        }
        let original = unsafe { original.assume_init() };
        let mut relay = original;
        unsafe { libc::cfmakeraw(&mut relay) };
        // Standard input and output commonly share one terminal driver.
        // Leave its output processing in place when relaying raw input.
        relay.c_oflag = original.c_oflag;
        let terminal = Self { original, relay };
        terminal
            .set(&terminal.relay)
            .context("set local terminal mode")?;
        Ok(terminal)
    }

    fn set(&self, mode: &libc::termios) -> io::Result<()> {
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, mode) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = self.set(&self.original);
    }
}

fn open_terminal_output() -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .or_else(|_| {
            let fd = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { File::from_raw_fd(fd) })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn home_relative_runner_expands_only_remote_home_and_keeps_shell_text_literal() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home ' $(touch injected)");
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        let name = "rbuild ' $(touch injected)";
        let runner = bin.join(name);
        fs::write(&runner, "#!/bin/sh\nprintf '%s\\n' \"$1\"\n").unwrap();
        fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "exec {} worker",
                runner_command(&format!("~/.local/bin/{name}"))
            ))
            .env("HOME", &home)
            .current_dir(temp.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"worker\n");
        assert!(!temp.path().join("injected").exists());
    }
}
