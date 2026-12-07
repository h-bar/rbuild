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
env = os.environ.copy()
for name in ('RUSTFLAGS', 'CARGO_TARGET_DIR', 'BUILD_LABEL', 'EMPTY_VALUE', 'RUST_BACKTRACE'):
    env.pop(name, None)
env['RBUILD_REMOTE_BASE'] = 'remote-default'
os.execve('/bin/sh', ['sh', '-c', ' '.join(args)], env)
"#,
        );
        executable(
            &bin.join("cargo"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time
args = sys.argv[1:]
record = {'argv': args, 'cwd': os.getcwd(), 'rustflags': os.getenv('RUSTFLAGS'),
          'label': os.getenv('BUILD_LABEL'), 'empty': os.getenv('EMPTY_VALUE'),
          'backtrace': os.getenv('RUST_BACKTRACE'), 'base': os.getenv('RBUILD_REMOTE_BASE'),
          'inputs': sorted(str(p.relative_to(pathlib.Path.cwd())) for p in pathlib.Path.cwd().rglob('*') if p.is_file()),
          'source': pathlib.Path('source.txt').read_text(),
          'cargo_home': os.getenv('CARGO_HOME'), 'build_dir': os.getenv('CARGO_BUILD_BUILD_DIR'),
          'wrapper': os.getenv('RUSTC_WRAPPER')}
cache = pathlib.Path(os.environ['CARGO_HOME']) / 'fixture-cache'
record['shared_cache_hit'] = cache.exists()
cache.parent.mkdir(parents=True, exist_ok=True)
cache.write_bytes(b'collected executable\x00\xff')
with open(os.environ['RBUILD_TEST_AUDIT'], 'a') as f:
    f.write(json.dumps(record) + '\n')
if os.environ.get('RBUILD_TEST_GATE'):
    gate = pathlib.Path(os.environ['RBUILD_TEST_GATE'])
    (gate / os.environ['BUILD_LABEL']).write_text(os.getcwd())
    deadline = time.monotonic() + 15
    while not (gate / 'release').exists():
        if time.monotonic() > deadline: sys.exit('concurrent invocation did not start')
        time.sleep(0.01)
if os.environ.get('RBUILD_TEST_FAIL'):
    sys.stderr.buffer.write(b'failure from native command\n')
    sys.exit(37)
root = pathlib.Path.cwd()
while not (root / 'Cargo.toml').exists():
    root = root.parent
target = os.getenv('CARGO_TARGET_DIR', str(root / 'target'))
for i, arg in enumerate(args):
    if arg == '--target-dir': target = args[i + 1]
    if arg.startswith('--target-dir='): target = arg.split('=', 1)[1]
profile = 'release' if '--release' in args or '-r' in args else 'debug'
out = pathlib.Path(target) / profile
(out / 'deps').mkdir(parents=True, exist_ok=True)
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
    assert_eq!(
        fs::read(fixture.local.join("target/debug/api")).unwrap(),
        b"collected executable\x00\xff"
    );
    assert_ne!(
        fs::metadata(fixture.local.join("target/debug/api"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    assert!(fixture.local.join("target/debug/deps/extra-cache").exists());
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
    fs::remove_file(fixture.local.join("target/debug/api")).unwrap();
    fs::write(
        fixture.local.join("target/debug/unrelated-local"),
        "keep locally",
    )
    .unwrap();
    success(&fixture.run(&["cargo", "build"]));
    let calls = fixture.invocations();
    assert_ne!(calls[0]["cwd"], calls[1]["cwd"]);
    assert_eq!(calls[0]["shared_cache_hit"], false);
    assert_eq!(calls[1]["shared_cache_hit"], true);
    assert_eq!(calls[0]["cargo_home"], calls[1]["cargo_home"]);
    let inputs = calls[1]["inputs"].as_array().unwrap();
    assert!(inputs.contains(&serde_json::json!("renamed.txt")));
    for absent in [
        "gitignored-input.txt",
        "ignored/local-only",
        "target/debug/api",
        "target/debug/unrelated-local",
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
    assert!(fixture.local.join("target/debug/api").exists());
    assert_eq!(
        fs::read_to_string(fixture.local.join("target/debug/unrelated-local")).unwrap(),
        "keep locally"
    );
}

#[test]
fn release_selection_does_not_change_argument_order() {
    let fixture = Fixture::new();
    success(&fixture.run(&["cargo", "build", "--bin", "api", "--release"]));
    assert!(fixture.local.join("target/release/api").exists());
    assert!(!fixture.local.join("target/debug/api").exists());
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
    fs::create_dir_all(fixture.local.join("target/debug")).unwrap();
    fs::write(fixture.local.join("target/debug/api"), "previous result").unwrap();
    let output = fixture
        .command(&["cargo", "build"])
        .env("RBUILD_TEST_FAIL", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(37));
    assert_eq!(output.stderr, b"failure from native command\n");
    assert_eq!(
        fs::read_to_string(fixture.local.join("target/debug/api")).unwrap(),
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
        args[1..]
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
        .command(&["ignore-stdin"])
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
    assert_eq!(
        fs::read(first.local.join("target/debug/api")).unwrap(),
        b"first"
    );
    assert_eq!(
        fs::read(second.local.join("target/debug/api")).unwrap(),
        b"second"
    );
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
        .command(&["cargo", "check"])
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
        Command::new(fixture.local.join("target/debug/api"))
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
    fs::write(
        fixture.local.join("src/main.rs"),
        "fn main() { println!(\"second {}\", cached_dep::value()); }\n",
    )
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
        Command::new(fixture.local.join("target/debug/api"))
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
            Command::new(fixture.local.join("target/debug/api"))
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
    let rejected = fixture.run(&[
        "pnpm",
        "install",
        "--modules-dir",
        outside.to_str().unwrap(),
    ]);
    assert!(!rejected.status.success());
    assert_eq!(
        fixture.invocations().len(),
        invocations,
        "invalid output paths must be rejected before launch"
    );
    let failed = fixture.run(&["pnpm", "exec", "node", "-e", "process.exit(37)"]);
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
    let install = |offline: bool| {
        let mut args = vec!["pnpm", "install"];
        args.extend(if offline {
            vec!["--offline", "--frozen-lockfile"]
        } else {
            vec!["--no-frozen-lockfile"]
        });
        fixture
            .command(&args)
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
        fs::write(fixture.local.join("package.json"), serde_json::to_vec(&serde_json::json!({
            "name":"cache-app", "version":"1.0.0", "scripts":{"postinstall":"node build.cjs"}, "dependencies":{"cached-dep":version}
        })).unwrap()).unwrap();
        fs::write(fixture.local.join("source.txt"), "first").unwrap();
        success(&install(false));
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
        success(&install(true));
        assert_eq!(
            fs::read_to_string(&compiles).unwrap(),
            expected_compiles,
            "fresh installs must reuse the native compiled cache"
        );
        assert_eq!(
            fs::read_to_string(fixture.local.join("dist/result.txt")).unwrap(),
            format!("changed app {version}")
        );
        assert!(!fixture.local.join("node_modules").exists());
    }
    // Concurrent installs share only pnpm's native cache; each gets private
    // links and can reach its root lifecycle script before the other exits.
    let gate = fixture._temp.path().join("pnpm-gate");
    fs::create_dir(&gate).unwrap();
    let launch = || {
        fixture
            .command(&["pnpm", "install", "--offline", "--frozen-lockfile"])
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
            "concurrent pnpm installs did not reach their scripts"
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
    success(&install(true));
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
