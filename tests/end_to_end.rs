#![cfg(unix)]

use std::fs;
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    local: PathBuf,
    remote: PathBuf,
    bin: PathBuf,
    home: PathBuf,
    audit: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        assert!(Command::new("rsync").arg("--version").output().is_ok());
        assert!(Command::new("python3").arg("--version").output().is_ok());
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("local checkout ' odd");
        let remote = temp.path().join("remote mirror ' odd");
        let bin = temp.path().join("bin");
        let home = temp.path().join("home");
        let audit = temp.path().join("invocations.jsonl");
        for path in [&local, &remote, &bin, &home] {
            fs::create_dir_all(path).unwrap();
        }
        let runner = bin.join("rbuild runner ' literal");
        symlink(env!("CARGO_BIN_EXE_rbuild"), &runner).unwrap();
        executable(
            &bin.join("ssh"),
            r#"#!/usr/bin/env python3
import os, sys
args = sys.argv[1:]
while args and args[0] in ('-T', '--'):
    args.pop(0)
if not args or args.pop(0) != 'test-host':
    sys.exit('unexpected fake SSH destination')
if os.environ.get('RBUILD_TEST_SSH_LOG'):
    with open(os.environ['RBUILD_TEST_SSH_LOG'], 'a') as log:
        log.write(' '.join(args) + '\n')
allowed = {
    'PATH', 'HOME', 'CARGO_HOME', 'RUSTUP_HOME', 'RUSTC_WRAPPER',
    'TMPDIR', 'LANG', 'LC_ALL', 'XDG_STATE_HOME', 'XDG_CACHE_HOME',
}
env = {
    k: v for k, v in os.environ.items()
    if k in allowed or k.startswith('RBUILD_TEST_')
}
for k, v in os.environ.items():
    if k.startswith('RBUILD_REMOTE_ENV_'):
        env[k[len('RBUILD_REMOTE_ENV_'):]] = v
env['RBUILD_REMOTE_BASE'] = 'remote-default'
os.execve('/bin/sh', ['sh', '-c', ' '.join(args)], env)
"#,
        );
        executable(
            &bin.join("cargo"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time
args = sys.argv[1:]
if '--help' in args or '-h' in args or '--version' in args or '-V' in args:
    sys.stdout.buffer.write(b'cargo help output\n')
    sys.exit(0)
chdir = None
i = 0
while i < len(args):
    arg = args[i]
    if arg == '--':
        break
    if arg == '-C' and i + 1 < len(args):
        chdir = args[i + 1]
        i += 2
        continue
    if arg.startswith('-C') and len(arg) > 2:
        chdir = arg[2:]
    i += 1
if chdir:
    os.chdir(chdir)
record = {'argv': args, 'cwd': os.getcwd(), 'rustflags': os.getenv('RUSTFLAGS'),
          'label': os.getenv('BUILD_LABEL'), 'empty': os.getenv('EMPTY_VALUE'),
          'backtrace': os.getenv('RUST_BACKTRACE'), 'base': os.getenv('RBUILD_REMOTE_BASE'),
          'unforwarded': os.getenv('UNFORWARDED_SECRET'),
          'inputs': sorted(str(p.relative_to(pathlib.Path.cwd())) for p in pathlib.Path.cwd().rglob('*') if p.is_file()),
          'source': pathlib.Path('source.txt').read_text() if pathlib.Path('source.txt').exists() else None,
          'cargo_home': os.getenv('CARGO_HOME'), 'build_dir': os.getenv('CARGO_BUILD_BUILD_DIR'),
          'wrapper': os.getenv('RUSTC_WRAPPER'), 'build_target': os.getenv('CARGO_BUILD_TARGET'),
          'git_fetch_with_cli': os.getenv('CARGO_NET_GIT_FETCH_WITH_CLI'),
          'net_offline': os.getenv('CARGO_NET_OFFLINE')}
cache = pathlib.Path(os.environ['CARGO_HOME']) / 'fixture-cache'
record['shared_cache_hit'] = cache.exists()
cache.parent.mkdir(parents=True, exist_ok=True)
cache.write_bytes(b'collected executable\x00\xff')
with open(os.environ['RBUILD_TEST_AUDIT'], 'a') as f:
    f.write(json.dumps(record) + '\n')
if os.environ.get('RBUILD_TEST_GATE'):
    gate = pathlib.Path(os.environ['RBUILD_TEST_GATE'])
    marker = gate / os.environ['BUILD_LABEL']
    tmp = gate / (os.environ['BUILD_LABEL'] + '.part')
    tmp.write_text(os.getcwd())
    tmp.replace(marker)
    deadline = time.monotonic() + 15
    while not (gate / 'release').exists():
        if time.monotonic() > deadline: sys.exit('concurrent invocation did not start')
        time.sleep(0.01)
if os.environ.get('RBUILD_TEST_FAIL'):
    sys.stderr.buffer.write(b'failure from native command\n')
    sys.exit(37)
if 'check' in args or 'c' in args:
    sys.exit(0)
root = pathlib.Path.cwd()
while not (root / 'Cargo.toml').exists():
    root = root.parent
target = os.getenv('CARGO_TARGET_DIR') or os.getenv('CARGO_BUILD_TARGET_DIR') or str(root / 'target')
triple = os.getenv('CARGO_BUILD_TARGET')
release = False
for i, arg in enumerate(args):
    if arg == '--': break
    if arg == '--target': triple = args[i + 1]
    if arg.startswith('--target='): triple = arg.split('=', 1)[1]
    if arg == '--target-dir': target = args[i + 1]
    if arg.startswith('--target-dir='): target = arg.split('=', 1)[1]
    if arg in ('--release', '-r') or (arg.startswith('-') and not arg.startswith('--') and arg[1:].isalpha() and 'r' in arg[1:]):
        release = True
profile = 'release' if release else 'debug'
out = pathlib.Path(target)
if triple: out = out / triple
out = out / profile
(out / 'deps').mkdir(parents=True, exist_ok=True)
if os.environ.get('RBUILD_TEST_ESCAPE_LINK'):
    (out / 'deps' / 'escape').symlink_to(os.environ['RBUILD_TEST_ESCAPE_LINK'])
binary = out / 'api'
if not binary.exists():
    binary.write_bytes(os.environ['BUILD_LABEL'].encode() if os.environ.get('RBUILD_TEST_GATE') else cache.read_bytes())
    binary.chmod(0o755)
(out / 'deps' / 'extra-cache').write_text('extra matching files are allowed')
lockfile = root / 'Cargo.lock'
if not lockfile.exists(): lockfile.write_text('# fake fixture lockfile\n')
sys.stdout.buffer.write(b'native stdout\x00\xff\n')
sys.stderr.buffer.write(b'native stderr\x00\xfe\n')
"#,
        );
        fs::write(
            local.join("rbuild.toml"),
            format!(
                "[remote]\nhost = \"test-host\"\nrunner = {}\nroot = {}\n\n[env]\nforward = [\"BUILD_LABEL\", \"EMPTY_VALUE\", \"RUST_BACKTRACE\"]\n\n[env.set]\nRUST_BACKTRACE = \"project-value\"\n",
                toml_string(&runner), toml_string(&remote)
            ),
        )
        .unwrap();
        fs::write(
            local.join("Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            local.join(".rbuildignore"),
            ".git\ntarget/\nnode_modules/\nignored/\n",
        )
        .unwrap();
        fs::write(local.join(".gitignore"), "gitignored-input.txt\n").unwrap();
        fs::write(local.join("gitignored-input.txt"), "must sync").unwrap();
        fs::write(local.join("source.txt"), "source input").unwrap();
        Self {
            _temp: temp,
            local,
            remote,
            bin,
            home,
            audit,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rbuild"));
        command
            .args(args)
            .current_dir(&self.local)
            .env_clear()
            .env(
                "PATH",
                format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("HOME", &self.home)
            .env("CARGO_HOME", self.home.join("cargo"))
            .env("RBUILD_TEST_AUDIT", &self.audit)
            .env("RUSTFLAGS", "-D warnings")
            .env("BUILD_LABEL", "label with spaces; $(literal)")
            .env("EMPTY_VALUE", "")
            .env("RUST_BACKTRACE", "local-value")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn target(&self, path: &str) -> PathBuf {
        self.local.join("target").join(path)
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn invocations(&self) -> Vec<Value> {
        fs::read_to_string(&self.audit)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn toml_string(path: &Path) -> String {
    serde_json::to_string(path.to_str().unwrap()).unwrap()
}

#[test]
fn host_only_configuration_resolves_persistent_remote_defaults_and_cleans_workspaces() {
    let fixture = Fixture::new();
    let bin = fixture.home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    symlink(env!("CARGO_BIN_EXE_rbuild"), bin.join("rbuild")).unwrap();
    fs::write(
        fixture.local.join("rbuild.toml"),
        "[remote]\nhost='test-host'\n",
    )
    .unwrap();
    let state = fixture._temp.path().join("persistent state ' literal");
    let cache = fixture._temp.path().join("persistent cache ' literal");
    for _ in 0..2 {
        success(
            &fixture
                .command(&["cargo", "build"])
                .env("XDG_STATE_HOME", &state)
                .env("XDG_CACHE_HOME", &cache)
                .output()
                .unwrap(),
        );
    }
    let recorded = fixture.invocations();
    let first = Path::new(recorded[0]["cwd"].as_str().unwrap());
    let second = Path::new(recorded[1]["cwd"].as_str().unwrap());
    assert_ne!(first, second);
    assert!(!first.exists() && !second.exists());
    assert!(first.starts_with(state.canonicalize().unwrap()));
    let projects: Vec<_> = fs::read_dir(state.join("rbuild/projects"))
        .unwrap()
        .collect();
    assert_eq!(projects.len(), 1);
    let key = projects[0].as_ref().unwrap().file_name();
    let shared = cache
        .canonicalize()
        .unwrap()
        .join("rbuild/projects")
        .join(&key)
        .join("cargo-build");
    assert_eq!(recorded[0]["build_dir"], shared.to_str().unwrap());
    assert_eq!(recorded[1]["build_dir"], recorded[0]["build_dir"]);
    assert_eq!(
        recorded[0]["cargo_home"],
        fixture.home.join("cargo").to_str().unwrap()
    );
    // Unset XDG variables fall back to the remote HOME, not the client HOME or /tmp.
    success(&fixture.run(&["cargo", "build"]));
    assert!(
        fixture
            .home
            .join(".local/state/rbuild/projects")
            .join(&key)
            .is_dir()
    );
    assert!(
        fixture
            .home
            .join(".cache/rbuild/projects")
            .join(key)
            .is_dir()
    );
}

fn executable(path: &Path, source: &str) {
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "status={:?}, stderr={}, stdout={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn executes_once_preserves_environment_and_collects_broad_outputs() {
    let fixture = Fixture::new();
    let output = fixture.run(&["cargo", "build"]);
    success(&output);
    assert_eq!(output.stdout, b"native stdout\x00\xff\n");
    assert_eq!(output.stderr, b"native stderr\x00\xfe\n");
    let calls = fixture.invocations();
    assert_eq!(calls.len(), 1, "there must be no second Cargo invocation");
    assert_eq!(calls[0]["argv"], serde_json::json!(["build"]));
    assert_eq!(calls[0]["rustflags"], "-D warnings");
    assert_eq!(calls[0]["label"], "label with spaces; $(literal)");
    assert_eq!(calls[0]["empty"], "");
    assert_eq!(calls[0]["backtrace"], "project-value");
    assert_eq!(calls[0]["base"], "remote-default");
    assert_eq!(calls[0]["build_target"], env!("RBUILD_TARGET"));
    assert_eq!(
        fs::read(fixture.target("debug/api")).unwrap(),
        b"collected executable\x00\xff"
    );
    assert_ne!(
        fs::metadata(fixture.target("debug/api"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    assert!(fixture.target("debug/deps/extra-cache").exists());
    assert!(fixture.local.join("Cargo.lock").exists());
    assert!(
        calls[0]["inputs"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("gitignored-input.txt"))
    );
    assert!(
        !Path::new(calls[0]["cwd"].as_str().unwrap()).exists(),
        "completed workspaces are removed after collection"
    );
}

#[test]
fn explicit_target_flags_and_forwarded_environment_select_collected_outputs() {
    let target = "x86_64-unknown-linux-musl";
    for args in [
        vec!["cargo", "build", "--target", target],
        vec!["cargo", "build", "--target=x86_64-unknown-linux-musl"],
        vec!["cargo", "build"],
    ] {
        let fixture = Fixture::new();
        let mut command = fixture.command(&args);
        if args.len() == 2 {
            command.env("CARGO_BUILD_TARGET", target);
        }
        success(&command.output().unwrap());
        assert!(
            fixture
                .local
                .join("target")
                .join(target)
                .join("debug/api")
                .exists()
        );
        assert_eq!(
            fixture.invocations()[0]["argv"],
            serde_json::json!(&args[1..])
        );
    }
}

#[test]
fn worker_builds_and_collects_for_a_different_client_platform() {
    use rbuild::protocol::{
        REQUEST, RESPONSE, RunRequest, TerminalState, WorkerRequest, WorkerResponse, read_frame,
        write_frame,
    };
    use std::collections::BTreeMap;

    let fixture = Fixture::new();
    let target = if env!("RBUILD_TARGET") == "aarch64-apple-darwin" {
        "x86_64-unknown-linux-gnu"
    } else {
        "aarch64-apple-darwin"
    };
    let root = fixture
        .local
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let request = WorkerRequest::Run {
        request: RunRequest {
            root: root.clone(),
            cwd: root,
            cache_root: None,
            client_target: Some(target.into()),
            argv: vec!["cargo".into(), "build".into()],
            env: BTreeMap::new(),
            terminal: TerminalState::default(),
            cargo_run: None,
        },
    };
    let mut child = fixture
        .command(&["worker"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut worker_stdin = child.stdin.take().unwrap();
    let mut worker_stdout = child.stdout.take().unwrap();
    write_frame(
        &mut worker_stdin,
        REQUEST,
        &serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    let mut finished = false;
    while let Some(frame) = read_frame(&mut worker_stdout).unwrap() {
        if frame.kind == RESPONSE {
            let response: WorkerResponse = serde_json::from_slice(&frame.payload).unwrap();
            let WorkerResponse::Finished {
                exit_code,
                files,
                run_artifact: None,
            } = response
            else {
                panic!("unexpected worker response: {response:?}");
            };
            assert_eq!(exit_code, 0);
            assert!(files.contains(&"target/debug/api".to_owned()), "{files:?}");
            assert!(
                !files.iter().any(|path| path.contains(target)),
                "default client target outputs must flatten to target/<profile>/: {files:?}"
            );
            finished = true;
            break;
        }
    }
    drop(worker_stdin);
    let output = child.wait_with_output().unwrap();
    success(&output);
    assert!(finished);
    assert_eq!(fixture.invocations()[0]["build_target"], target);
}

#[test]
fn fresh_invocations_sync_current_inputs_and_reuse_only_shared_native_caches() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.remote.join("node_modules")).unwrap();
    fs::write(fixture.remote.join("node_modules/remote-only"), "keep").unwrap();
    fs::create_dir_all(fixture.local.join("ignored")).unwrap();
    fs::write(fixture.local.join("ignored/local-only"), "do not sync").unwrap();
    success(&fixture.run(&["cargo", "build"]));
    fs::rename(
        fixture.local.join("source.txt"),
        fixture.local.join("renamed.txt"),
    )
    .unwrap();
    fs::write(fixture.local.join("source.txt"), "new source").unwrap();
    fs::remove_file(fixture.local.join("gitignored-input.txt")).unwrap();
    fs::remove_file(fixture.target("debug/api")).unwrap();
    fs::write(fixture.target("debug/unrelated-local"), "keep locally").unwrap();
    success(&fixture.run(&["cargo", "build"]));
    let calls = fixture.invocations();
    assert_ne!(calls[0]["cwd"], calls[1]["cwd"]);
    assert_eq!(calls[0]["shared_cache_hit"], false);
    assert_eq!(calls[1]["shared_cache_hit"], true);
    assert_eq!(calls[0]["cargo_home"], calls[1]["cargo_home"]);
    let inputs = calls[1]["inputs"].as_array().unwrap();
    assert!(inputs.contains(&serde_json::json!("renamed.txt")));
    for absent in [
        "gitignored-input.txt".to_owned(),
        "ignored/local-only".to_owned(),
        "target/debug/api".to_owned(),
        "target/debug/unrelated-local".to_owned(),
    ] {
        assert!(
            !inputs.contains(&serde_json::json!(absent)),
            "unexpected input: {absent}"
        );
    }
    assert_eq!(calls[1]["source"], "new source");
    assert_eq!(
        fs::read_to_string(fixture.remote.join("node_modules/remote-only")).unwrap(),
        "keep"
    );
    assert!(fixture.target("debug/api").exists());
    assert_eq!(
        fs::read_to_string(fixture.target("debug/unrelated-local")).unwrap(),
        "keep locally"
    );
}

#[test]
fn release_selection_does_not_change_argument_order() {
    let fixture = Fixture::new();
    success(&fixture.run(&["cargo", "build", "--bin", "api", "--release"]));
    assert!(fixture.target("release/api").exists());
    assert!(!fixture.target("debug/api").exists());
    assert_eq!(
        fixture.invocations()[0]["argv"],
        serde_json::json!(["build", "--bin", "api", "--release"])
    );
}

#[test]
fn absolute_declared_paths_map_without_shell_expansion() {
    let fixture = Fixture::new();
    let manifest = fixture.local.join("Cargo.toml");
    let target = fixture.local.join("target/custom build ' literal");
    let output = fixture.run(&[
        "cargo",
        "build",
        "--manifest-path",
        manifest.to_str().unwrap(),
        "--target-dir",
        target.to_str().unwrap(),
    ]);
    success(&output);
    assert!(target.join("debug/api").exists());
    let args = fixture.invocations()[0]["argv"].as_array().unwrap().clone();
    assert_eq!(
        args[2],
        Path::new(fixture.invocations()[0]["cwd"].as_str().unwrap())
            .join("Cargo.toml")
            .to_str()
            .unwrap()
    );
    assert_eq!(
        args[4],
        Path::new(fixture.invocations()[0]["cwd"].as_str().unwrap())
            .join("target/custom build ' literal")
            .to_str()
            .unwrap()
    );
}

#[test]
fn command_failure_preserves_status_and_skips_collection() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.target("debug")).unwrap();
    fs::write(fixture.target("debug/api"), "previous result").unwrap();
    let output = fixture
        .command(&["cargo", "build"])
        .env("RBUILD_TEST_FAIL", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(37));
    assert_eq!(output.stderr, b"failure from native command\n");
    assert_eq!(
        fs::read_to_string(fixture.target("debug/api")).unwrap(),
        "previous result"
    );
    assert_eq!(fixture.invocations().len(), 1);
    let failed_root = PathBuf::from(fixture.invocations()[0]["cwd"].as_str().unwrap());
    assert!(failed_root.is_dir(), "failed workspaces are retained");
    success(&fixture.run(&["cargo", "build"]));
    assert_ne!(
        fixture.invocations()[0]["cwd"],
        fixture.invocations()[1]["cwd"]
    );
    assert!(
        failed_root.is_dir(),
        "a subsequent invocation must not reuse or remove failed workspaces"
    );
}

#[test]
fn arbitrary_program_gets_literal_arguments_and_binary_stdin() {
    let fixture = Fixture::new();
    let program = fixture.bin.join("literal-io");
    executable(
        &program,
        r#"#!/usr/bin/env python3
import json, sys
sys.stderr.buffer.write(json.dumps(sys.argv[1:]).encode())
sys.stdout.buffer.write(sys.stdin.buffer.read())
"#,
    );
    let args = [
        "--remote",
        "literal-io",
        "a b",
        "$(touch SHOULD_NOT_EXIST)",
        "x;y",
        "'quoted'",
        "--",
        "--release",
    ];
    let mut child = fixture
        .command(&args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"input\x00\xff\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    success(&output);
    assert_eq!(output.stdout, b"input\x00\xff\n");
    assert_eq!(
        serde_json::from_slice::<Vec<String>>(&output.stderr).unwrap(),
        args[2..]
    );
    assert!(!fixture.remote.join("SHOULD_NOT_EXIST").exists());
}

#[test]
fn interrupt_reaches_command_when_it_ignores_large_piped_stdin() {
    let fixture = Fixture::new();
    executable(
        &fixture.bin.join("ignore-stdin"),
        r#"#!/usr/bin/env python3
import signal, sys, time
signal.signal(signal.SIGINT, lambda number, frame: sys.exit(77))
print('ready', flush=True)
time.sleep(60)
"#,
    );
    let mut child = fixture
        .command(&["--remote", "ignore-stdin"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let sender = std::thread::spawn(move || {
        let _ = stdin.write_all(&vec![b'x'; 1024 * 1024]);
    });
    let stdout = child.stdout.take().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut stdout = std::io::BufReader::new(stdout);
        let mut bytes = Vec::new();
        stdout.read_until(b'\n', &mut bytes).unwrap();
        ready_tx.send(bytes.clone()).unwrap();
        stdout.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let ready = ready_rx.recv_timeout(std::time::Duration::from_secs(15));
    if ready.is_err() {
        let _ = child.kill();
    }
    assert_eq!(ready.unwrap(), b"ready\n");
    // Give the client enough time to fill the advertised input window.
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("interrupt was blocked behind unread command input");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(77),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(reader.join().unwrap(), b"ready\n");
    sender.join().unwrap();
}

#[test]
fn concurrent_invocations_through_remote_aliases_keep_sources_and_targets_separate() {
    let first = Fixture::new();
    let second = Fixture::new();
    let alias = second._temp.path().join("remote alias");
    symlink(&first.remote, &alias).unwrap();
    let config_path = second.local.join("rbuild.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace(&toml_string(&second.remote), &toml_string(&alias));
    fs::write(config_path, config).unwrap();
    fs::write(second.local.join("source.txt"), "second build source").unwrap();
    let gate = first._temp.path().join("gate");
    fs::create_dir(&gate).unwrap();
    let mut a = first
        .command(&["cargo", "build"])
        .env("BUILD_LABEL", "first")
        .env("RBUILD_TEST_GATE", &gate)
        .spawn()
        .unwrap();
    let mut b = second
        .command(&["cargo", "build"])
        .env("BUILD_LABEL", "second")
        .env("RBUILD_TEST_GATE", &gate)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !(gate.join("first").exists() && gate.join("second").exists()) {
        if std::time::Instant::now() > deadline {
            fs::write(gate.join("release"), "").unwrap();
            let _ = a.kill();
            let _ = b.kill();
            panic!("both builds must start before either is allowed to finish");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let root_a = PathBuf::from(fs::read_to_string(gate.join("first")).unwrap());
    let root_b = PathBuf::from(fs::read_to_string(gate.join("second")).unwrap());
    assert_ne!(root_a, root_b);
    assert_eq!(
        fs::read_to_string(root_a.join("source.txt")).unwrap(),
        "source input"
    );
    assert_eq!(
        fs::read_to_string(root_b.join("source.txt")).unwrap(),
        "second build source"
    );
    fs::write(gate.join("release"), "").unwrap();
    success(&a.wait_with_output().unwrap());
    success(&b.wait_with_output().unwrap());
    assert_eq!(fs::read(first.target("debug/api")).unwrap(), b"first");
    assert_eq!(fs::read(second.target("debug/api")).unwrap(), b"second");
    assert!(!root_a.exists());
    assert!(!root_b.exists());
}

#[test]
fn cargo_rejects_shared_output_directories_before_launch() {
    let fixture = Fixture::new();
    let shared = fixture._temp.path().join("shared-target");
    let output = fixture.run(&["cargo", "build", "--target-dir", shared.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("inside this invocation's workspace"));
    assert!(!shared.exists());
    assert!(!fixture.audit.exists());
    let output = fixture
        .command(&["cargo", "b"])
        .env("CARGO_BUILD_TARGET_DIR", &shared)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Cargo target directory"));
    assert!(!shared.exists());
    assert!(!fixture.audit.exists());
}

#[test]
fn real_cargo_reuses_native_dependency_and_build_caches_in_fresh_workspaces() {
    let fixture = Fixture::new();
    let cargo = std::env::var_os("CARGO").expect("Cargo supplies its executable to tests");
    fs::remove_file(fixture.bin.join("cargo")).unwrap();
    symlink(cargo, fixture.bin.join("cargo")).unwrap();
    let dependency = fixture._temp.path().join("dependency");
    fs::create_dir_all(dependency.join("src")).unwrap();
    fs::write(
        dependency.join("Cargo.toml"),
        "[package]\nname='cached_dep'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(
        dependency.join("src/lib.rs"),
        "pub fn value() -> &'static str { if cfg!(debug_assertions) { \"cached dependency\" } else { \"changed flags dependency\" } }\n",
    )
    .unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=rbuild test",
            "-c",
            "user.email=rbuild@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        success(
            &Command::new("git")
                .args(args)
                .current_dir(&dependency)
                .output()
                .unwrap(),
        );
    }
    fs::write(fixture.local.join("Cargo.toml"), format!(
        "[package]\nname='api'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ncached_dep={{git='file://{}'}}\n",
        dependency.canonicalize().unwrap().display())).unwrap();
    fs::create_dir(fixture.local.join("src")).unwrap();
    fs::write(
        fixture.local.join("src/main.rs"),
        "fn main() { println!(\"first {}\", cached_dep::value()); }\n",
    )
    .unwrap();
    let wrapper = fixture.bin.join("compiler-cache-wrapper");
    executable(
        &wrapper,
        r#"#!/bin/sh
printf '%s\n' "$PWD" >> "$RBUILD_TEST_AUDIT"
case "$*" in
  *"--crate-name cached_dep"*) printf 'compiled\n' >> "$RBUILD_TEST_COMPILES" ;;
esac
exec "$@"
"#,
    );
    let build_cache = fixture.remote.join(".rbuild/cargo-build");
    let compiles = fixture._temp.path().join("dependency-compiles");
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rustup"));
    let native = |args: &[&str], rustflags: &str| {
        fixture
            .command(args)
            .env("RUSTFLAGS", rustflags)
            .env("RUSTUP_HOME", &rustup_home)
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RBUILD_TEST_COMPILES", &compiles)
            .output()
            .unwrap()
    };
    success(&native(&["cargo", "build"], "-D warnings"));
    assert!(fixture.home.join("cargo/git/db").is_dir());
    assert!(build_cache.is_dir());
    assert_eq!(fs::read_to_string(&compiles).unwrap(), "compiled\n");
    let first_cwd = fs::read_to_string(&fixture.audit)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned();
    assert!(!Path::new(&first_cwd).exists());
    assert_eq!(
        Command::new(fixture.target("debug/api"))
            .output()
            .unwrap()
            .stdout,
        b"first cached dependency\n"
    );
    // The second build has no source checkout or target directory to reuse and
    // cannot fetch its dependency again. Cargo's native caches remain available.
    fs::rename(&dependency, dependency.with_file_name("unavailable-origin")).unwrap();
    fs::remove_dir_all(fixture.local.join("target")).unwrap();
    fs::write(&fixture.audit, "").unwrap();
    let main_rs = fixture.local.join("src/main.rs");
    fs::write(
        &main_rs,
        "fn main() { println!(\"second {}\", cached_dep::value()); }\n",
    )
    .unwrap();
    // Simulate the local client's clock lagging behind the remote worker's clock
    // by 10 seconds to ensure upload timestamps never poison Cargo's build-dir cache.
    fs::File::open(&main_rs)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10))
        .unwrap();
    success(&native(&["cargo", "build", "--offline"], "-D warnings"));
    assert_eq!(
        fs::read_to_string(&compiles).unwrap(),
        "compiled\n",
        "Cargo should reuse the dependency's native compiled cache"
    );
    let second_cwd = fs::read_to_string(&fixture.audit)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned();
    assert_ne!(first_cwd, second_cwd);
    assert!(!Path::new(&second_cwd).exists());
    assert_eq!(
        Command::new(fixture.target("debug/api"))
            .output()
            .unwrap()
            .stdout,
        b"second cached dependency\n"
    );
    // A different compiler configuration must not reuse an incompatible rlib.
    // The resulting executable changes, then another fresh invocation can reuse
    // this configuration's compiled dependency without compiling it again.
    for _ in 0..2 {
        success(&native(
            &["cargo", "build", "--offline"],
            "-D warnings -C debug-assertions=no",
        ));
        assert_eq!(
            fs::read_to_string(&compiles).unwrap(),
            "compiled\ncompiled\n"
        );
        assert_eq!(
            Command::new(fixture.target("debug/api"))
                .output()
                .unwrap()
                .stdout,
            b"second changed flags dependency\n"
        );
    }
}

fn require_pnpm() {
    assert!(
        Command::new("pnpm").arg("--version").output().is_ok(),
        "install pnpm to run the end-to-end suite"
    );
    assert!(Command::new("node").arg("--version").output().is_ok());
}

#[test]
fn pnpm_preserves_script_arguments_collects_workspaces_and_never_auto_installs() {
    require_pnpm();
    let fixture = Fixture::new();
    let pnpm = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("pnpm"))
        .find(|path| path.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    executable(
        &fixture.bin.join("pnpm"),
        &format!(
            r#"#!/usr/bin/env python3
import json, os, sys
with open(os.environ['RBUILD_TEST_AUDIT'], 'a') as audit:
    audit.write(json.dumps({{'argv': sys.argv[1:], 'cwd': os.getcwd()}}) + '\n')
pnpm = {}
os.execv(pnpm, [pnpm] + sys.argv[1:])
"#,
            serde_json::to_string(pnpm.to_str().unwrap()).unwrap()
        ),
    );
    fs::write(
        fixture.local.join("package.json"),
        r#"{"name":"workspace","private":true}"#,
    )
    .unwrap();
    fs::write(
        fixture.local.join("pnpm-workspace.yaml"),
        "packages: ['packages/*']\n",
    )
    .unwrap();
    for name in ["one", "two"] {
        let package = fixture.local.join("packages").join(name);
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("package.json"), format!(r#"{{"name":"{name}","version":"1.0.0","files":["custom"],"scripts":{{"build":"node build.cjs","preinstall":"node -e \"process.exit(93)\""}}}}"#)).unwrap();
        fs::write(package.join("build.cjs"), r#"
const fs = require('node:fs');
fs.mkdirSync('custom', {recursive:true});
fs.writeFileSync('custom/args.json', JSON.stringify({args: process.argv.slice(2), cwd: process.cwd(), nodeEnv: process.env.NODE_ENV}));
process.stdout.write('script stdout\x00\xff\n');
process.stderr.write('script stderr\x00\xfe\n');
"#).unwrap();
    }
    fs::write(
        fixture.local.join(".rbuildignore"),
        ".git\ntarget/\nnode_modules/\ncustom/\n",
    )
    .unwrap();
    let unmapped = fixture.local.join("script-owned-path");
    let output = fixture
        .command(&[
            "pnpm",
            "--filter",
            "one",
            "run",
            "build",
            "--dir",
            unmapped.to_str().unwrap(),
            "$(literal); spaced argument",
        ])
        .env("NODE_ENV", "test")
        .output()
        .unwrap();
    success(&output);
    let record: Value = serde_json::from_slice(
        &fs::read(fixture.local.join("packages/one/custom/args.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        record["args"],
        serde_json::json!(["--dir", unmapped, "$(literal); spaced argument"])
    );
    assert_eq!(record["nodeEnv"], "test");
    assert!(!Path::new(record["cwd"].as_str().unwrap()).exists());
    assert!(!fixture.local.join("packages/two/custom").exists());
    assert!(!fixture.local.join("node_modules").exists());
    assert_eq!(
        fixture.invocations().len(),
        1,
        "rbuild must run only the supplied command"
    );
    assert_eq!(
        fixture.invocations()[0]["argv"],
        serde_json::json!([
            "--filter",
            "one",
            "run",
            "build",
            "--dir",
            unmapped,
            "$(literal); spaced argument"
        ])
    );
    success(&fixture.run(&["pnpm", "-r", "build"]));
    assert!(
        fixture
            .local
            .join("packages/two/custom/args.json")
            .is_file()
    );
    let one = fixture.local.join("packages/one");
    success(&fixture.run(&[
        "pnpm",
        "--dir",
        one.to_str().unwrap(),
        "run-script",
        "build",
    ]));
    let archives = fixture.local.join("archives");
    success(&fixture.run(&[
        "pnpm",
        "-C",
        one.to_str().unwrap(),
        "pack",
        "--pack-destination",
        archives.to_str().unwrap(),
    ]));
    assert!(archives.join("one-1.0.0.tgz").is_file());
    let invocations = fixture.invocations().len();
    let outside = fixture._temp.path().join("shared-node-modules");
    let rejected = fixture.run(&["pnpm", "--modules-dir", outside.to_str().unwrap(), "build"]);
    assert!(!rejected.status.success());
    assert_eq!(
        fixture.invocations().len(),
        invocations,
        "invalid output paths must be rejected before launch"
    );
    let failed = fixture.run(&["--remote", "pnpm", "exec", "node", "-e", "process.exit(37)"]);
    assert_eq!(failed.status.code(), Some(37));
}

struct TarballServer {
    url: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TarballServer {
    fn new(tarball: Vec<u8>, version: &str) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let mut digest = Command::new("python3").args(["-c", "import base64,hashlib,sys; sys.stdout.write('sha512-'+base64.b64encode(hashlib.sha512(sys.stdin.buffer.read()).digest()).decode())"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        digest.stdin.take().unwrap().write_all(&tarball).unwrap();
        let digest = digest.wait_with_output().unwrap();
        success(&digest);
        let integrity = String::from_utf8(digest.stdout).unwrap();
        let metadata = serde_json::to_vec(&serde_json::json!({
            "name":"cached-dep", "dist-tags":{"latest":version},
            "time":{version:"2020-01-01T00:00:00.000Z"},
            "versions":{version:{"name":"cached-dep", "version":version,
                "scripts":{"install":"node build.cjs"}, "hasInstallScript":true,
                "dist":{"tarball":format!("{url}cached-dep.tgz"),"integrity":integrity}}}
        }))
        .unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            while !stopping.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                            .unwrap();
                        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        let body = if line.contains(".tgz ") {
                            &tarball
                        } else {
                            &metadata
                        };
                        line.clear();
                        while reader.read_line(&mut line).unwrap() > 0 {
                            if line == "\r\n" {
                                break;
                            }
                            line.clear();
                        }
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                        stream.write_all(body).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10))
                    }
                    Err(error) => panic!("serve test tarball: {error}"),
                }
            }
        });
        Self {
            url,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for TarballServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn native_pnpm_dependency(version: &str) -> Vec<u8> {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("package");
    fs::create_dir(&package).unwrap();
    fs::write(package.join("package.json"), format!(r#"{{"name":"cached-dep","version":"{version}","scripts":{{"install":"node build.cjs"}}}}"#)).unwrap();
    fs::write(
        package.join("main.c"),
        format!("#include <stdio.h>\nint main(void) {{ puts(\"{version}\"); return 0; }}\n"),
    )
    .unwrap();
    fs::write(
        package.join("build.cjs"),
        r#"
const fs = require('node:fs');
require('node:child_process').execFileSync('cc', ['main.c', '-o', 'native-bin']);
fs.appendFileSync(process.env.RBUILD_TEST_COMPILES, require('./package.json').version + '\n');
"#,
    )
    .unwrap();
    let output = Command::new("tar")
        .args(["-czf", "-", "package"])
        .current_dir(temp.path())
        .output()
        .unwrap();
    success(&output);
    output.stdout
}

#[test]
fn real_pnpm_reuses_compiled_dependencies_offline_and_invalidates_changed_packages() {
    require_pnpm();
    let fixture = Fixture::new();
    let compiles = fixture._temp.path().join("dependency-compiles");
    let store = fixture._temp.path().join("native-pnpm-store");
    let mut settings = format!(
        "storeDir: {}\nallowBuilds:\n  cached-dep: true\nsideEffectsCache: true\nenableGlobalVirtualStore: false\nlockfileIncludeTarballUrl: true\n",
        toml_string(&store)
    );
    fs::write(fixture.local.join("pnpm-workspace.yaml"), &settings).unwrap();
    fs::write(
        fixture.local.join(".rbuildignore"),
        ".git\ntarget/\nnode_modules/\ndist/\n",
    )
    .unwrap();
    fs::write(fixture.local.join("build.cjs"), r#"
const fs = require('node:fs');
const version = require('node:child_process').execFileSync('./node_modules/cached-dep/native-bin', {encoding:'utf8'}).trim();
fs.mkdirSync('dist', {recursive:true});
fs.writeFileSync('dist/result.txt', fs.readFileSync('source.txt', 'utf8').trim() + ' ' + version);
fs.appendFileSync(process.env.RBUILD_TEST_AUDIT, process.cwd() + '\n');
if (process.env.RBUILD_TEST_GATE) {
    const path = require('node:path');
    const gate = process.env.RBUILD_TEST_GATE;
    fs.writeFileSync(path.join(gate, path.basename(process.cwd())), process.cwd());
    const deadline = Date.now() + 15000;
    while (!fs.existsSync(path.join(gate, 'release'))) {
        if (Date.now() > deadline) throw new Error('concurrent pnpm invocation did not start');
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);
    }
}
"#).unwrap();
    let run_build = |offline: bool| {
        let script = if offline { "build:offline" } else { "build" };
        fixture
            .command(&["pnpm", script])
            .env("RBUILD_TEST_COMPILES", &compiles)
            .output()
            .unwrap()
    };
    for (version, expected_compiles) in [("1.0.0", "1.0.0\n"), ("2.0.0", "1.0.0\n2.0.0\n")] {
        let server = TarballServer::new(native_pnpm_dependency(version), version);
        settings = settings
            .lines()
            .filter(|line| !line.starts_with("registry:"))
            .map(|line| format!("{line}\n"))
            .collect();
        settings.push_str(&format!("registry: {}\n", server.url));
        fs::write(fixture.local.join("pnpm-workspace.yaml"), &settings).unwrap();
        // pnpm 10 reads registry routing from .npmrc; newer versions also read
        // the workspace setting. Both must use this isolated test registry.
        fs::write(
            fixture.local.join(".npmrc"),
            format!("registry={}\n", server.url),
        )
        .unwrap();
        fs::write(
            fixture.local.join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "name":"cache-app",
                "version":"1.0.0",
                "scripts":{
                    "build":"pnpm install --no-frozen-lockfile && node build.cjs",
                    "build:offline":"pnpm install --offline --frozen-lockfile && node build.cjs"
                },
                "dependencies":{"cached-dep":version}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(fixture.local.join("source.txt"), "first").unwrap();
        success(&run_build(false));
        drop(server); // The second invocation cannot fetch the tarball again.
        assert!(store.is_dir());
        assert!(fixture.local.join("pnpm-lock.yaml").is_file());
        assert_eq!(fs::read_to_string(&compiles).unwrap(), expected_compiles);
        assert_eq!(
            fs::read_to_string(fixture.local.join("dist/result.txt")).unwrap(),
            format!("first {version}")
        );
        fs::remove_dir_all(fixture.local.join("dist")).unwrap();
        fs::write(fixture.local.join("source.txt"), "changed app").unwrap();
        success(&run_build(true));
        assert_eq!(
            fs::read_to_string(&compiles).unwrap(),
            expected_compiles,
            "fresh builds must reuse the native compiled cache"
        );
        assert_eq!(
            fs::read_to_string(fixture.local.join("dist/result.txt")).unwrap(),
            format!("changed app {version}")
        );
        assert!(!fixture.local.join("node_modules").exists());
    }
    // Concurrent builds share only pnpm's native cache; each gets private
    // links and can reach its build script before the other exits.
    let gate = fixture._temp.path().join("pnpm-gate");
    fs::create_dir(&gate).unwrap();
    let launch = || {
        fixture
            .command(&["pnpm", "build:offline"])
            .env("RBUILD_TEST_COMPILES", &compiles)
            .env("RBUILD_TEST_GATE", &gate)
            .spawn()
            .unwrap()
    };
    let first = launch();
    let second = launch();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while fs::read_dir(&gate).unwrap().count() != 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "concurrent pnpm builds did not reach their scripts"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    for entry in fs::read_dir(&gate).unwrap() {
        let workspace = PathBuf::from(fs::read_to_string(entry.unwrap().path()).unwrap());
        assert!(
            workspace
                .join("node_modules/cached-dep/native-bin")
                .is_file()
        );
    }
    fs::write(gate.join("release"), "").unwrap();
    success(&first.wait_with_output().unwrap());
    success(&second.wait_with_output().unwrap());
    assert_eq!(fs::read_to_string(&compiles).unwrap(), "1.0.0\n2.0.0\n");

    // Explicitly disabling the native side-effects cache must still be honored.
    fs::write(
        fixture.local.join("pnpm-workspace.yaml"),
        settings.replace("sideEffectsCache: true", "sideEffectsCache: false"),
    )
    .unwrap();
    success(&run_build(true));
    assert_eq!(
        fs::read_to_string(&compiles).unwrap(),
        "1.0.0\n2.0.0\n2.0.0\n"
    );
    let workspaces: Vec<_> = fs::read_to_string(&fixture.audit)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(workspaces.len(), 7);
    let unique: std::collections::BTreeSet<_> = workspaces.iter().collect();
    assert_eq!(unique.len(), 7);
    assert!(
        workspaces
            .iter()
            .all(|workspace| !Path::new(workspace).exists())
    );
}

#[test]
fn session_reuses_one_worker_connection_and_kills_remote_process_group_on_client_kill() {
    let fixture = Fixture::new();
    let ssh_log = fixture._temp.path().join("ssh.log");
    success(
        &fixture
            .command(&["cargo", "build"])
            .env("RBUILD_TEST_SSH_LOG", &ssh_log)
            .output()
            .unwrap(),
    );
    let connections: Vec<_> = fs::read_to_string(&ssh_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    // 1 persistent worker control connection + 1 rsync upload + 1 rsync download.
    assert_eq!(connections.len(), 3, "{connections:?}");
    assert_eq!(
        connections
            .iter()
            .filter(|line| line.contains(" worker"))
            .count(),
        1
    );

    fs::write(&ssh_log, "").unwrap();
    success(
        &fixture
            .command(&["cargo", "build", "--help"])
            .env("RBUILD_TEST_SSH_LOG", &ssh_log)
            .output()
            .unwrap(),
    );
    let help_connections: Vec<_> = fs::read_to_string(&ssh_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(help_connections.len(), 2, "{help_connections:?}");

    // Killing the local client abruptly must tear down the remote process group.
    let pid_file = fixture._temp.path().join("orphan.pid");
    executable(
        &fixture.bin.join("spawn-grandchild"),
        r#"#!/bin/sh
trap '' TERM HUP
/bin/sleep 60 &
printf '%s\n' "$!" > "$1"
wait
"#,
    );
    let mut child = fixture
        .command(&[
            "--remote",
            "--",
            "spawn-grandchild",
            pid_file.to_str().unwrap(),
        ])
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !pid_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "remote grandchild did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let grandchild: libc::pid_t = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(grandchild, 0) }, 0);

    let _ = child.kill();
    let _ = child.wait();
    let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while unsafe { libc::kill(grandchild, 0) } == 0 {
        if std::time::Instant::now() > stop_deadline {
            let _ = unsafe { libc::kill(grandchild, libc::SIGKILL) };
            panic!("remote grandchild survived client disconnection");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn auto_prunes_older_failed_workspaces_while_skipping_active_builds() {
    let fixture = Fixture::new();
    let gate = fixture._temp.path().join("prune-gate");
    fs::create_dir(&gate).unwrap();
    let active = fixture
        .command(&["cargo", "build"])
        .env("BUILD_LABEL", "active-run")
        .env("RBUILD_TEST_GATE", &gate)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !gate.join("active-run").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "gated build did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let active_workspace = PathBuf::from(fs::read_to_string(gate.join("active-run")).unwrap());

    for _ in 0..7 {
        let failed = fixture
            .command(&["cargo", "build"])
            .env("RBUILD_TEST_FAIL", "1")
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(37));
    }
    success(&fixture.run(&["cargo", "build"]));

    let invocations_dir = fixture.remote.join(".rbuild/invocations");
    let remaining = || -> Vec<PathBuf> {
        fs::read_dir(&invocations_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path().canonicalize().unwrap())
            .collect()
    };
    // 1 live locked workspace + 5 most recent retained failures.
    let dirs = remaining();
    assert_eq!(dirs.len(), 6, "{dirs:?}");
    assert!(active_workspace.is_dir());

    fs::write(gate.join("release"), "").unwrap();
    success(&active.wait_with_output().unwrap());
    assert_eq!(remaining().len(), 5);
}

#[test]
fn cargo_supports_help_chdir_and_nested_symlink_rejection() {
    let fixture = Fixture::new();
    let subcrate = fixture.local.join("nested/subcrate");
    fs::create_dir_all(&subcrate).unwrap();
    fs::write(
        subcrate.join("Cargo.toml"),
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(subcrate.join("source.txt"), "nested crate").unwrap();

    // `cargo build --help` exits 0 without building outputs and skips collection.
    let help = fixture.run(&["cargo", "build", "--help"]);
    success(&help);
    assert_eq!(help.stdout, b"cargo help output\n");

    // `-C <abs_local_path>` and `CARGO_BUILD_TARGET_DIR` map and collect release outputs,
    // while unforwarded local variables never leak through fake SSH.
    let custom_target = subcrate.join("target-alt");
    let build = fixture
        .command(&["cargo", "-C", subcrate.to_str().unwrap(), "build", "-r"])
        .env("UNFORWARDED_SECRET", "must-not-leak")
        .env("CARGO_BUILD_TARGET_DIR", &custom_target)
        .output()
        .unwrap();
    success(&build);
    assert!(custom_target.join("release/api").is_file());
    assert!(subcrate.join("Cargo.lock").is_file());
    let last = fixture.invocations().pop().unwrap();
    assert!(last["unforwarded"].is_null());

    // Escaping symlinks nested inside a collected directory fail collection.
    let outside = fixture._temp.path().join("outside-secret");
    fs::write(&outside, "secret").unwrap();
    let escaped = fixture
        .command(&["cargo", "build"])
        .env("RBUILD_TEST_ESCAPE_LINK", &outside)
        .output()
        .unwrap();
    assert!(!escaped.status.success());
    let stderr = String::from_utf8_lossy(&escaped.stderr);
    assert!(stderr.contains("outside the project root"), "{stderr}");
}

#[test]
fn local_flag_and_env_run_directly_without_ssh_and_ignore_rbuild_toml() {
    let fixture = Fixture::new();
    let ssh_log = fixture._temp.path().join("ssh.log");

    // `--local` executes in the local checkout without SSH, ignores rbuild.toml
    // (`RUST_BACKTRACE = "project-value"`), and emits no fallback notice.
    let local_build = fixture
        .command(&["--local", "cargo", "build"])
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .env("UNFORWARDED_SECRET", "visible-locally")
        .output()
        .unwrap();
    success(&local_build);
    assert!(!ssh_log.exists(), "local execution must not invoke ssh");
    assert_eq!(local_build.stdout, b"native stdout\x00\xff\n");
    assert_eq!(local_build.stderr, b"native stderr\x00\xfe\n");
    let record = fixture.invocations().pop().unwrap();
    assert_eq!(
        PathBuf::from(record["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        fixture.local.canonicalize().unwrap()
    );
    assert_eq!(record["backtrace"], "local-value");
    assert_eq!(record["unforwarded"], "visible-locally");
    assert!(record["base"].is_null());

    // `RBUILD_LOCAL=1` also runs locally without SSH or notice.
    let env_local = fixture
        .command(&["cargo", "b"])
        .env("RBUILD_LOCAL", "1")
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&env_local);
    assert!(!ssh_log.exists());
    assert_eq!(env_local.stderr, b"native stderr\x00\xfe\n");

    // CLI `--remote` takes precedence over `RBUILD_LOCAL=1`.
    let remote_override = fixture
        .command(&["--remote", "cargo", "build"])
        .env("RBUILD_LOCAL", "1")
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&remote_override);
    assert!(ssh_log.exists(), "--remote must override RBUILD_LOCAL");
    let remote_record = fixture.invocations().pop().unwrap();
    assert_eq!(remote_record["backtrace"], "project-value");
    assert_eq!(remote_record["base"], "remote-default");

    // CLI `--local` takes precedence over `RBUILD_LOCAL=0` and works even when
    // no `rbuild.toml` exists (or when it is malformed).
    let no_config_dir = fixture._temp.path().join("no-config");
    fs::create_dir(&no_config_dir).unwrap();
    fs::write(no_config_dir.join("rbuild.toml"), "not valid toml = [[[").unwrap();
    executable(
        &fixture.bin.join("local-probe"),
        "#!/usr/bin/env python3\nimport os, sys\nprint(os.getcwd())\nprint(os.getenv('RUST_BACKTRACE'))\nsys.exit(int(sys.argv[1]))\n",
    );
    let probe = fixture
        .command(&["--local", "local-probe", "9"])
        .current_dir(&no_config_dir)
        .env("RBUILD_LOCAL", "0")
        .output()
        .unwrap();
    assert_eq!(probe.status.code(), Some(9));
    assert!(probe.stderr.is_empty());
    let stdout = String::from_utf8(probe.stdout).unwrap();
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(
        PathBuf::from(lines[0]).canonicalize().unwrap(),
        no_config_dir.canonicalize().unwrap()
    );
    assert_eq!(lines[1], "local-value");

    // Conflicting `--local` and `--remote` flags fail with usage exit code 2.
    let conflict = fixture.run(&["--local", "--remote", "cargo", "build"]);
    assert_eq!(conflict.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&conflict.stderr);
    assert!(stderr.contains("--local and --remote"), "{stderr}");
}

#[test]
fn unsupported_command_runs_locally_with_notice_unless_remote_or_local_is_explicit() {
    let fixture = Fixture::new();
    let ssh_log = fixture._temp.path().join("ssh.log");
    executable(
        &fixture.bin.join("custom-tool"),
        r#"#!/usr/bin/env python3
import json, os, sys
print(json.dumps({
    'argv': sys.argv[1:],
    'cwd': os.getcwd(),
    'backtrace': os.getenv('RUST_BACKTRACE'),
    'base': os.getenv('RBUILD_REMOTE_BASE'),
}))
"#,
    );

    // Unsupported command falls back to local execution with a stderr notice,
    // keeps stdout clean, ignores rbuild.toml, and never opens SSH.
    let fallback = fixture
        .command(&["custom-tool", "--remote", "arg"])
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&fallback);
    assert!(!ssh_log.exists(), "fallback must not invoke ssh");
    let stderr = String::from_utf8(fallback.stderr).unwrap();
    assert!(
        stderr.contains("rbuild: unsupported command \"custom-tool\"; running locally"),
        "{stderr}"
    );
    assert!(stderr.contains("--remote"), "{stderr}");
    let info: Value = serde_json::from_slice(&fallback.stdout).unwrap();
    assert_eq!(info["argv"], serde_json::json!(["--remote", "arg"]));
    assert_eq!(
        PathBuf::from(info["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        fixture.local.canonicalize().unwrap()
    );
    assert_eq!(info["backtrace"], "local-value");
    assert!(info["base"].is_null());

    // Unsupported cargo subcommand includes the subcommand name in the notice
    // and works even without rbuild.toml.
    let no_config_dir = fixture._temp.path().join("unconfigured");
    fs::create_dir(&no_config_dir).unwrap();
    fs::write(
        no_config_dir.join("Cargo.toml"),
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let cargo_fmt = fixture
        .command(&["cargo", "fmt", "--check"])
        .current_dir(&no_config_dir)
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&cargo_fmt);
    assert!(!ssh_log.exists());
    let fmt_stderr = String::from_utf8_lossy(&cargo_fmt.stderr);
    assert!(
        fmt_stderr.contains("rbuild: unsupported command \"cargo fmt\"; running locally"),
        "{fmt_stderr}"
    );
    let fmt_record = fixture.invocations().pop().unwrap();
    assert_eq!(fmt_record["argv"], serde_json::json!(["fmt", "--check"]));
    assert_eq!(
        PathBuf::from(fmt_record["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        no_config_dir.canonicalize().unwrap()
    );

    // Non-build Cargo and pnpm commands also fall back locally with clear notices.
    let cargo_check = fixture
        .command(&["cargo", "check"])
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&cargo_check);
    assert!(!ssh_log.exists());
    let check_stderr = String::from_utf8_lossy(&cargo_check.stderr);
    assert!(
        check_stderr.contains("rbuild: unsupported command \"cargo check\"; running locally"),
        "{check_stderr}"
    );

    executable(
        &fixture.bin.join("pnpm"),
        "#!/usr/bin/env python3\nimport json, sys\nprint(json.dumps(sys.argv[1:]))\n",
    );
    let pnpm_dev = fixture
        .command(&["pnpm", "--filter", "web", "run", "dev"])
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&pnpm_dev);
    assert!(!ssh_log.exists());
    let pnpm_stderr = String::from_utf8_lossy(&pnpm_dev.stderr);
    assert!(
        pnpm_stderr.contains("rbuild: unsupported command \"pnpm run dev\"; running locally"),
        "{pnpm_stderr}"
    );
    assert_eq!(
        serde_json::from_slice::<Vec<String>>(&pnpm_dev.stdout).unwrap(),
        vec!["--filter", "web", "run", "dev"]
    );

    // Explicit `--local` or `RBUILD_LOCAL=1` runs unsupported commands without a notice.
    for (args, env_local) in [
        (&["--local", "custom-tool", "x"][..], None),
        (&["custom-tool", "x"][..], Some("1")),
    ] {
        let mut command = fixture.command(args);
        command.env("RBUILD_TEST_SSH_LOG", &ssh_log);
        if let Some(value) = env_local {
            command.env("RBUILD_LOCAL", value);
        }
        let output = command.output().unwrap();
        success(&output);
        assert!(!ssh_log.exists());
        assert!(
            output.stderr.is_empty(),
            "{:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Explicit `--remote` forces the unsupported command onto the remote host
    // with rbuild.toml environment settings and no fallback notice.
    let forced_remote = fixture
        .command(&["--remote", "custom-tool", "hello"])
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&forced_remote);
    assert!(
        ssh_log.exists(),
        "--remote must run unsupported commands remotely"
    );
    assert!(
        forced_remote.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&forced_remote.stderr)
    );
    let remote_info: Value = serde_json::from_slice(&forced_remote.stdout).unwrap();
    assert_eq!(remote_info["argv"], serde_json::json!(["hello"]));
    assert_eq!(remote_info["backtrace"], "project-value");
    assert_eq!(remote_info["base"], "remote-default");
}

#[test]
fn real_cargo_run_compiles_remotely_executes_locally_and_warns_on_manifest_dir() {
    let fixture = Fixture::new();
    let cargo = std::env::var_os("CARGO").expect("Cargo supplies its executable to tests");
    fs::remove_file(fixture.bin.join("cargo")).unwrap();
    symlink(cargo, fixture.bin.join("cargo")).unwrap();

    fs::create_dir_all(fixture.local.join("src/bin")).unwrap();
    fs::create_dir_all(fixture.local.join("examples")).unwrap();
    fs::write(
        fixture.local.join("Cargo.toml"),
        "[package]\nname = \"runapp\"\nversion = \"0.1.0\"\nedition = \"2024\"\ndefault-run = \"runapp\"\n",
    )
    .unwrap();
    fs::write(
        fixture.local.join("build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n",
    )
    .unwrap();
    fs::write(
        fixture.local.join("src/main.rs"),
        r#"use std::io::Read;

const INCLUDED: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdin = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin);
    let cwd = std::env::current_dir().unwrap().display().to_string();
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let local_secret = std::env::var("LOCAL_ONLY_SECRET").unwrap_or_default();
    let remote_base = std::env::var("RBUILD_REMOTE_BASE").unwrap_or_default();
    assert!(INCLUDED.contains("runapp"));
    println!("ARGS={}", args.join("|"));
    println!("CWD={cwd}");
    println!("MANIFEST={manifest_dir}");
    println!("LOCAL_SECRET={local_secret}");
    println!("REMOTE_BASE={remote_base}");
    println!("STDIN={stdin}");
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_only_macro_does_not_trigger_warning() {
        let _ = env!("CARGO_MANIFEST_DIR");
    }
}
"#,
    )
    .unwrap();
    fs::write(
        fixture.local.join("src/bin/helper.rs"),
        r#"fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    println!("HELPER={}", args.join(","));
    std::process::exit(23);
}
"#,
    )
    .unwrap();
    fs::write(
        fixture.local.join("examples/demo.rs"),
        r#"fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    println!("EXAMPLE={}", args.join(","));
}
"#,
    )
    .unwrap();

    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rustup"));
    let ssh_log = fixture._temp.path().join("ssh-run.log");
    let mut child = fixture
        .command(&["cargo", "run", "--", "--hello", "world 1"])
        .env("RUSTUP_HOME", &rustup_home)
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .env("LOCAL_ONLY_SECRET", "from-local-env")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"piped-input")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    success(&output);
    assert!(ssh_log.exists(), "cargo run must compile remotely via SSH");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("CARGO_MANIFEST_DIR"),
        "include_str! and #[cfg(test)] uses must not trigger warning: {stderr}"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        !stdout.contains("\"reason\":\"compiler-artifact\""),
        "Cargo JSON output must not leak to app stdout: {stdout}"
    );
    let mut kv = std::collections::BTreeMap::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            kv.insert(k.to_owned(), v.to_owned());
        }
    }
    assert_eq!(kv["ARGS"], "--hello|world 1");
    assert_eq!(
        PathBuf::from(&kv["CWD"]).canonicalize().unwrap(),
        fixture.local.canonicalize().unwrap()
    );
    assert_eq!(
        PathBuf::from(&kv["MANIFEST"]).canonicalize().unwrap(),
        fixture.local.canonicalize().unwrap()
    );
    assert_eq!(kv["LOCAL_SECRET"], "from-local-env");
    assert_eq!(kv["REMOTE_BASE"], "");
    assert_eq!(kv["STDIN"], "piped-input");

    assert!(fixture.target("debug/runapp").is_file());
    assert!(
        !fixture
            .local
            .join("target")
            .join(env!("RBUILD_TARGET"))
            .exists(),
        "default-target cargo run outputs must land in target/debug/"
    );

    // Short alias `cargo r --bin helper` with positional args (no `--`) and non-zero exit code.
    let helper = fixture
        .command(&["cargo", "r", "--bin", "helper", "alpha", "beta"])
        .env("RUSTUP_HOME", &rustup_home)
        .output()
        .unwrap();
    assert_eq!(helper.status.code(), Some(23));
    assert_eq!(
        String::from_utf8(helper.stdout).unwrap(),
        "HELPER=alpha,beta\n"
    );

    // `--example` compiles remotely and executes locally.
    let example = fixture
        .command(&["cargo", "run", "--example", "demo", "--", "hi"])
        .env("RUSTUP_HOME", &rustup_home)
        .output()
        .unwrap();
    success(&example);
    assert_eq!(String::from_utf8(example.stdout).unwrap(), "EXAMPLE=hi\n");

    // Foreign target fails fast before compiling.
    let foreign = fixture
        .command(&["cargo", "run", "--target", "x86_64-unknown-none"])
        .env("RUSTUP_HOME", &rustup_home)
        .output()
        .unwrap();
    assert!(!foreign.status.success());
    let foreign_stderr = String::from_utf8_lossy(&foreign.stderr);
    assert!(
        foreign_stderr.contains("cannot execute on local client platform"),
        "{foreign_stderr}"
    );

    // Runtime compile-time `env!("CARGO_MANIFEST_DIR")` triggers a stderr warning
    // for both `cargo build` and `cargo run`, but not for `--local`.
    let with_macro = fs::read_to_string(fixture.local.join("src/main.rs"))
        .unwrap()
        .replace(
            "assert!(INCLUDED.contains(\"runapp\"));",
            "assert!(INCLUDED.contains(\"runapp\"));\n    let _baked = env!(\"CARGO_MANIFEST_DIR\");",
        );
    fs::write(fixture.local.join("src/main.rs"), with_macro).unwrap();

    let build_warn = fixture
        .command(&["cargo", "build"])
        .env("RUSTUP_HOME", &rustup_home)
        .output()
        .unwrap();
    success(&build_warn);
    let build_stderr = String::from_utf8_lossy(&build_warn.stderr);
    assert!(
        build_stderr.contains(
            "rbuild: warning: compile-time CARGO_MANIFEST_DIR macro found in src/main.rs"
        ),
        "{build_stderr}"
    );

    let run_warn = fixture
        .command(&["cargo", "run", "--", "ping"])
        .env("RUSTUP_HOME", &rustup_home)
        .output()
        .unwrap();
    success(&run_warn);
    let run_stderr = String::from_utf8_lossy(&run_warn.stderr);
    assert!(
        run_stderr.contains(
            "rbuild: warning: compile-time CARGO_MANIFEST_DIR macro found in src/main.rs"
        ),
        "{run_stderr}"
    );
    assert!(
        String::from_utf8(run_warn.stdout)
            .unwrap()
            .contains("ARGS=ping")
    );

    let local_run = fixture
        .command(&["--local", "cargo", "run", "--", "local-ping"])
        .env("RUSTUP_HOME", &rustup_home)
        .output()
        .unwrap();
    success(&local_run);
    let local_stderr = String::from_utf8_lossy(&local_run.stderr);
    assert!(!local_stderr.contains("rbuild: warning:"), "{local_stderr}");
}

#[test]
fn auto_updates_stale_remote_worker_preserving_launcher_and_respecting_opt_out() {
    let fixture = Fixture::new();
    let setup_prefix = fixture._temp.path().join("remote-setup");
    let setup_bin = setup_prefix.join("bin");
    let setup_cargo_bin = setup_prefix.join("cargo/bin");
    fs::create_dir_all(&setup_bin).unwrap();
    fs::create_dir_all(&setup_cargo_bin).unwrap();

    let worker_bin = setup_bin.join("rbuild");
    let launcher = fixture.bin.join("rbuild-launcher");
    let env_sh = setup_prefix.join("env.sh");
    let update_audit = fixture._temp.path().join("update-audit.txt");

    // Simulate a `rbuild setup` layout: `env.sh` + `bin/rbuild` + bash launcher.
    fs::write(
        &env_sh,
        format!(
            "export PATH={}:\"$PATH\"\nexport RBUILD_TEST_UPDATE_AUDIT={}\n",
            serde_json::to_string(setup_cargo_bin.to_str().unwrap()).unwrap(),
            serde_json::to_string(update_audit.to_str().unwrap()).unwrap(),
        ),
    )
    .unwrap();
    executable(
        &launcher,
        &format!(
            "#!/usr/bin/env bash\nset -e\nsource {}\nexec {} \"$@\"\n",
            env_sh.display(),
            worker_bin.display()
        ),
    );

    // Fake older worker that predates the `version` field in `Prepared`.
    let real_rbuild = env!("CARGO_BIN_EXE_rbuild");
    let stale_worker_script = format!(
        r#"#!/usr/bin/env python3
import json, os, struct, subprocess, sys, threading

if sys.argv[1:] == ['--version']:
    print('rbuild 0.0.1 (000000000000)')
    sys.exit(0)

# Proxy worker frames to the real binary, stripping version/executable/target from Prepared.
proc = subprocess.Popen(
    [{real_rbuild:?}, 'worker'],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
)

def pump_stdin():
    while True:
        chunk = os.read(0, 4096)
        if not chunk:
            break
        proc.stdin.write(chunk)
        proc.stdin.flush()
    proc.stdin.close()

t = threading.Thread(target=pump_stdin, daemon=True)
t.start()

while True:
    rhdr = proc.stdout.read(5)
    if not rhdr:
        break
    rkind = rhdr[0]
    rlen = struct.unpack('>I', rhdr[1:])[0]
    rpayload = proc.stdout.read(rlen)
    if rkind == 19:
        msg = json.loads(rpayload)
        if 'Prepared' in msg:
            msg['Prepared'].pop('version', None)
            msg['Prepared'].pop('executable', None)
            msg['Prepared'].pop('target', None)
            rpayload = json.dumps(msg).encode()
            rhdr = bytes([rkind]) + struct.pack('>I', len(rpayload))
    sys.stdout.buffer.write(rhdr + rpayload)
    sys.stdout.buffer.flush()

t.join(timeout=2)
sys.exit(proc.wait())
"#
    );
    executable(&worker_bin, &stale_worker_script);

    // Fake remote `cargo` and `rustc` inside `$prefix/cargo/bin`:
    // - `cargo build ... --bin rbuild ...` validates the streamed sources and installs the
    //   real compiled rbuild binary into `$target_dir/$host/release/rbuild`.
    // - Any other `cargo` invocation delegates to `fixture.bin/cargo` for the normal build.
    let fixture_cargo = fixture.bin.join("cargo");
    let host_target = env!("RBUILD_TARGET");
    executable(
        &setup_cargo_bin.join("rustc"),
        &format!("#!/bin/sh\nprintf 'host: {host_target}\\n'\n"),
    );
    executable(
        &setup_cargo_bin.join("cargo"),
        &format!(
            r#"#!/usr/bin/env python3
import os, pathlib, shutil, sys

args = sys.argv[1:]
if '--bin' not in args or 'rbuild' not in args:
    os.execv({fixture_cargo:?}, ['cargo'] + args)
manifest = None
target = None
target_dir = None
for i, arg in enumerate(args):
    if arg == '--manifest-path':
        manifest = pathlib.Path(args[i + 1])
    elif arg == '--target':
        target = args[i + 1]
    elif arg == '--target-dir':
        target_dir = pathlib.Path(args[i + 1])
assert manifest and manifest.is_file(), f'missing streamed manifest: {{manifest}}'
assert (manifest.parent / 'src/main.rs').is_file(), 'missing streamed src/main.rs'
out = target_dir / target / 'release' / 'rbuild'
out.parent.mkdir(parents=True, exist_ok=True)
shutil.copy2({real_rbuild:?}, out)
os.chmod(out, 0o755)
with open(os.environ['RBUILD_TEST_UPDATE_AUDIT'], 'a') as f:
    f.write(os.environ.get('RBUILD_BUILD_REV', '') + '\n')
"#,
            fixture_cargo = fixture_cargo.to_str().unwrap(),
            real_rbuild = real_rbuild,
        ),
    );

    // Point project's rbuild.toml to the launcher script.
    let config_path = fixture.local.join("rbuild.toml");
    let config = fs::read_to_string(&config_path).unwrap().replace(
        &toml_string(&fixture.bin.join("rbuild runner ' literal")),
        &toml_string(&launcher),
    );
    fs::write(&config_path, config).unwrap();

    // With `RBUILD_AUTO_UPDATE=0`, stale worker is NOT updated.
    let skipped = fixture
        .command(&["cargo", "build"])
        .env("RBUILD_AUTO_UPDATE", "0")
        .output()
        .unwrap();
    success(&skipped);
    assert!(
        !update_audit.exists(),
        "RBUILD_AUTO_UPDATE=0 must skip remote update"
    );
    assert!(
        !String::from_utf8_lossy(&skipped.stderr).contains("updating remote worker"),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );

    // Default run automatically updates `$prefix/bin/rbuild`, preserves the launcher,
    // reconnects, and completes the build.
    let updated = fixture.run(&["cargo", "build"]);
    success(&updated);
    let updated_stderr = String::from_utf8_lossy(&updated.stderr);
    assert!(
        updated_stderr.contains("rbuild: updating remote worker on test-host"),
        "{updated_stderr}"
    );
    assert_eq!(
        fs::read_to_string(&update_audit).unwrap().lines().count(),
        1,
        "remote update should run once"
    );
    assert!(
        fs::read_to_string(&launcher)
            .unwrap()
            .starts_with("#!/usr/bin/env bash"),
        "launcher wrapper must remain intact"
    );
    assert!(fixture.target("debug/api").is_file());

    // Subsequent run sees the matching version and skips updating.
    let second = fixture.run(&["cargo", "build"]);
    success(&second);
    assert!(
        !String::from_utf8_lossy(&second.stderr).contains("updating remote worker"),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        fs::read_to_string(&update_audit).unwrap().lines().count(),
        1,
        "subsequent run must not re-run remote update"
    );
}

#[test]
fn adhoc_nested_checkout_uses_user_config_cli_overrides_default_ignores_and_cargo_net_env() {
    let fixture = Fixture::new();
    let nested = fixture.local.join("target/daemon-src/cospace");
    fs::create_dir_all(nested.join(".git")).unwrap();
    fs::create_dir_all(nested.join("target/stale")).unwrap();
    fs::create_dir_all(nested.join("node_modules/pkg")).unwrap();
    fs::write(nested.join(".git/config"), "[core]\n").unwrap();
    fs::write(nested.join(".DS_Store"), "finder metadata").unwrap();
    fs::write(nested.join("target/stale/old"), "stale").unwrap();
    fs::write(nested.join("node_modules/pkg/index.js"), "dep").unwrap();
    fs::write(
        nested.join("Cargo.toml"),
        "[package]\nname = \"cospace\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(nested.join("source.txt"), "nested source").unwrap();

    // User-level config in `$HOME/.config/rbuild/config.toml` supplies host + runner.
    let user_config_dir = fixture.home.join(".config/rbuild");
    fs::create_dir_all(&user_config_dir).unwrap();
    let runner = fixture.bin.join("rbuild runner ' literal");
    fs::write(
        user_config_dir.join("config.toml"),
        format!(
            "[remote]\nhost = \"test-host\"\nrunner = {}\nroot = {}\n",
            toml_string(&runner),
            toml_string(&fixture.remote),
        ),
    )
    .unwrap();

    // Running plain `rbuild cargo build` inside `target/daemon-src/cospace` (which is inside
    // ancestor's `.rbuildignore`d `target/`) detaches to `cospace`, applies default ignores,
    // forwards CARGO_NET_GIT_FETCH_WITH_CLI + CARGO_NET_OFFLINE, and lands at `target/debug/api`.
    let output = fixture
        .command(&["cargo", "build"])
        .current_dir(&nested)
        .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    success(&output);
    assert!(nested.join("target/debug/api").is_file());
    let call = fixture.invocations().pop().unwrap();
    assert_eq!(call["source"], "nested source");
    assert_eq!(call["git_fetch_with_cli"], "true");
    assert_eq!(call["net_offline"], "true");
    let inputs: Vec<&str> = call["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(inputs.contains(&"source.txt"), "{inputs:?}");
    assert!(
        !inputs.iter().any(|path| path.starts_with(".git/")
            || path.starts_with("target/")
            || path.starts_with("node_modules/")
            || *path == ".DS_Store"),
        "default ignores must exclude VCS, build dirs, node_modules, and .DS_Store: {inputs:?}"
    );

    // Explicit `--root . --host test-host` works with NO `rbuild.toml` and NO user config host.
    fs::write(
        user_config_dir.join("config.toml"),
        format!(
            "[remote]\nrunner = {}\nroot = {}\n",
            toml_string(&runner),
            toml_string(&fixture.remote),
        ),
    )
    .unwrap();
    fs::remove_file(nested.join("target/debug/api")).unwrap();
    let explicit = fixture
        .command(&["--root", ".", "--host", "test-host", "cargo", "build"])
        .current_dir(&nested)
        .output()
        .unwrap();
    success(&explicit);
    assert!(nested.join("target/debug/api").is_file());
}

#[test]
fn ci_and_self_host_auto_run_locally_unless_remote_is_forced() {
    let fixture = Fixture::new();
    let ssh_log = fixture._temp.path().join("ssh.log");

    // `CI=true` runs locally with a notice and never invokes SSH.
    let ci_run = fixture
        .command(&["cargo", "build"])
        .env("CI", "true")
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&ci_run);
    assert!(!ssh_log.exists(), "CI auto-local must not invoke SSH");
    let ci_stderr = String::from_utf8_lossy(&ci_run.stderr);
    assert!(
        ci_stderr.contains("rbuild: CI environment detected; running locally"),
        "{ci_stderr}"
    );

    // `--remote` overrides `CI=true`.
    let ci_forced = fixture
        .command(&["--remote", "cargo", "build"])
        .env("CI", "true")
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&ci_forced);
    assert!(ssh_log.exists(), "--remote must override CI auto-local");
    fs::remove_file(&ssh_log).unwrap();

    // `RBUILD_LOCAL=0` also overrides `GITHUB_ACTIONS=true`.
    let gha_forced = fixture
        .command(&["cargo", "build"])
        .env("GITHUB_ACTIONS", "true")
        .env("RBUILD_LOCAL", "0")
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&gha_forced);
    assert!(
        ssh_log.exists(),
        "RBUILD_LOCAL=0 must override GITHUB_ACTIONS auto-local"
    );
    fs::remove_file(&ssh_log).unwrap();

    // `[local] hosts = ["test-host"]` in user config detects self-host and runs locally.
    let user_config_dir = fixture.home.join(".config/rbuild");
    fs::create_dir_all(&user_config_dir).unwrap();
    fs::write(
        user_config_dir.join("config.toml"),
        "[local]\nhosts = [\"test-host\"]\n",
    )
    .unwrap();
    let self_host = fixture
        .command(&["cargo", "build"])
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&self_host);
    assert!(
        !ssh_log.exists(),
        "self-host auto-local must not invoke SSH"
    );
    let self_stderr = String::from_utf8_lossy(&self_host.stderr);
    assert!(
        self_stderr.contains("rbuild: remote host \"test-host\" is this machine; running locally"),
        "{self_stderr}"
    );

    // `--remote` overrides self-host detection.
    let self_forced = fixture
        .command(&["--remote", "cargo", "build"])
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&self_forced);
    assert!(ssh_log.exists(), "--remote must override self-host check");
}

#[test]
fn cargo_manifest_path_builds_nested_ignored_and_external_checkouts_from_parent_cwd() {
    let fixture = Fixture::new();
    // Parent project ignores `target/` and has NO user config at `~/.config/rbuild/config.toml`.
    fs::write(fixture.local.join(".rbuildignore"), ".git\ntarget/\n").unwrap();

    // 1. Nested checkout inside `target/daemon-src/cospace` (no `rbuild.toml`, no `.rbuildignore`).
    let nested = fixture.local.join("target/daemon-src/cospace");
    fs::create_dir_all(nested.join(".git")).unwrap();
    fs::write(nested.join(".git/config"), "[core]\n").unwrap();
    fs::write(
        nested.join("Cargo.toml"),
        "[package]\nname = 'cospace'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(nested.join("source.txt"), "cospace source").unwrap();

    // Relative `--manifest-path target/daemon-src/cospace/Cargo.toml` from parent cwd.
    let rel_build = fixture.run(&[
        "cargo",
        "build",
        "--release",
        "--manifest-path",
        "target/daemon-src/cospace/Cargo.toml",
    ]);
    success(&rel_build);
    assert!(nested.join("target/release/api").is_file());
    assert!(nested.join("Cargo.lock").is_file());
    assert!(!fixture.target("release/api").exists());
    let call = fixture.invocations().pop().unwrap();
    assert_eq!(call["source"], "cospace source");
    assert_eq!(
        call["argv"],
        serde_json::json!([
            "build",
            "--release",
            "--manifest-path",
            Path::new(call["cwd"].as_str().unwrap())
                .join("Cargo.toml")
                .to_str()
                .unwrap()
        ])
    );

    // 2. Absolute `--manifest-path "$nested/Cargo.toml"` from parent cwd.
    let abs_manifest = nested.join("Cargo.toml");
    let abs_build = fixture.run(&[
        "cargo",
        "build",
        "--manifest-path",
        abs_manifest.to_str().unwrap(),
    ]);
    success(&abs_build);
    assert!(nested.join("target/debug/api").is_file());

    // 3. Explicit `--root target/daemon-src/cospace` from parent cwd alongside `--manifest-path`.
    fs::remove_file(nested.join("target/release/api")).unwrap();
    let rooted = fixture.run(&[
        "--root",
        "target/daemon-src/cospace",
        "cargo",
        "build",
        "--release",
        "--manifest-path",
        "target/daemon-src/cospace/Cargo.toml",
    ]);
    success(&rooted);
    assert!(nested.join("target/release/api").is_file());

    // 4. Relative `--manifest-path ../external-crate/Cargo.toml` pointing outside `fixture.local`.
    let external = fixture._temp.path().join("external-crate");
    fs::create_dir_all(&external).unwrap();
    fs::write(
        external.join("Cargo.toml"),
        "[package]\nname = 'external'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(external.join("source.txt"), "external source").unwrap();
    let ext_build = fixture.run(&[
        "cargo",
        "build",
        "--manifest-path",
        "../external-crate/Cargo.toml",
    ]);
    success(&ext_build);
    assert!(external.join("target/debug/api").is_file());
    assert!(external.join("Cargo.lock").is_file());
    assert_eq!(
        fixture.invocations().last().unwrap()["source"],
        "external source"
    );

    // 5. Relative `--target-dir` pointing outside `$src_dir` is rejected loudly instead of
    // silently writing inside `$src_dir`.
    let invocations_before = fixture.invocations().len();
    let outside_target = fixture.run(&[
        "cargo",
        "build",
        "--manifest-path",
        "target/daemon-src/cospace/Cargo.toml",
        "--target-dir",
        "target/outside-dir",
    ]);
    assert!(!outside_target.status.success());
    assert!(
        String::from_utf8_lossy(&outside_target.stderr)
            .contains("inside this invocation's workspace")
    );
    assert_eq!(fixture.invocations().len(), invocations_before);
    assert!(!nested.join("target/outside-dir").exists());

    // 6. Paths with `..` stepping out of and back into `$src_dir` (`--manifest-path=` and `-m`)
    // still map cleanly into the remote workspace.
    fs::remove_file(nested.join("target/debug/api")).unwrap();
    let bounce_build = fixture.run(&[
        "cargo",
        "build",
        "--manifest-path=target/daemon-src/cospace/../cospace/Cargo.toml",
    ]);
    success(&bounce_build);
    assert!(nested.join("target/debug/api").is_file());

    // 7. Nonexistent `--manifest-path` (including `/nonexistent.toml`) and `--root` without a
    // target inside it fail fast locally with zero SSH/rsync invocations.
    let ssh_log = fixture._temp.path().join("manifest-fail-ssh.log");
    for bad_args in [
        &[
            "cargo",
            "build",
            "--manifest-path",
            "/nonexistent-rbuild-manifest.toml",
        ][..],
        &[
            "cargo",
            "build",
            "--manifest-path",
            "target/missing/Cargo.toml",
        ][..],
        &["--root", "target/daemon-src/cospace", "cargo", "build"][..],
    ] {
        let failed = fixture
            .command(bad_args)
            .env("RBUILD_TEST_SSH_LOG", &ssh_log)
            .output()
            .unwrap();
        assert!(
            !failed.status.success(),
            "expected failure for {bad_args:?}"
        );
        assert!(
            !ssh_log.exists(),
            "must fail locally without invoking SSH for {bad_args:?}"
        );
    }

    // 8. `CI=true` with `--manifest-path` auto-runs locally without SSH.
    let ci_manifest = fixture
        .command(&[
            "cargo",
            "build",
            "--manifest-path",
            "target/daemon-src/cospace/Cargo.toml",
        ])
        .env("CI", "true")
        .env("RBUILD_TEST_SSH_LOG", &ssh_log)
        .output()
        .unwrap();
    success(&ci_manifest);
    assert!(!ssh_log.exists(), "CI auto-local must not invoke SSH");

    // 9. Real `cargo run --manifest-path "$src_dir/Cargo.toml"` compiles remotely, collects back
    // into `$src_dir/target/debug`, and executes locally in caller `cwd` with `CARGO_MANIFEST_DIR`
    // pointing to `$src_dir` and app args (even `--manifest-path`) forwarded verbatim.
    let cargo = std::env::var_os("CARGO").expect("Cargo supplies its executable to tests");
    let rustup_home = std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").expect("HOME"))
            .join(".rustup")
            .into_os_string()
    });
    fs::remove_file(fixture.bin.join("cargo")).unwrap();
    symlink(cargo, fixture.bin.join("cargo")).unwrap();
    let run_crate = fixture.local.join("target/daemon-src/runner");
    fs::create_dir_all(run_crate.join("src")).unwrap();
    fs::write(
        run_crate.join("Cargo.toml"),
        "[package]\nname = 'runner'\nversion = '0.1.0'\nedition = '2024'\n",
    )
    .unwrap();
    fs::write(
        run_crate.join("src/main.rs"),
        r#"fn main() {
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    println!("CWD={}", cwd.display());
    println!("MANIFEST={manifest_dir}");
    println!("ARGS={}", args.join("|"));
}
"#,
    )
    .unwrap();
    let run_out = fixture
        .command(&[
            "cargo",
            "run",
            "--manifest-path",
            "target/daemon-src/runner/Cargo.toml",
            "--",
            "--manifest-path",
            "/app-literal",
        ])
        .env("RUSTUP_HOME", &rustup_home)
        .output()
        .unwrap();
    success(&run_out);
    let stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(
        stdout.contains(&format!("CWD={}", fixture.local.display())),
        "expected local cwd in stdout:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("MANIFEST={}", run_crate.display())),
        "expected nested manifest_dir in stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("ARGS=--manifest-path|/app-literal"),
        "expected verbatim app args in stdout:\n{stdout}"
    );
    assert!(run_crate.join("target/debug/runner").is_file());
}
