use std::env;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use tempfile::TempDir;
use walkdir::WalkDir;

use crate::config::Project;
use crate::sync::shell_quote;

const LINUX_SETUP_SCRIPT: &str = include_str!("../scripts/setup-linux.sh");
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct SdkInfo {
    path: PathBuf,
    version: String,
    minimum: String,
}

#[derive(Debug, Deserialize)]
struct SdkSettings {
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "SupportedTargets")]
    supported_targets: Option<SupportedTargets>,
}

#[derive(Debug, Deserialize)]
struct SupportedTargets {
    macosx: Option<MacOsTarget>,
}

#[derive(Debug, Deserialize)]
struct MacOsTarget {
    #[serde(rename = "MinimumDeploymentTarget")]
    minimum_deployment_target: Option<String>,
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

fn resolve_deployment_target(requested: Option<&str>, sdk: &SdkInfo) -> Result<String> {
    let min_ver = parse_version(&sdk.minimum)?;
    let max_ver = parse_version(&sdk.version)?;
    let default_ver = std::cmp::max((11, 0, 0), min_ver);
    let chosen = match requested {
        Some(value) => value.to_owned(),
        None => {
            if default_ver == (11, 0, 0) {
                "11.0".to_owned()
            } else {
                sdk.minimum.clone()
            }
        }
    };
    let chosen_ver = parse_version(&chosen)?;
    ensure!(
        min_ver <= chosen_ver && chosen_ver <= max_ver,
        "deployment target {chosen} must be within the SDK's supported version range ({}..={})",
        sdk.minimum,
        sdk.version
    );
    Ok(chosen)
}

fn load_remote_config(
    explicit: Option<&Path>,
    cwd: &Path,
) -> Result<Option<crate::config::RemoteConfig>> {
    if let Some(path) = explicit {
        let path = expand_local_tilde(path)?;
        let contents =
            fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let parsed: crate::config::ProjectConfig =
            toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))?;
        return Ok(Some(parsed.remote));
    }
    let user = crate::config::UserConfig::load().unwrap_or_default();
    let options = crate::config::DiscoverOptions {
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

fn parse_version(value: &str) -> Result<(u32, u32, u32)> {
    let parts: Vec<&str> = value.split('.').collect();
    ensure!(
        (1..=3).contains(&parts.len())
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
        "invalid SDK/deployment version: {value:?}"
    );
    let major: u32 = parts[0].parse()?;
    let minor: u32 = parts.get(1).copied().unwrap_or("0").parse()?;
    let patch: u32 = parts.get(2).copied().unwrap_or("0").parse()?;
    Ok((major, minor, patch))
}

fn read_sdk_info(path: &Path) -> Result<SdkInfo> {
    let resolved =
        fs::canonicalize(path).with_context(|| format!("resolve SDK path {}", path.display()))?;
    let settings_path = resolved.join("SDKSettings.json");
    let raw = fs::read_to_string(&settings_path)
        .with_context(|| format!("read {}", settings_path.display()))?;
    let settings: SdkSettings =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", settings_path.display()))?;
    let version = settings.version;
    let parsed_version = parse_version(&version)?;
    ensure!(
        parsed_version >= (11, 0, 0),
        "setup requires a macOS 11 or newer Apple SDK"
    );
    let macosx = settings
        .supported_targets
        .and_then(|t| t.macosx)
        .ok_or_else(|| anyhow!("not an Apple macOS SDK: {}", resolved.display()))?;
    ensure!(
        resolved.join("usr/lib/libSystem.tbd").exists(),
        "not an Apple macOS SDK: {}",
        resolved.display()
    );
    ensure!(
        !resolved.join("OpenSDK.json").exists(),
        "setup requires an Apple SDK, not the OSXCross Open SDK"
    );
    let minimum = macosx
        .minimum_deployment_target
        .unwrap_or_else(|| "11.0".to_owned());
    parse_version(&minimum)?;
    Ok(SdkInfo {
        path: resolved,
        version,
        minimum,
    })
}

struct CltExtraction {
    _temp: TempDir,
    mount_point: Option<PathBuf>,
    sdk: SdkInfo,
}

impl CltExtraction {
    fn extract(archive: &Path) -> Result<Self> {
        let temp = tempfile::Builder::new()
            .prefix("rbuild-clt-")
            .tempdir()
            .context("create temporary directory for CLT extraction")?;
        let mut guard = Self {
            mount_point: None,
            sdk: SdkInfo {
                path: PathBuf::new(),
                version: String::new(),
                minimum: String::new(),
            },
            _temp: temp,
        };
        let ext = archive
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let package = match ext.as_deref() {
            Some("dmg") => {
                let mount = guard._temp.path().join("mount");
                fs::create_dir(&mount)?;
                run_checked(
                    "hdiutil",
                    &[
                        "attach",
                        "-readonly",
                        "-nobrowse",
                        "-mountpoint",
                        mount.to_str().context("non-UTF-8 mount path")?,
                        archive.to_str().context("non-UTF-8 archive path")?,
                    ],
                )?;
                guard.mount_point = Some(mount.clone());
                let pkgs: Vec<PathBuf> = fs::read_dir(&mount)?
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("pkg"))
                    })
                    .collect();
                ensure!(
                    pkgs.len() == 1,
                    "CLT disk image must contain one top-level .pkg installer"
                );
                pkgs.into_iter().next().unwrap()
            }
            Some("pkg") => archive.to_path_buf(),
            _ => bail!("--clt-archive must be an Apple .dmg or .pkg"),
        };

        let expanded = guard._temp.path().join("expanded");
        run_checked(
            "pkgutil",
            &[
                "--expand-full",
                package.to_str().context("non-UTF-8 package path")?,
                expanded.to_str().context("non-UTF-8 expanded path")?,
            ],
        )?;

        let mut best: Option<SdkInfo> = None;
        for entry in WalkDir::new(&expanded).into_iter().filter_map(Result::ok) {
            if entry.file_name() == "SDKSettings.json"
                && let Some(parent) = entry.path().parent()
                && let Ok(info) = read_sdk_info(parent)
            {
                let replace = match &best {
                    None => true,
                    Some(current) => {
                        parse_version(&info.version)? > parse_version(&current.version)?
                    }
                };
                if replace {
                    best = Some(info);
                }
            }
        }
        guard.sdk =
            best.ok_or_else(|| anyhow!("no macOS SDK found in the Command Line Tools installer"))?;
        Ok(guard)
    }
}

impl Drop for CltExtraction {
    fn drop(&mut self) {
        if let Some(mount) = &self.mount_point {
            let _ = Command::new("hdiutil").arg("detach").arg(mount).status();
        }
    }
}

fn package_sdk(info: &SdkInfo, cache_dir: &Path) -> Result<PathBuf> {
    let mut entries: Vec<PathBuf> = WalkDir::new(&info.path)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("scan SDK {}", info.path.display()))?
        .into_iter()
        .map(|entry| entry.into_path())
        .collect();
    entries.sort();

    let mut hasher = Sha256::new();
    for path in entries {
        let meta =
            fs::symlink_metadata(&path).with_context(|| format!("stat {}", path.display()))?;
        let rel = path.strip_prefix(&info.path)?;
        let link = if meta.file_type().is_symlink() {
            fs::read_link(&path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let record = format!(
            "{}\0{}\0{}\0{}\0{}\n",
            rel.to_string_lossy(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
            link
        );
        hasher.update(record.as_bytes());
    }
    let fingerprint = hasher.finalize_hex();
    let dir = cache_dir.join(fingerprint);
    let archive_name = format!("MacOSX{}.sdk.tar.gz", info.version);
    let archive = dir.join(&archive_name);
    if archive.exists() {
        return Ok(archive);
    }

    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let part = dir.join(format!("{archive_name}.part"));
    let expected_dir = format!("MacOSX{}.sdk", info.version);
    let mut command = Command::new("tar");
    command.env("COPYFILE_DISABLE", "1").env("GZIP", "-1");
    if cfg!(target_os = "macos") {
        command.arg("--no-xattrs");
    }
    let _stage_guard: Option<TempDir>;
    if info.path.file_name().and_then(|n| n.to_str()) == Some(expected_dir.as_str()) {
        _stage_guard = None;
        let parent = info
            .path
            .parent()
            .context("SDK path must have a parent directory")?;
        command
            .arg("-czf")
            .arg(&part)
            .arg("-C")
            .arg(parent)
            .arg(&expected_dir);
    } else if cfg!(target_os = "macos") {
        let stage = TempDir::new().context("create SDK staging directory")?;
        symlink(&info.path, stage.path().join(&expected_dir))
            .context("symlink SDK for tar packaging")?;
        command
            .arg("-H")
            .arg("-czf")
            .arg(&part)
            .arg("-C")
            .arg(stage.path())
            .arg(&expected_dir);
        _stage_guard = Some(stage);
    } else {
        _stage_guard = None;
        let parent = info
            .path
            .parent()
            .context("SDK path must have a parent directory")?;
        let base = info
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid SDK directory name")?;
        command
            .arg("-czf")
            .arg(&part)
            .arg(format!("--transform=s|^[^/]*|{expected_dir}|"))
            .arg("-C")
            .arg(parent)
            .arg(base);
    }

    let status = command.status().context("run tar to package Apple SDK")?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        bail!("tar failed while packaging Apple SDK ({status})");
    }
    fs::rename(&part, &archive)
        .with_context(|| format!("publish cached SDK archive {}", archive.display()))?;
    Ok(archive)
}

fn expand_remote(path: &str, home: &str) -> Result<String> {
    let expanded = if let Some(rest) = path.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        path.to_owned()
    };
    ensure!(
        expanded.starts_with('/')
            && expanded != "/"
            && !expanded.contains('\0')
            && !expanded.contains('\n'),
        "remote path must be absolute or start with ~/: {path:?}"
    );
    Ok(expanded)
}

fn expand_local_tilde(path: &Path) -> Result<PathBuf> {
    if let Ok(rest) = path.strip_prefix("~") {
        let home = env::var("HOME").context("HOME environment variable is unset")?;
        return Ok(PathBuf::from(home).join(rest));
    }
    Ok(path.to_path_buf())
}

fn default_macos_cache_dir() -> Result<PathBuf> {
    let home = env::var("HOME").context("HOME environment variable is unset")?;
    Ok(PathBuf::from(home).join("Library/Caches/rbuild/setup"))
}

fn probe_remote(host: &str) -> Result<(String, String)> {
    let output = ssh_capture(
        host,
        r#"printf "\nRBUILD_PROBE\t%s\t%s\n" "$(uname -s)" "$HOME""#,
    )?;
    parse_probe_output(&output)
}

fn parse_probe_output(stdout: &str) -> Result<(String, String)> {
    for line in stdout.lines().rev() {
        if let Some(rest) = line.strip_prefix("RBUILD_PROBE\t") {
            let mut parts = rest.splitn(2, '\t');
            let os = parts.next().unwrap_or("");
            let home = parts.next().unwrap_or("");
            if !os.is_empty() && !home.is_empty() {
                return Ok((os.to_owned(), home.to_owned()));
            }
        }
    }
    bail!("could not determine remote OS and HOME over SSH")
}

fn upload_file(host: &str, local: &Path, remote: &str, checksum: &str) -> Result<()> {
    if remote_checksum_matches(host, remote, checksum)? {
        return Ok(());
    }
    let command = remote_upload_command(remote)?;
    let file = File::open(local).with_context(|| format!("open {}", local.display()))?;
    eprintln!("+ ssh -T -- {host} {}", shell_quote(&command));
    let status = Command::new("ssh")
        .args(["-T", "--", host, &command])
        .stdin(Stdio::from(file))
        .status()
        .with_context(|| format!("upload {} to {host}:{remote}", local.display()))?;
    ensure!(
        status.success(),
        "failed uploading {} to {host}:{remote}",
        local.display()
    );
    Ok(())
}

fn upload_bytes(host: &str, bytes: &[u8], remote: &str, checksum: &str) -> Result<()> {
    if remote_checksum_matches(host, remote, checksum)? {
        return Ok(());
    }
    let command = remote_upload_command(remote)?;
    ssh_stream_stdin(host, &command, bytes)
}

fn remote_checksum_matches(host: &str, remote: &str, expected: &str) -> Result<bool> {
    let cmd = format!(
        "test ! -f {} || sha256sum {}",
        shell_quote(remote),
        shell_quote(remote)
    );
    let stdout = ssh_capture(host, &cmd)?;
    Ok(stdout.split_whitespace().next() == Some(expected))
}

fn remote_upload_command(remote: &str) -> Result<String> {
    let parent = Path::new(remote)
        .parent()
        .and_then(|p| p.to_str())
        .context("remote upload path must have a parent directory")?;
    let part = format!("{remote}.part");
    Ok(format!(
        "mkdir -p {} && cat > {} && mv {} {}",
        shell_quote(parent),
        shell_quote(&part),
        shell_quote(&part),
        shell_quote(remote)
    ))
}

fn ssh_run(host: &str, command: &str, tty: bool) -> Result<()> {
    let flag = if tty { "-t" } else { "-T" };
    eprintln!("+ ssh {flag} -- {host} {}", shell_quote(command));
    let status = Command::new("ssh")
        .args([flag, "--", host, command])
        .status()
        .with_context(|| format!("run ssh against {host}"))?;
    ensure!(
        status.success(),
        "remote command failed on {host} ({status})"
    );
    Ok(())
}

fn ssh_capture(host: &str, command: &str) -> Result<String> {
    eprintln!("+ ssh -T -- {host} {}", shell_quote(command));
    let output = Command::new("ssh")
        .args(["-T", "--", host, command])
        .output()
        .with_context(|| format!("run ssh against {host}"))?;
    ensure_output(output, &format!("ssh {host}"))
}

fn ssh_stream_stdin(host: &str, command: &str, input: &[u8]) -> Result<()> {
    eprintln!("+ ssh -T -- {host} {}", shell_quote(command));
    let mut child = Command::new("ssh")
        .args(["-T", "--", host, command])
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("start ssh against {host}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input).context("write to ssh stdin")?;
    }
    let status = child
        .wait()
        .with_context(|| format!("wait for ssh against {host}"))?;
    ensure!(
        status.success(),
        "remote command failed on {host} ({status})"
    );
    Ok(())
}

fn run_checked(program: &str, args: &[&str]) -> Result<()> {
    let joined: Vec<String> = std::iter::once(program.to_owned())
        .chain(args.iter().map(|s| (*s).to_owned()))
        .collect();
    eprintln!("+ {}", shell_join(&joined));
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("start {program}"))?;
    ensure!(status.success(), "{program} failed ({status})");
    Ok(())
}

fn capture(program: &str, args: &[&str]) -> Result<String> {
    let joined: Vec<String> = std::iter::once(program.to_owned())
        .chain(args.iter().map(|s| (*s).to_owned()))
        .collect();
    eprintln!("+ {}", shell_join(&joined));
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("start {program}"))?;
    Ok(ensure_output(output, program)?.trim().to_owned())
}

fn ensure_output(output: Output, label: &str) -> Result<String> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            bail!("{label} failed ({}): {}", output.status, stderr.trim());
        }
        bail!("{label} failed ({})", output.status);
    }
    String::from_utf8(output.stdout).with_context(|| format!("non-UTF-8 output from {label}"))
}

fn which(tool: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(tool);
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(
                            b,
                            b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-' | b'_'
                        )
                })
            {
                arg.clone()
            } else {
                shell_quote(arg)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize_hex())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize_hex()
}

/// Minimal FIPS 180-4 SHA-256 implementation to avoid adding external crypto dependencies.
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(input.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(input.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&input[..take]);
            self.buffer_len += take;
            input = &input[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while input.len() >= 64 {
            let block: [u8; 64] = input[..64].try_into().unwrap();
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buffer_len = input.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, &chunk) in w[..16].iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &word) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer.fill(0);
            self.buffer_len = 0;
        } else {
            self.buffer[self.buffer_len..56].fill(0);
        }
        self.buffer[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(out, "{word:08x}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdk_fixture(root: &Path, version: &str) -> PathBuf {
        let sdk = root.join(format!("MacOSX{version}.sdk"));
        fs::create_dir_all(sdk.join("usr/lib")).unwrap();
        fs::write(sdk.join("usr/lib/libSystem.B.tbd"), "test library stub").unwrap();
        symlink("libSystem.B.tbd", sdk.join("usr/lib/libSystem.tbd")).unwrap();
        fs::write(
            sdk.join("SDKSettings.json"),
            serde_json::json!({
                "Version": version,
                "SupportedTargets": { "macosx": { "MinimumDeploymentTarget": "12.0" } }
            })
            .to_string(),
        )
        .unwrap();
        sdk
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sdk_packaging_preserves_symlinks_and_invalidates_cache() {
        let temp = TempDir::new().unwrap();
        let sdk = sdk_fixture(temp.path(), "27.2");
        let alias = temp.path().join("MacOSX.sdk");
        symlink(&sdk, &alias).unwrap();

        let info = read_sdk_info(&alias).unwrap();
        let cache = temp.path().join("cache");
        let archive = package_sdk(&info, &cache).unwrap();

        let listing = Command::new("tar")
            .args(["-tvzf"])
            .arg(&archive)
            .output()
            .unwrap();
        assert!(listing.status.success());
        let stdout = String::from_utf8_lossy(&listing.stdout);
        assert!(
            stdout.contains("MacOSX27.2.sdk/usr/lib/libSystem.tbd -> libSystem.B.tbd"),
            "unexpected tar listing:\n{stdout}"
        );

        assert_eq!(archive, package_sdk(&info, &cache).unwrap());
        fs::write(sdk.join("usr/lib/libSystem.B.tbd"), "changed stub contents").unwrap();
        assert_ne!(archive, package_sdk(&info, &cache).unwrap());
    }

    #[test]
    fn only_apple_macos_sdks_are_accepted() {
        let temp = TempDir::new().unwrap();
        let sdk = sdk_fixture(temp.path(), "27.2");
        fs::write(sdk.join("OpenSDK.json"), "{}").unwrap();
        let err = read_sdk_info(&sdk).unwrap_err();
        assert!(err.to_string().contains("Apple SDK"), "{err}");
    }

    #[test]
    fn deployment_target_validation_enforces_sdk_range() {
        let sdk = SdkInfo {
            path: PathBuf::from("/SDK"),
            version: "27.2".to_owned(),
            minimum: "12.0".to_owned(),
        };
        assert_eq!(resolve_deployment_target(None, &sdk).unwrap(), "12.0");
        assert_eq!(
            resolve_deployment_target(Some("15.0"), &sdk).unwrap(),
            "15.0"
        );
        let err = resolve_deployment_target(Some("10.15"), &sdk).unwrap_err();
        assert!(err.to_string().contains("supported version range"), "{err}");
    }

    #[test]
    fn parse_probe_ignores_login_banners() {
        let output =
            "Welcome to Ubuntu!\nmotd warning\nRBUILD_PROBE\tLinux\t/home/test\ntrailing banner\n";
        let (os, home) = parse_probe_output(output).unwrap();
        assert_eq!(os, "Linux");
        assert_eq!(home, "/home/test");
    }

    #[test]
    fn remote_upload_command_quotes_special_characters() {
        let remote = "/remote/odd ' path/$(literal)/sdk.tar.gz";
        let cmd = remote_upload_command(remote).unwrap();
        assert!(cmd.contains(&shell_quote(remote)));
        assert!(cmd.contains(&shell_quote(&format!("{remote}.part"))));
    }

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
