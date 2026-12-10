//! Remote worker RPC loop: workspace lifecycle, command execution, and artifact collection.
pub(crate) mod locations;
mod process;
mod pty;
mod workspace;

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus};

use anyhow::{Context, Result, ensure};

use crate::paths::{path_string, require_within};
use crate::protocol::{
    CargoMessageFormat, REQUEST, RESPONSE, RunRequest, WorkerRequest, WorkerResponse, read_frame,
    write_frame,
};
use crate::tools::{cache, cargo, collection};

use process::{NonblockingGuard, Process};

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
                let result = workspace::remove(Path::new(&base), Path::new(&root));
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
) -> Result<(WorkerResponse, workspace::WorkspaceLock)> {
    let resolved = locations::resolve(root, project, |name| std::env::var_os(name))?;
    locations::create_private(&resolved.root)?;
    let (root, lock) = workspace::create(&resolved.root)?;
    locations::create_private(&resolved.cache)?;
    let executable = std::env::current_exe()
        .ok()
        .and_then(|path| fs::canonicalize(&path).ok().or(Some(path)))
        .and_then(|path| path_string(&path).ok());
    Ok((
        WorkerResponse::Prepared {
            base: path_string(&resolved.root.canonicalize()?)?,
            cache_root: path_string(&resolved.cache.canonicalize()?)?,
            root: path_string(&root)?,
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
pub(super) enum StdoutMode {
    RelayOnly,
    CaptureOnly,
    CaptureAndRelay,
}

fn execute(request: &RunRequest, input: &mut File, output: &mut impl Write) -> WorkerResponse {
    let mut request = request.clone();
    let prepared = match cache::prepare(&request) {
        Ok(prepared) => prepared,
        Err(error) => return error_response("execution", error),
    };
    for (name, value) in prepared.env {
        request.env.entry(name).or_insert(value);
    }
    let (exec_argv, stdout_mode) = match &request.cargo_run {
        Some(run_options) => {
            let argv = match cargo::prepare_run_build_argv(&request, run_options) {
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
                match cargo::resolve_run_artifact(&request, run_options, &captured_stdout) {
                    Ok(artifact) => Some(artifact),
                    Err(error) => return error_response("collection", error),
                }
            }
            None => None,
        };
        if prepared.flatten_cargo_default_target
            && !cargo::is_no_op_invocation(&request.argv)
            && let Err(error) = cargo::flatten_default_target_output(&request, artifact.as_mut())
        {
            return error_response("collection", error);
        }
        let files =
            match collection::collect_with_flatten(&request, prepared.flatten_cargo_default_target)
            {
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
    require_within(&cwd, &root)?;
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

#[cfg(test)]
mod tests {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::process::INITIAL_STDIN_CREDIT;
    use super::*;
    use crate::protocol::{
        Frame, RESIZE, SIGNAL, STDERR, STDIN, STDIN_CREDIT, STDIN_EOF, STDOUT, TTY, TerminalSize,
        TerminalState,
    };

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
