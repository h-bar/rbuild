use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use signal_hook::consts::signal::{SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGTSTP, SIGWINCH};
use signal_hook::iterator::Signals;

use crate::cargo::CargoRunInvocation;
use crate::config::{DiscoverOptions, Project, UserConfig, prepare_invocation};
use crate::paths::join_path;
use crate::protocol::{
    CargoMessageFormat, REQUEST, RESIZE, RESPONSE, RunArtifact, SIGNAL, STDERR, STDIN,
    STDIN_CREDIT, STDIN_EOF, STDOUT, TTY, TerminalSize, TerminalState, WorkerRequest,
    WorkerResponse, read_frame, write_frame,
};
use crate::sync;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    #[default]
    Auto,
    Local,
    Remote,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClientOptions {
    pub mode: ExecutionMode,
    pub host: Option<String>,
    pub root: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalReason {
    Explicit,
    UnsupportedCommand,
    CiEnvironment,
    SelfHost(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedExecution {
    Local(LocalReason),
    Remote { check_self_host: bool },
}

pub fn run(argv: Vec<String>, options: ClientOptions) -> Result<i32> {
    ensure!(!argv.is_empty(), "no command supplied");
    let rbuild_local = env::var_os("RBUILD_LOCAL");
    let ci = env::var_os("CI");
    let github_actions = env::var_os("GITHUB_ACTIONS");
    let check_self_host = match resolve_execution(
        options.mode,
        rbuild_local.as_deref(),
        ci.as_deref(),
        github_actions.as_deref(),
        &argv,
    )? {
        ResolvedExecution::Local(reason) => {
            return run_local(&argv, reason);
        }
        ResolvedExecution::Remote { check_self_host } => check_self_host,
    };

    let cwd = env::current_dir().context("read current directory")?;
    let user_config = UserConfig::load()?;
    let discover_options = DiscoverOptions {
        host: options.host.or_else(|| non_empty_env_string("RBUILD_HOST")),
        root: options.root.or_else(|| non_empty_env_path("RBUILD_ROOT")),
    };
    let mut project = Project::resolve(&cwd, &discover_options, &user_config)?;
    if check_self_host
        && is_local_host(
            &project.config.remote.host,
            &user_config.local.hosts,
            local_hostname().as_deref(),
        )
    {
        return run_local(
            &argv,
            LocalReason::SelfHost(project.config.remote.host.clone()),
        );
    }

    let environment: BTreeMap<String, String> = env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let ignore = sync::effective_ignore(&project.root, user_config.sync.default_ignore.as_deref())?;
    let local_excludes = sync::excluded_paths(&project.root, ignore.as_deref())?;

    let cargo_run = crate::cargo::parse_cargo_run(&argv).filter(|run| !run.no_exec);
    let remote_argv = cargo_run
        .as_ref()
        .map(|run| run.build_argv.clone())
        .unwrap_or_else(|| argv.clone());
    if crate::definitions::is_cargo_build_or_run(&argv)
        && !crate::cargo::is_no_op_invocation(&remote_argv)
    {
        let include_tests = remote_argv
            .iter()
            .skip(1)
            .take_while(|arg| *arg != "--")
            .any(|arg| matches!(arg.as_str(), "--tests" | "--all-targets"));
        let files = crate::cargo::find_compile_time_manifest_dir_uses(
            &project.root,
            &local_excludes,
            include_tests,
        );
        warn_compile_time_manifest_dir(&files);
    }

    let mut terminal = terminal_state(environment.get("TERM").cloned());
    if let Some(run) = &cargo_run {
        // Reserve stdin for the compiled binary that will run locally after compilation.
        terminal.stdin_tty = false;
        if matches!(
            run.options.message_format,
            CargoMessageFormat::InjectJson | CargoMessageFormat::UserJson
        ) {
            terminal.stdout_tty = false;
        }
    }

    let mut worker = WorkerConnection::connect(&project)?;
    let (mut base, mut root, mut cache_root, remote_version, remote_target, remote_executable) =
        prepare_worker(&mut worker, &project)?;

    let auto_update =
        crate::update::auto_update_enabled(env::var_os("RBUILD_AUTO_UPDATE").as_deref())?;
    if auto_update && !crate::update::versions_match(remote_version.as_deref()) {
        let _ = worker.request(&WorkerRequest::Cleanup { base, root });
        let _ = worker.close();

        crate::update::update_remote_worker(
            &project,
            remote_version.as_deref(),
            remote_target.as_deref(),
            remote_executable.as_deref(),
        )?;

        worker = WorkerConnection::connect(&project)?;
        let (new_base, new_root, new_cache_root, new_version, _, _) =
            prepare_worker(&mut worker, &project)?;
        ensure!(
            crate::update::versions_match(new_version.as_deref()),
            "remote worker on {} still reports {:?} after update (expected {:?}); run 'rbuild setup' or set RBUILD_AUTO_UPDATE=0",
            project.config.remote.host,
            new_version,
            crate::update::CLIENT_VERSION_STRING
        );
        base = new_base;
        root = new_root;
        cache_root = new_cache_root;
    }

    project.config.remote.root = Some(root.clone());
    let mut request = prepare_invocation(&project, &cwd, &remote_argv, &environment, terminal)?;
    request.cache_root = Some(cache_root);
    request.cargo_run = cargo_run.as_ref().map(|run| run.options.clone());
    sync::upload(&project, &local_excludes)?;

    let TerminalSize { rows, cols } = terminal_size();
    request.terminal.rows = rows;
    request.terminal.cols = cols;
    let terminal = request.terminal.clone();
    worker.send(&WorkerRequest::Run { request })?;
    let WorkerResponse::Finished {
        exit_code,
        files,
        run_artifact,
    } = run_command(&mut worker, &terminal, cargo_run.is_none())?
    else {
        bail!("unexpected response after remote command");
    };
    if exit_code == 0 {
        sync::download(&project, &files)?;
        ensure!(
            matches!(
                worker.request(&WorkerRequest::Cleanup { base, root })?,
                WorkerResponse::Cleaned
            ),
            "unexpected response while removing completed workspace"
        );
    }
    worker.close()?;
    if exit_code != 0 {
        return Ok(exit_code);
    }
    if let Some(run) = cargo_run {
        let artifact = run_artifact.context(
            "remote worker did not return an executable for cargo run (update the remote rbuild worker with 'rbuild setup')",
        )?;
        return run_local_cargo_artifact(&project, &cwd, &run, &artifact);
    }
    Ok(exit_code)
}

fn resolve_execution(
    mode: ExecutionMode,
    rbuild_local: Option<&OsStr>,
    ci: Option<&OsStr>,
    github_actions: Option<&OsStr>,
    argv: &[String],
) -> Result<ResolvedExecution> {
    match mode {
        ExecutionMode::Local => Ok(ResolvedExecution::Local(LocalReason::Explicit)),
        ExecutionMode::Remote => Ok(ResolvedExecution::Remote {
            check_self_host: false,
        }),
        ExecutionMode::Auto => {
            if let Some(local) = parse_local_env(rbuild_local)? {
                if local {
                    return Ok(ResolvedExecution::Local(LocalReason::Explicit));
                }
                if crate::definitions::find(argv).is_some() {
                    return Ok(ResolvedExecution::Remote {
                        check_self_host: false,
                    });
                }
                return Ok(ResolvedExecution::Local(LocalReason::UnsupportedCommand));
            }
            if crate::definitions::find(argv).is_none() {
                return Ok(ResolvedExecution::Local(LocalReason::UnsupportedCommand));
            }
            if is_ci_env(ci, github_actions) {
                return Ok(ResolvedExecution::Local(LocalReason::CiEnvironment));
            }
            Ok(ResolvedExecution::Remote {
                check_self_host: true,
            })
        }
    }
}

fn parse_local_env(value: Option<&OsStr>) -> Result<Option<bool>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .context("invalid RBUILD_LOCAL value (must be valid UTF-8)")?;
    match text.to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "0" | "false" | "no" | "off" => Ok(Some(false)),
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        _ => {
            bail!("invalid RBUILD_LOCAL value {text:?} (expected 1/true/yes/on or 0/false/no/off)")
        }
    }
}

fn is_ci_env(ci: Option<&OsStr>, github_actions: Option<&OsStr>) -> bool {
    [ci, github_actions].into_iter().any(|value| {
        value
            .and_then(OsStr::to_str)
            .is_some_and(|text| matches!(text.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    })
}

fn is_local_host(
    remote_host: &str,
    configured_local_hosts: &[String],
    machine_hostname: Option<&str>,
) -> bool {
    let host_part = remote_host
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(remote_host);
    if configured_local_hosts.iter().any(|entry| {
        entry.eq_ignore_ascii_case(remote_host) || entry.eq_ignore_ascii_case(host_part)
    }) {
        return true;
    }
    if let Some(local) = machine_hostname {
        let local_short = local.split('.').next().unwrap_or(local);
        if host_part.eq_ignore_ascii_case(local)
            || (!host_part.contains('.') && host_part.eq_ignore_ascii_case(local_short))
        {
            return true;
        }
    }
    false
}

fn local_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..len]).ok()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn non_empty_env_string(name: &str) -> Option<String> {
    let value = env::var_os(name)?;
    let text = value.into_string().ok()?;
    (!text.is_empty()).then_some(text)
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    let value = env::var_os(name)?;
    (!value.is_empty()).then(|| PathBuf::from(value))
}

fn run_local(argv: &[String], reason: LocalReason) -> Result<i32> {
    let (program, args) = argv.split_first().context("no command supplied")?;
    let notice = match reason {
        LocalReason::Explicit => None,
        LocalReason::UnsupportedCommand => {
            let label = crate::definitions::command_label(argv);
            Some(format!(
                "rbuild: unsupported command {label:?}; running locally (pass --remote to run remotely)"
            ))
        }
        LocalReason::CiEnvironment => Some(
            "rbuild: CI environment detected; running locally (pass --remote or set RBUILD_LOCAL=0 to run remotely)"
                .to_owned(),
        ),
        LocalReason::SelfHost(host) => Some(format!(
            "rbuild: remote host {host:?} is this machine; running locally (pass --remote to force SSH)"
        )),
    };
    if let Some(notice) = notice {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "{notice}");
        let _ = stderr.flush();
    }
    let error = Command::new(program).args(args).exec();
    Err(error).with_context(|| format!("execute local command {program:?}"))
}

fn warn_compile_time_manifest_dir(files: &[String]) {
    if files.is_empty() {
        return;
    }
    let summary = if files.len() <= 3 {
        files.join(", ")
    } else {
        format!("{} (and {} more)", files[..3].join(", "), files.len() - 3)
    };
    let mut stderr = io::stderr().lock();
    let _ = writeln!(
        stderr,
        "rbuild: warning: compile-time CARGO_MANIFEST_DIR macro found in {summary}; in remote builds env!(\"CARGO_MANIFEST_DIR\") bakes the remote workspace path into the binary. Prefer std::env::var(\"CARGO_MANIFEST_DIR\") at runtime or run with --local."
    );
    let _ = stderr.flush();
}

fn run_local_cargo_artifact(
    project: &Project,
    cwd: &Path,
    run: &CargoRunInvocation,
    artifact: &RunArtifact,
) -> Result<i32> {
    let executable = join_path(&project.root, Path::new(&artifact.executable));
    let manifest_dir = join_path(&project.root, Path::new(&artifact.manifest_dir));
    let mut command = Command::new(&executable);
    command
        .args(&run.app_args)
        .env("CARGO_MANIFEST_DIR", &manifest_dir);
    if let Some(dir) = &run.chdir {
        command.current_dir(cwd.join(dir));
    }
    if let Some((var_name, value)) = local_library_path(&project.root, &artifact.library_dirs) {
        command.env(var_name, value);
    }
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    let error = command.exec();
    Err(error).with_context(|| format!("execute collected binary {}", executable.display()))
}

fn local_library_path(
    project_root: &Path,
    library_dirs: &[String],
) -> Option<(&'static str, OsString)> {
    if library_dirs.is_empty() {
        return None;
    }
    #[cfg(target_os = "macos")]
    let var_name = "DYLD_FALLBACK_LIBRARY_PATH";
    #[cfg(not(target_os = "macos"))]
    let var_name = "LD_LIBRARY_PATH";

    let mut paths: Vec<PathBuf> = library_dirs
        .iter()
        .map(|dir| join_path(project_root, Path::new(dir)))
        .collect();
    if let Some(existing) = env::var_os(var_name) {
        paths.extend(env::split_paths(&existing));
    } else {
        #[cfg(target_os = "macos")]
        {
            if let Some(home) = env::var_os("HOME") {
                paths.push(PathBuf::from(home).join("lib"));
            }
            paths.push(PathBuf::from("/usr/local/lib"));
            paths.push(PathBuf::from("/usr/lib"));
        }
    }
    env::join_paths(paths).ok().map(|joined| (var_name, joined))
}

type PreparedWorker = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn prepare_worker(worker: &mut WorkerConnection, project: &Project) -> Result<PreparedWorker> {
    let WorkerResponse::Prepared {
        base,
        root,
        cache_root,
        version,
        target,
        executable,
    } = worker.request(&WorkerRequest::Prepare {
        root: project.config.remote.root.clone(),
        project: crate::locations::project_key(&project.root),
    })?
    else {
        bail!("unexpected response while preparing remote workspace");
    };
    Ok((base, root, cache_root, version, target, executable))
}

struct WorkerConnection {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
}

impl WorkerConnection {
    fn connect(project: &Project) -> Result<Self> {
        let remote = &project.config.remote;
        let bootstrap = format!("exec {} worker", runner_command(&remote.runner));
        let mut child = Command::new("ssh")
            .args(["-T", "--", &remote.host, &bootstrap])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("start SSH connection to {}", remote.host))?;
        Ok(Self {
            stdin: child.stdin.take(),
            stdout: child.stdout.take().expect("piped SSH stdout"),
            child,
        })
    }

    fn send(&mut self, request: &WorkerRequest) -> Result<()> {
        let payload = serde_json::to_vec(request)?;
        write_frame(
            self.stdin.as_mut().context("worker input is closed")?,
            REQUEST,
            &payload,
        )
        .context("send request to remote worker")
    }

    fn request(&mut self, request: &WorkerRequest) -> Result<WorkerResponse> {
        self.send(request)?;
        Self::check(self.receive(None)?)
    }

    fn check(response: WorkerResponse) -> Result<WorkerResponse> {
        if let WorkerResponse::Error { phase, message } = response {
            bail!("{phase}: {message}");
        }
        Ok(response)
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

    fn close(mut self) -> Result<()> {
        drop(self.stdin.take());
        let status = self.child.wait().context("wait for SSH connection")?;
        ensure!(status.success(), "SSH connection failed ({status})");
        Ok(())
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

fn run_command(
    worker: &mut WorkerConnection,
    terminal: &TerminalState,
    relay_stdin: bool,
) -> Result<WorkerResponse> {
    let start = read_frame(&mut worker.stdout)
        .context("read remote worker startup")?
        .context("SSH connection closed before the remote worker started the command")?;
    if start.kind == RESPONSE {
        let response = serde_json::from_slice(&start.payload).context("decode worker response")?;
        return WorkerConnection::check(response);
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
    let raw = (relay_stdin && terminal.stdin_tty)
        .then(RawTerminal::new)
        .transpose()?;
    let writer = Mutex::new(worker.stdin.take().expect("piped SSH stdin"));
    if !relay_stdin {
        let _ = write_frame(&mut *writer.lock().expect("SSH input lock"), STDIN_EOF, &[]);
    }
    let response = thread::scope(|scope| {
        let input = relay_stdin.then(|| scope.spawn(|| forward_input(&writer, &credit)));
        let control = scope.spawn(|| forward_signals(&writer, &mut signals, raw.as_ref()));
        let response = worker.receive(Some(&credit));
        credit.close();
        signal_handle.close();
        if response.is_err() {
            worker.terminate();
        }
        if let Some(input) = input {
            input.join().expect("stdin relay");
        }
        control.join().expect("signal relay");
        response
    });
    worker.stdin = Some(writer.into_inner().expect("SSH input lock"));
    WorkerConnection::check(response?)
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
            && matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            )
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

    #[test]
    fn resolves_execution_mode_with_cli_precedence_over_env_ci_and_fallback() {
        let supported = ["cargo", "build"].map(str::to_owned);
        let unsupported = ["cargo", "fmt"].map(str::to_owned);

        assert_eq!(
            resolve_execution(
                ExecutionMode::Local,
                Some(OsStr::new("0")),
                None,
                None,
                &supported
            )
            .unwrap(),
            ResolvedExecution::Local(LocalReason::Explicit)
        );
        assert_eq!(
            resolve_execution(
                ExecutionMode::Remote,
                Some(OsStr::new("1")),
                Some(OsStr::new("true")),
                Some(OsStr::new("true")),
                &supported
            )
            .unwrap(),
            ResolvedExecution::Remote {
                check_self_host: false
            }
        );
        assert_eq!(
            resolve_execution(
                ExecutionMode::Remote,
                Some(OsStr::new("invalid")),
                None,
                None,
                &unsupported
            )
            .unwrap(),
            ResolvedExecution::Remote {
                check_self_host: false
            }
        );

        for truthy in ["1", "true", "TRUE", "yes", "on"] {
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    Some(OsStr::new(truthy)),
                    None,
                    None,
                    &supported
                )
                .unwrap(),
                ResolvedExecution::Local(LocalReason::Explicit),
                "expected RBUILD_LOCAL={truthy} to select local mode"
            );
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    Some(OsStr::new(truthy)),
                    None,
                    None,
                    &unsupported
                )
                .unwrap(),
                ResolvedExecution::Local(LocalReason::Explicit),
                "expected RBUILD_LOCAL={truthy} to suppress fallback notice"
            );
        }

        // Unset or empty RBUILD_LOCAL enables CI auto-local and self-host checking.
        for unset in [None, Some("")] {
            let value = unset.map(OsStr::new);
            assert_eq!(
                resolve_execution(ExecutionMode::Auto, value, None, None, &supported).unwrap(),
                ResolvedExecution::Remote {
                    check_self_host: true
                }
            );
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    value,
                    Some(OsStr::new("true")),
                    None,
                    &supported
                )
                .unwrap(),
                ResolvedExecution::Local(LocalReason::CiEnvironment)
            );
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    value,
                    None,
                    Some(OsStr::new("true")),
                    &supported
                )
                .unwrap(),
                ResolvedExecution::Local(LocalReason::CiEnvironment)
            );
            assert_eq!(
                resolve_execution(ExecutionMode::Auto, value, None, None, &unsupported).unwrap(),
                ResolvedExecution::Local(LocalReason::UnsupportedCommand)
            );
        }

        // Explicit falsy RBUILD_LOCAL overrides CI and self-host auto-local.
        for falsy in ["0", "false", "no", "off"] {
            let value = Some(OsStr::new(falsy));
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    value,
                    Some(OsStr::new("true")),
                    Some(OsStr::new("true")),
                    &supported
                )
                .unwrap(),
                ResolvedExecution::Remote {
                    check_self_host: false
                }
            );
            assert_eq!(
                resolve_execution(ExecutionMode::Auto, value, None, None, &unsupported).unwrap(),
                ResolvedExecution::Local(LocalReason::UnsupportedCommand)
            );
        }

        assert!(
            resolve_execution(
                ExecutionMode::Auto,
                Some(OsStr::new("maybe")),
                None,
                None,
                &supported
            )
            .is_err()
        );
    }

    #[test]
    fn detects_local_host_from_user_config_or_machine_hostname() {
        let configured = vec!["my-builder".to_owned(), "dev@box".to_owned()];
        assert!(is_local_host("my-builder", &configured, None));
        assert!(is_local_host("ubuntu@my-builder", &configured, None));
        assert!(is_local_host("dev@box", &configured, None));
        assert!(is_local_host("ubuntu-dev", &[], Some("ubuntu-dev")));
        assert!(is_local_host(
            "ubuntu@ubuntu-dev",
            &[],
            Some("ubuntu-dev.lan")
        ));
        assert!(is_local_host("ubuntu-dev.lan", &[], Some("ubuntu-dev.lan")));
        assert!(!is_local_host(
            "ubuntu-dev.other.example",
            &[],
            Some("ubuntu-dev.lan")
        ));
        assert!(!is_local_host(
            "remote-host",
            &configured,
            Some("ubuntu-dev")
        ));
        assert!(!is_local_host("localhost", &[], Some("ubuntu-dev")));
    }
}
