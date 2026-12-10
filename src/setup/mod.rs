//! `rbuild setup` CLI parsing and macOS/Linux build-worker provisioning.
mod sdk;
mod sha256;
mod ssh;

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail, ensure};
use tempfile::TempDir;

use crate::client::sync::shell_quote;
use crate::config::{DiscoverOptions, Project, ProjectConfig, RemoteConfig, UserConfig};

use sdk::{
    CltExtraction, SdkInfo, default_macos_cache_dir, package_sdk, parse_version, read_sdk_info,
    resolve_deployment_target,
};
use sha256::{sha256_bytes, sha256_file};
use ssh::{
    capture, expand_local_tilde, expand_remote, probe_remote, shell_join, ssh_run,
    ssh_stream_stdin, upload_bytes, upload_file, which,
};

const LINUX_SETUP_SCRIPT: &str = include_str!("../../scripts/setup-linux.sh");
const DEFAULT_REPO_URL: &str = "https://github.com/h-bar/rbuild.git";
const DEFAULT_REMOTE_PREFIX: &str = "~/.local/share/rbuild/setup";
const DEFAULT_REMOTE_RUNNER: &str = "~/.local/bin/rbuild";
const DEFAULT_TOOLCHAIN: &str = "stable";

#[derive(Debug, Clone, PartialEq, Eq)]
struct SetupOptions {
    config: Option<PathBuf>,
    host: Option<String>,
    sdk: Option<PathBuf>,
    clt_archive: Option<PathBuf>,
    remote_prefix: String,
    runner: Option<String>,
    cache_dir: Option<PathBuf>,
    toolchain: String,
    deployment_target: Option<String>,
    jobs: Option<u32>,
    source: Option<PathBuf>,
    repo: Option<String>,
    git_ref: String,
    skip_packages: bool,
    check: bool,
    help: bool,
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self {
            config: None,
            host: None,
            sdk: None,
            clt_archive: None,
            remote_prefix: DEFAULT_REMOTE_PREFIX.to_owned(),
            runner: None,
            cache_dir: None,
            toolchain: DEFAULT_TOOLCHAIN.to_owned(),
            deployment_target: None,
            jobs: None,
            source: None,
            repo: None,
            git_ref: "HEAD".to_owned(),
            skip_packages: false,
            check: false,
            help: false,
        }
    }
}

pub fn run(args: &[String]) -> Result<i32> {
    let options = parse_args(args)?;
    if options.help {
        print_help();
        return Ok(0);
    }
    validate_common_options(&options)?;

    if cfg!(target_os = "macos") {
        run_macos(&options)?;
        Ok(0)
    } else if cfg!(target_os = "linux") {
        run_linux(&options)
    } else {
        bail!("rbuild setup is supported on macOS and Linux only")
    }
}

fn print_help() {
    println!(
        "\
rbuild setup - Provision a Linux build worker (and macOS cross-toolchain from macOS)

Usage: rbuild setup [options]

On macOS, packages an Apple macOS SDK from this Mac, transfers it over SSH to
the configured Linux host, installs the remote Rust toolchain and OSXCross
environment, and builds and installs the Linux worker launcher.

On Linux, installs native Linux worker support on the current machine (without
macOS targets, an Apple SDK, or OSXCross).

Options:
  --host HOST              SSH host (macOS; default: remote.host in rbuild.toml)
  --config PATH            rbuild.toml to read [remote] settings from
  --sdk PATH               Installed Apple .sdk directory (macOS; default: xcrun SDK)
  --clt-archive PATH       Downloaded Apple Command Line Tools .dmg or .pkg (macOS)
  --remote-prefix PATH     Setup/cache directory on Linux (default: ~/.local/share/rbuild/setup)
  --prefix PATH            Alias for --remote-prefix
  --runner PATH            Worker launcher path on Linux (default: remote.runner or ~/.local/bin/rbuild)
  --cache-dir PATH         Local SDK archive cache directory (macOS; default: ~/Library/Caches/rbuild/setup)
  --toolchain NAME         Remote Rust toolchain (default: stable)
  --deployment-target VER  Minimum macOS version within the SDK's range (macOS)
  --jobs N                 Parallel compilation jobs on Linux
  --source PATH            Local rbuild source checkout to build the Linux worker from
  --repo URL               Git repository URL for building the Linux worker (default: {DEFAULT_REPO_URL})
  --git-ref REF            Git ref to fetch from --repo (default: HEAD)
  --skip-packages          Use preinstalled Linux dependencies; never invoke apt or sudo
  --check                  Read-only prerequisite check; changes nothing
  -h, --help               Show this help"
    );
}

fn parse_args(args: &[String]) -> Result<SetupOptions> {
    let mut options = SetupOptions::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let next = |i: &mut usize, flag: &str| -> Result<String> {
            *i += 1;
            let value = args
                .get(*i)
                .ok_or_else(|| anyhow!("{flag} requires a value"))?;
            ensure!(!value.is_empty(), "{flag} requires a non-empty value");
            Ok(value.clone())
        };
        match arg {
            "-h" | "--help" => {
                options.help = true;
                return Ok(options);
            }
            "--check" => options.check = true,
            "--skip-packages" => options.skip_packages = true,
            "--config" => options.config = Some(PathBuf::from(next(&mut index, arg)?)),
            "--host" => options.host = Some(next(&mut index, arg)?),
            "--sdk" => options.sdk = Some(PathBuf::from(next(&mut index, arg)?)),
            "--clt-archive" => options.clt_archive = Some(PathBuf::from(next(&mut index, arg)?)),
            "--remote-prefix" | "--prefix" => options.remote_prefix = next(&mut index, arg)?,
            "--runner" => options.runner = Some(next(&mut index, arg)?),
            "--cache-dir" => options.cache_dir = Some(PathBuf::from(next(&mut index, arg)?)),
            "--toolchain" => options.toolchain = next(&mut index, arg)?,
            "--deployment-target" => options.deployment_target = Some(next(&mut index, arg)?),
            "--jobs" => {
                let raw = next(&mut index, arg)?;
                let parsed: u32 = raw
                    .parse()
                    .map_err(|_| anyhow!("--jobs must be a positive integer"))?;
                ensure!(parsed > 0, "--jobs must be a positive integer");
                options.jobs = Some(parsed);
            }
            "--source" => options.source = Some(PathBuf::from(next(&mut index, arg)?)),
            "--repo" => options.repo = Some(next(&mut index, arg)?),
            "--git-ref" => options.git_ref = next(&mut index, arg)?,
            other => bail!("unknown setup option: {other} (see `rbuild setup --help`)"),
        }
        index += 1;
    }
    Ok(options)
}

fn validate_common_options(options: &SetupOptions) -> Result<()> {
    ensure!(
        !(options.sdk.is_some() && options.clt_archive.is_some()),
        "--sdk and --clt-archive are mutually exclusive"
    );
    ensure!(
        !(options.source.is_some() && options.repo.is_some()),
        "--source and --repo are mutually exclusive"
    );
    validate_toolchain(&options.toolchain)?;
    if let Some(target) = &options.deployment_target {
        parse_version(target)?;
    }
    Ok(())
}

fn validate_toolchain(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    ensure!(valid, "invalid --toolchain: {name}");
    Ok(())
}

fn validate_host(host: &str) -> Result<()> {
    ensure!(
        !host.is_empty()
            && !host.starts_with('-')
            && !host.chars().any(|ch| ch.is_whitespace() || ch == '\0'),
        "provide --host or a valid remote.host in rbuild.toml"
    );
    Ok(())
}

fn run_linux(options: &SetupOptions) -> Result<i32> {
    ensure!(
        options.host.is_none(),
        "--host is only used when running `rbuild setup` from macOS"
    );
    ensure!(
        options.sdk.is_none() && options.clt_archive.is_none(),
        "macOS SDK options are only supported when running `rbuild setup` from macOS"
    );
    ensure!(
        options.deployment_target.is_none(),
        "--deployment-target is only supported when running `rbuild setup` from macOS"
    );
    ensure!(
        options.cache_dir.is_none(),
        "--cache-dir is only supported when running `rbuild setup` from macOS"
    );

    let home = env::var("HOME").context("HOME environment variable is unset")?;
    let prefix = expand_remote(&options.remote_prefix, &home)?;
    ensure!(
        !prefix.chars().any(char::is_whitespace),
        "--remote-prefix must not contain whitespace"
    );
    let runner = expand_remote(
        options.runner.as_deref().unwrap_or(DEFAULT_REMOTE_RUNNER),
        &home,
    )?;

    let cwd = env::current_dir().context("read current directory")?;
    let source = resolve_local_source(options, &cwd)?;

    let temp = TempDir::new().context("create temporary directory for setup script")?;
    let script_path = temp.path().join("setup-linux.sh");
    fs::write(&script_path, LINUX_SETUP_SCRIPT).context("write setup-linux.sh")?;
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
        .context("chmod setup-linux.sh")?;

    let mut command = Command::new("bash");
    command
        .arg(&script_path)
        .args(["--prefix", &prefix, "--runner", &runner])
        .args(["--toolchain", &options.toolchain]);
    if options.check {
        command.arg("--check");
    }
    if options.skip_packages {
        command.arg("--skip-packages");
    }
    if let Some(jobs) = options.jobs {
        command.args(["--jobs", &jobs.to_string()]);
    }
    if let Some(source_dir) = source {
        command.arg("--source").arg(source_dir);
    } else {
        let repo = options.repo.as_deref().unwrap_or(DEFAULT_REPO_URL);
        command.args(["--repo", repo, "--git-ref", &options.git_ref]);
    }

    let status = command
        .status()
        .context("execute embedded Linux setup script")?;
    Ok(status.code().unwrap_or(1))
}

fn run_macos(options: &SetupOptions) -> Result<()> {
    let target = env!("RBUILD_TARGET");
    ensure!(
        matches!(target, "aarch64-apple-darwin" | "x86_64-apple-darwin"),
        "unsupported macOS client target: {target}"
    );

    let mut required_tools = vec!["ssh", "rsync", "tar", "file"];
    if options.clt_archive.is_some() {
        required_tools.extend(["hdiutil", "pkgutil"]);
    } else if options.sdk.is_none() {
        required_tools.push("xcrun");
    }
    for tool in required_tools {
        ensure!(
            which(tool).is_some(),
            "missing {tool}; install Apple's Command Line Tools or Xcode"
        );
    }

    let cwd = env::current_dir().context("read current directory")?;
    let remote_config = load_remote_config(options.config.as_deref(), &cwd)?;
    let host = options
        .host
        .as_deref()
        .or_else(|| remote_config.as_ref().map(|r| r.host.as_str()))
        .ok_or_else(|| anyhow!("provide --host or run in a project with rbuild.toml"))?;
    validate_host(host)?;

    let (remote_os, remote_home) = probe_remote(host)?;
    ensure!(remote_os == "Linux", "the setup worker must run Linux");

    let prefix = expand_remote(&options.remote_prefix, &remote_home)?;
    ensure!(
        !prefix.chars().any(char::is_whitespace),
        "remote prefix must not contain whitespace (OSXCross requirement)"
    );
    let runner_raw = options
        .runner
        .as_deref()
        .or_else(|| remote_config.as_ref().map(|r| r.runner.as_str()))
        .unwrap_or(DEFAULT_REMOTE_RUNNER);
    let runner = expand_remote(runner_raw, &remote_home)?;

    println!("Client target: {target}");
    println!("Remote: {host}");
    println!("Prefix: {prefix}");
    println!("Worker: {runner}");

    let sdk_info = if let Some(archive) = &options.clt_archive {
        let resolved = expand_local_tilde(archive)?;
        let resolved = fs::canonicalize(&resolved)
            .with_context(|| format!("resolve CLT archive {}", resolved.display()))?;
        let ext = resolved
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        ensure!(
            resolved.is_file() && matches!(ext.as_deref(), Some("dmg" | "pkg")),
            "--clt-archive must name an existing .dmg or .pkg file"
        );
        println!("Apple CLT archive: {}", resolved.display());
        None
    } else {
        let sdk_path = match &options.sdk {
            Some(path) => expand_local_tilde(path)?,
            None => PathBuf::from(capture("xcrun", &["--sdk", "macosx", "--show-sdk-path"])?),
        };
        let info = read_sdk_info(&sdk_path)?;
        println!(
            "Apple SDK: {} (macOS {})",
            info.path.display(),
            info.version
        );
        Some(info)
    };

    if options.check {
        let mut check_args = vec![
            "bash".to_owned(),
            "-s".to_owned(),
            "--".to_owned(),
            "--check".to_owned(),
            "--prefix".to_owned(),
            prefix,
            "--runner".to_owned(),
            runner,
            "--target".to_owned(),
            target.to_owned(),
            "--toolchain".to_owned(),
            options.toolchain.clone(),
        ];
        if let Some(dt) = &options.deployment_target {
            check_args.push("--deployment-target".to_owned());
            check_args.push(dt.clone());
        }
        if options.skip_packages {
            check_args.push("--skip-packages".to_owned());
        }
        ssh_stream_stdin(
            host,
            &shell_join(&check_args),
            LINUX_SETUP_SCRIPT.as_bytes(),
        )?;
        println!(
            "No files, packages, or settings were changed. CLT archives are expanded only during setup."
        );
        return Ok(());
    }

    let local_source = resolve_local_source(options, &cwd)?;
    let cache_dir = match &options.cache_dir {
        Some(path) => expand_local_tilde(path)?,
        None => default_macos_cache_dir()?,
    };

    if let Some(info) = sdk_info {
        configure_remote(
            options,
            host,
            &prefix,
            &runner,
            target,
            &info,
            &cache_dir,
            local_source.as_deref(),
        )?;
    } else {
        let archive = expand_local_tilde(options.clt_archive.as_ref().unwrap())?;
        let archive = fs::canonicalize(&archive)?;
        let extraction = CltExtraction::extract(&archive)?;
        configure_remote(
            options,
            host,
            &prefix,
            &runner,
            target,
            &extraction.sdk,
            &cache_dir,
            local_source.as_deref(),
        )?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn configure_remote(
    options: &SetupOptions,
    host: &str,
    prefix: &str,
    runner: &str,
    target: &str,
    sdk: &SdkInfo,
    cache_dir: &Path,
    local_source: Option<&Path>,
) -> Result<()> {
    let minimum = resolve_deployment_target(options.deployment_target.as_deref(), sdk)?;
    let archive = package_sdk(sdk, cache_dir)?;
    let archive_sha = sha256_file(&archive)?;
    let archive_name = archive
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid SDK archive name")?;
    let remote_sdk = format!("{prefix}/sdks/{archive_sha}/{archive_name}");
    upload_file(host, &archive, &remote_sdk, &archive_sha)?;

    let script_sha = sha256_bytes(LINUX_SETUP_SCRIPT.as_bytes());
    let remote_script = format!("{prefix}/scripts/setup-linux-{}.sh", &script_sha[..12]);
    upload_bytes(
        host,
        LINUX_SETUP_SCRIPT.as_bytes(),
        &remote_script,
        &script_sha,
    )?;

    let mut command = vec![
        "bash".to_owned(),
        remote_script,
        "--prefix".to_owned(),
        prefix.to_owned(),
        "--runner".to_owned(),
        runner.to_owned(),
        "--sdk".to_owned(),
        remote_sdk,
        "--sdk-sha256".to_owned(),
        archive_sha,
        "--target".to_owned(),
        target.to_owned(),
        "--toolchain".to_owned(),
        options.toolchain.clone(),
        "--deployment-target".to_owned(),
        minimum,
    ];

    if let Some(source_dir) = local_source {
        let remote_source = upload_source_checkout(host, prefix, source_dir)?;
        command.push("--source".to_owned());
        command.push(remote_source);
    } else {
        let repo = options.repo.as_deref().unwrap_or(DEFAULT_REPO_URL);
        command.push("--repo".to_owned());
        command.push(repo.to_owned());
        command.push("--git-ref".to_owned());
        command.push(options.git_ref.clone());
    }

    if options.skip_packages {
        command.push("--skip-packages".to_owned());
    }
    if let Some(jobs) = options.jobs {
        command.push("--jobs".to_owned());
        command.push(jobs.to_string());
    }

    // A terminal permits sudo's own password prompt when automatic package
    // installation is enabled.
    ssh_run(host, &shell_join(&command), !options.skip_packages)?;
    println!("Ready. Worker: {host}:{runner}");
    println!("Cargo builds now default to {target}.");
    Ok(())
}

fn load_remote_config(explicit: Option<&Path>, cwd: &Path) -> Result<Option<RemoteConfig>> {
    if let Some(path) = explicit {
        let path = expand_local_tilde(path)?;
        let contents =
            fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let parsed: ProjectConfig =
            toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))?;
        return Ok(Some(parsed.remote));
    }
    let user = UserConfig::load().unwrap_or_default();
    let options = DiscoverOptions {
        host: env::var("RBUILD_HOST").ok().filter(|v| !v.is_empty()),
        root: None,
    };
    match Project::resolve(cwd, &options, &user) {
        Ok(project) => Ok(Some(project.config.remote)),
        Err(_) => Ok(None),
    }
}

fn resolve_local_source(options: &SetupOptions, cwd: &Path) -> Result<Option<PathBuf>> {
    if let Some(path) = &options.source {
        let resolved = expand_local_tilde(path)?;
        let resolved = fs::canonicalize(&resolved)
            .with_context(|| format!("resolve --source {}", resolved.display()))?;
        ensure!(
            is_rbuild_checkout(&resolved),
            "--source does not point to an rbuild source checkout: {}",
            resolved.display()
        );
        return Ok(Some(resolved));
    }
    if options.repo.is_some() {
        return Ok(None);
    }
    for ancestor in cwd.ancestors() {
        if is_rbuild_checkout(ancestor) {
            return Ok(Some(ancestor.to_path_buf()));
        }
    }
    Ok(None)
}

fn is_rbuild_checkout(dir: &Path) -> bool {
    let cargo_toml = dir.join("Cargo.toml");
    let cargo_lock = dir.join("Cargo.lock");
    let main_rs = dir.join("src/main.rs");
    if !cargo_toml.is_file() || !cargo_lock.is_file() || !main_rs.is_file() {
        return false;
    }
    let Ok(contents) = fs::read_to_string(&cargo_toml) else {
        return false;
    };
    let Ok(value) = contents.parse::<toml::Value>() else {
        return false;
    };
    value
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        == Some("rbuild")
}

fn upload_source_checkout(host: &str, prefix: &str, source_dir: &Path) -> Result<String> {
    let temp = TempDir::new().context("create temp dir for rbuild source archive")?;
    let archive = temp.path().join("source.tar");
    let mut command = Command::new("tar");
    command.env("COPYFILE_DISABLE", "1");
    if cfg!(target_os = "macos") {
        command.arg("--no-xattrs");
    }
    command
        .arg("-cf")
        .arg(&archive)
        .arg("--exclude=__pycache__")
        .arg("-C")
        .arg(source_dir)
        .args([
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "src",
            "definitions",
            "scripts",
        ]);
    let status = command
        .status()
        .context("package local rbuild source checkout")?;
    ensure!(status.success(), "failed to package local rbuild source");

    let checksum = sha256_file(&archive)?;
    let source_root = format!("{prefix}/sources/{checksum}");
    let remote_tar = format!("{source_root}/source.tar");
    upload_file(host, &archive, &remote_tar, &checksum)?;
    let extract_cmd = format!(
        "tar -xf {} -C {}",
        shell_quote(&remote_tar),
        shell_quote(&source_root)
    );
    ssh_run(host, &extract_cmd, false)?;
    Ok(source_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_environment_preserves_explicit_and_empty_values() {
        let temp = TempDir::new().unwrap();
        let script = temp.path().join("setup-linux.sh");
        fs::write(&script, LINUX_SETUP_SCRIPT).unwrap();
        let command = r#"source "$1"
            eval "$(default_env SDKROOT '/sdk/a space')"
            test "$SDKROOT" = '/sdk/a space'
            SDKROOT=''
            eval "$(default_env SDKROOT '/replacement')"
            test -z "$SDKROOT"
            SDKROOT='explicit'
            eval "$(default_env SDKROOT '/replacement')"
            test "$SDKROOT" = explicit
        "#;
        let status = Command::new("bash")
            .args(["-c", command, "test"])
            .arg(&script)
            .env_remove("SDKROOT")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn find_macos_compiler_ignores_cmake_clang_wrappers_and_sets_path() {
        let temp = TempDir::new().unwrap();
        let script = temp.path().join("setup-linux.sh");
        fs::write(&script, LINUX_SETUP_SCRIPT).unwrap();
        let prefix = temp.path().join("setup");
        let cross = prefix.join("osxcross/target");
        let bin_dir = cross.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        for name in [
            "arm64-apple-darwin27.2-clang",
            "arm64-apple-darwin27.2-cmake-clang",
            "x86_64-apple-darwin27.2-clang",
            "x86_64-apple-darwin27.2-cmake-clang",
        ] {
            let tool = bin_dir.join(name);
            fs::write(&tool, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let command = r#"source "$1"
            prefix="$2"
            toolchain=stable
            sdk=/fake/MacOSX27.2.sdk.tar.gz
            sdk_version=27.2
            deployment_target=12.0
            cross="$3"
            write_environment "$prefix/env.sh.new"
            source "$prefix/macos-env.sh.new"
            test "$CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER" = "$3/bin/arm64-apple-darwin27.2-clang"
            test "$CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER" = "$3/bin/x86_64-apple-darwin27.2-clang"
            case ":$PATH:" in *":$3/bin:"*) ;; *) exit 1 ;; esac
        "#;
        let status = Command::new("bash")
            .args(["-c", command, "test"])
            .arg(&script)
            .arg(&prefix)
            .arg(&cross)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn parse_args_rejects_mutually_exclusive_and_invalid_options() {
        let opts = parse_args(&["--host".into(), "ubuntu-dev".into(), "--check".into()]).unwrap();
        assert_eq!(opts.host.as_deref(), Some("ubuntu-dev"));
        assert!(opts.check);

        let conflicting = parse_args(&[
            "--sdk".into(),
            "/tmp/a".into(),
            "--clt-archive".into(),
            "/tmp/b.dmg".into(),
        ])
        .unwrap();
        assert!(validate_common_options(&conflicting).is_err());

        let bad_jobs = parse_args(&["--jobs".into(), "0".into()]);
        assert!(bad_jobs.is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_linux_bootstrap_uses_no_sdk_and_only_activates_after_success() {
        use std::os::unix::fs::symlink;

        for fail in [false, true] {
            let temp = TempDir::new().unwrap();
            let script = temp.path().join("setup-linux.sh");
            fs::write(&script, LINUX_SETUP_SCRIPT).unwrap();
            let prefix = temp.path().join("setup");
            let tools = prefix.join("cargo/bin");
            fs::create_dir_all(&tools).unwrap();
            let runner = temp.path().join("bin/rbuild");
            fs::create_dir_all(runner.parent().unwrap()).unwrap();
            fs::write(&runner, "existing worker").unwrap();
            let macos_env = prefix.join("macos-env.sh");
            fs::write(&macos_env, "export EXISTING_MAC_SDK=preserved\n").unwrap();
            let audit = temp.path().join("audit");
            let stub = tools.join("stub");
            fs::write(
                &stub,
                r#"#!/usr/bin/env bash
name=$(basename -- "$0")
printf '%s %s\n' "$name" "$*" >> "$RBUILD_SETUP_TEST_AUDIT"
if [[ $name == rustup && " $* " == *" -vV "* ]]; then
    echo "host: x86_64-unknown-linux-gnu"
fi
if [[ $name == cargo ]]; then
    if [[ -n ${RBUILD_SETUP_TEST_FAIL:-} ]]; then exit 37; fi
    target='' target_dir=''
    while [[ $# -gt 0 ]]; do
        case $1 in
            --target) target=$2; shift 2 ;;
            --target-dir) target_dir=$2; shift 2 ;;
            *) shift ;;
        esac
    done
    mkdir -p "$target_dir/$target/release"
    printf '#!/bin/sh\necho rbuild-test\n' > "$target_dir/$target/release/rbuild"
    chmod 755 "$target_dir/$target/release/rbuild"
fi
"#,
            )
            .unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            for name in [
                "rustup",
                "cargo",
                "cc",
                "c++",
                "make",
                "curl",
                "rsync",
                "ssh",
                "file",
                "flock",
                "sha256sum",
            ] {
                symlink(&stub, tools.join(name)).unwrap();
            }
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let path_env = format!(
                "{}:{}",
                tools.display(),
                env::var("PATH").unwrap_or_default()
            );
            let mut cmd = Command::new("bash");
            cmd.arg(&script)
                .args(["--skip-packages", "--prefix"])
                .arg(&prefix)
                .arg("--runner")
                .arg(&runner)
                .arg("--source")
                .arg(&manifest_dir)
                .env("PATH", path_env)
                .env("RBUILD_SETUP_TEST_AUDIT", &audit);
            if fail {
                cmd.env("RBUILD_SETUP_TEST_FAIL", "1");
            }
            let output = cmd.output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(if fail { 37 } else { 0 }),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let events = fs::read_to_string(&audit).unwrap();
            assert!(!events.contains("curl "));
            assert!(!events.contains("target add"));
            assert!(!prefix.join("macos-env.sh.new").exists());
            assert_eq!(
                fs::read_to_string(&macos_env).unwrap(),
                "export EXISTING_MAC_SDK=preserved\n"
            );
            if fail {
                assert_eq!(fs::read_to_string(&runner).unwrap(), "existing worker");
            } else {
                let check = Command::new("bash")
                    .args(["-c", r#"source "$1"; echo "$EXISTING_MAC_SDK""#, "test"])
                    .arg(prefix.join("env.sh"))
                    .output()
                    .unwrap();
                assert!(check.status.success());
                assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "preserved");
            }
        }
    }
}
