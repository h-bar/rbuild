//! Cargo-specific target defaults, cache configuration and output layout resolution.
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use glob::{MatchOptions, Pattern};
use serde::Deserialize;
use walkdir::WalkDir;

use crate::definitions::CargoDefinition;
use crate::paths::{canonicalize, path_string, require_within, resolve_output};
use crate::protocol::{CargoMessageFormat, CargoRunOptions, ExcludedPath, RunArtifact, RunRequest};

pub(crate) fn is_no_op_invocation(argv: &[String]) -> bool {
    argv.iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .any(|arg| {
            matches!(
                arg.as_str(),
                "--help" | "-h" | "--version" | "-V" | "--unit-graph"
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoRunInvocation {
    pub build_argv: Vec<String>,
    pub app_args: Vec<String>,
    pub chdir: Option<String>,
    pub no_exec: bool,
    pub options: CargoRunOptions,
}

/// Split a `cargo run` / `cargo r` invocation into a `cargo build` invocation for
/// remote compilation plus trailing arguments for local execution.
pub(crate) fn parse_cargo_run(argv: &[String]) -> Option<CargoRunInvocation> {
    let executable = Path::new(argv.first()?).file_name()?.to_str()?;
    if executable != "cargo" {
        return None;
    }

    let mut build_argv = vec![argv[0].clone()];
    let mut index = 1;
    let mut chdir: Option<String> = None;
    let mut no_exec = false;

    if argv.get(index).is_some_and(|arg| arg.starts_with('+')) {
        build_argv.push(argv[index].clone());
        index += 1;
    }

    let mut found_run = false;
    while index < argv.len() {
        let arg = argv[index].as_str();
        match arg {
            "run" | "r" => {
                found_run = true;
                build_argv.push("build".to_owned());
                index += 1;
                break;
            }
            "--" => return None,
            "-C" => {
                build_argv.push(arg.to_owned());
                if let Some(value) = argv.get(index + 1) {
                    chdir = Some(value.clone());
                    build_argv.push(value.clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            "--color" | "--config" | "-Z" => {
                build_argv.push(arg.to_owned());
                if let Some(value) = argv.get(index + 1) {
                    build_argv.push(value.clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            flag if flag.starts_with("-C") && flag.len() > 2 => {
                chdir = Some(flag[2..].to_owned());
                build_argv.push(flag.to_owned());
                index += 1;
            }
            flag if flag.starts_with('-') => {
                if matches!(flag, "-h" | "--help" | "-V" | "--version") {
                    no_exec = true;
                }
                build_argv.push(flag.to_owned());
                index += 1;
            }
            _ => return None,
        }
    }
    if !found_run {
        return None;
    }

    let mut app_args = Vec::new();
    let mut example = false;
    let mut target_name = None;
    let mut package = None;
    let mut message_format = CargoMessageFormat::InjectJson;

    while index < argv.len() {
        let arg = argv[index].as_str();
        if arg == "--" {
            app_args.extend(argv[index + 1..].iter().cloned());
            break;
        }
        if !arg.starts_with('-') {
            app_args.extend(argv[index..].iter().cloned());
            break;
        }
        if matches!(arg, "-h" | "--help" | "-V" | "--version" | "--unit-graph") {
            no_exec = true;
            build_argv.push(arg.to_owned());
            index += 1;
            continue;
        }
        if let Some((flag, value)) = arg.split_once('=') {
            match flag {
                "--message-format" => {
                    message_format = classify_message_format(value);
                    if !value.eq_ignore_ascii_case("human") {
                        build_argv.push(arg.to_owned());
                    }
                }
                "--bin" => {
                    example = false;
                    target_name = Some(value.to_owned());
                    build_argv.push(arg.to_owned());
                }
                "--example" => {
                    example = true;
                    target_name = Some(value.to_owned());
                    build_argv.push(arg.to_owned());
                }
                "--package" => {
                    package = Some(value.to_owned());
                    build_argv.push(arg.to_owned());
                }
                _ => build_argv.push(arg.to_owned()),
            }
            index += 1;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("-p")
            && !rest.is_empty()
        {
            package = Some(rest.to_owned());
            build_argv.push(arg.to_owned());
            index += 1;
            continue;
        }
        match arg {
            "--message-format" => {
                if let Some(value) = argv.get(index + 1).filter(|next| *next != "--") {
                    message_format = classify_message_format(value);
                    if !value.eq_ignore_ascii_case("human") {
                        build_argv.push(arg.to_owned());
                        build_argv.push(value.clone());
                    }
                    index += 2;
                } else {
                    build_argv.push(arg.to_owned());
                    index += 1;
                }
            }
            "--bin" => {
                example = false;
                build_argv.push(arg.to_owned());
                if let Some(value) = argv
                    .get(index + 1)
                    .filter(|next| *next != "--" && !next.starts_with('-'))
                {
                    target_name = Some(value.clone());
                    build_argv.push(value.clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            "--example" => {
                example = true;
                build_argv.push(arg.to_owned());
                if let Some(value) = argv
                    .get(index + 1)
                    .filter(|next| *next != "--" && !next.starts_with('-'))
                {
                    target_name = Some(value.clone());
                    build_argv.push(value.clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            "-p" | "--package" => {
                build_argv.push(arg.to_owned());
                if let Some(value) = argv
                    .get(index + 1)
                    .filter(|next| *next != "--" && !next.starts_with('-'))
                {
                    package = Some(value.clone());
                    build_argv.push(value.clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            "--color" | "--config" | "-Z" | "-F" | "--features" | "-j" | "--jobs" | "--profile"
            | "--target" | "--target-dir" | "-m" | "--manifest-path" | "--artifact-dir" => {
                build_argv.push(arg.to_owned());
                if let Some(value) = argv.get(index + 1).filter(|next| *next != "--") {
                    build_argv.push(value.clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            _ => {
                build_argv.push(arg.to_owned());
                index += 1;
            }
        }
    }

    if no_exec {
        build_argv = argv.to_vec();
        app_args.clear();
    }

    Some(CargoRunInvocation {
        build_argv,
        app_args,
        chdir,
        no_exec,
        options: CargoRunOptions {
            example,
            target_name,
            package,
            message_format,
        },
    })
}

fn classify_message_format(value: &str) -> CargoMessageFormat {
    if value.eq_ignore_ascii_case("human") {
        CargoMessageFormat::InjectJson
    } else if value.to_ascii_lowercase().starts_with("json") {
        CargoMessageFormat::UserJson
    } else {
        CargoMessageFormat::NonJson
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PreparedEnv {
    pub env: BTreeMap<String, String>,
    pub flatten_cargo_default_target: bool,
}

pub(crate) fn prepare(
    request: &RunRequest,
    inherited: impl Fn(&str) -> Option<OsString>,
) -> Result<PreparedEnv> {
    if is_no_op_invocation(&request.argv) {
        return Ok(PreparedEnv::default());
    }
    let root = canonicalize(Path::new(&request.root))?;
    let cwd = canonicalize(Path::new(&request.cwd))?;
    let environment = |name: &str| {
        request
            .env
            .get(name)
            .map(OsString::from)
            .or_else(|| inherited(name))
    };
    let options = CargoOptions::parse(&request.argv, &[]);
    let effective_cwd = effective_working_directory(&root, &cwd, options.chdir)?;
    let workspace = workspace_root(&root, &effective_cwd, options.manifest_path)?;
    let file = project_cargo_config(&effective_cwd, &environment)?;
    let cli = cli_cargo_config(&effective_cwd, &options.config)?;
    let target = target_directory(
        &effective_cwd,
        &workspace,
        &options,
        &environment,
        &file,
        &cli,
        "target",
    );
    require_within(&resolve_output(&target)?, &root)
        .context("Cargo target directory must be inside this invocation's workspace; use a relative target directory")?;
    let mut defaults = BTreeMap::new();
    let mut injected_default_target = false;
    // Resolve this on the worker, after sync, so both project and remote Cargo
    // configuration can override the client's platform without rewriting argv.
    if options.targets.is_empty()
        && environment("CARGO_BUILD_TARGET").is_none()
        && file.targets.is_none()
        && cli.targets.is_none()
        && let Some(target) = &request.client_target
    {
        defaults.insert("CARGO_BUILD_TARGET".into(), target.clone());
        injected_default_target = true;
    }
    if request.cargo_run.is_some()
        && let Some(client_target) = &request.client_target
    {
        let resolved_targets = resolved_targets(&options, &cli, &file, &|name| {
            defaults
                .get(name)
                .map(OsString::from)
                .or_else(|| environment(name))
        })?;
        ensure!(
            resolved_targets.len() == 1 && resolved_targets[0] == *client_target,
            "cargo run resolved target {:?}, which cannot execute on local client platform {:?} (use 'rbuild cargo build' to cross-compile without running)",
            resolved_targets,
            client_target
        );
    }
    // Cargo owns this native intermediate cache and its locks. Explicit native
    // settings keep precedence. Older Cargo versions ignore this environment
    // option and continue to build entirely inside the fresh target directory.
    if environment("CARGO_BUILD_BUILD_DIR").is_some()
        || file.build_dir.is_some()
        || cli.build_dir.is_some()
    {
        return Ok(PreparedEnv {
            env: defaults,
            flatten_cargo_default_target: injected_default_target,
        });
    }
    if let Some(root) = &request.cache_root {
        defaults.insert(
            "CARGO_BUILD_BUILD_DIR".into(),
            path_string(&Path::new(root).join("cargo-build"))?,
        );
    }
    Ok(PreparedEnv {
        env: defaults,
        flatten_cargo_default_target: injected_default_target,
    })
}

pub(crate) struct Layout {
    pub workspace: PathBuf,
    pub outputs: Vec<PathBuf>,
}

#[derive(Default)]
struct CargoOptions<'a> {
    chdir: Option<&'a str>,
    manifest_path: Option<&'a str>,
    target_dir: Option<&'a str>,
    targets: Vec<&'a str>,
    profile: Option<&'a str>,
    release: bool,
    config: Vec<&'a str>,
}

impl<'a> CargoOptions<'a> {
    fn parse(argv: &'a [String], release_flags: &[String]) -> Self {
        let mut options = Self::default();
        let mut args = argv[1..]
            .iter()
            .map(String::as_str)
            .take_while(|arg| *arg != "--");
        while let Some(arg) = args.next() {
            let (flag, assigned) = match arg.split_once('=') {
                Some((flag, value)) => (flag, Some(value)),
                None => (arg, None),
            };
            match flag {
                "-C" => options.chdir = assigned.or_else(|| args.next()),
                "--manifest-path" | "-m" => {
                    options.manifest_path = assigned.or_else(|| args.next())
                }
                "--target-dir" => options.target_dir = assigned.or_else(|| args.next()),
                "--profile" => options.profile = assigned.or_else(|| args.next()),
                "--target" => options.targets.extend(assigned.or_else(|| args.next())),
                "--config" => options.config.extend(assigned.or_else(|| args.next())),
                _ if arg.starts_with("-C") && arg.len() > 2 => options.chdir = Some(&arg[2..]),
                _ if arg.starts_with("-m") && arg.len() > 2 => {
                    options.manifest_path = Some(&arg[2..])
                }
                _ if release_flags.iter().any(|flag| flag == arg) => options.release = true,
                _ => {}
            }
        }
        options
    }

    fn profile_dir<'b>(&'b self, definition: &'b CargoDefinition) -> &'b str {
        if let Some(profile) = self.profile {
            definition
                .profile_dirs
                .get(profile)
                .map(String::as_str)
                .unwrap_or(profile)
        } else if self.release {
            &definition.release_profile
        } else {
            &definition.default_profile
        }
    }
}

pub(crate) fn layout(
    root: &Path,
    cwd: &Path,
    argv: &[String],
    environment: &impl Fn(&str) -> Option<OsString>,
    definition: &CargoDefinition,
    flatten_default_target: bool,
) -> Result<Layout> {
    let options = CargoOptions::parse(argv, &definition.release_flags);
    let effective_cwd = effective_working_directory(root, cwd, options.chdir)?;
    let workspace = workspace_root(root, &effective_cwd, options.manifest_path)?;
    let file_config = project_cargo_config(&effective_cwd, environment)?;
    let cli_config = cli_cargo_config(&effective_cwd, &options.config)?;
    let target_dir = target_directory(
        &effective_cwd,
        &workspace,
        &options,
        environment,
        &file_config,
        &cli_config,
        &definition.target_dir,
    );
    let target_dir = canonicalize(&target_dir)?;
    require_within(&target_dir, root)?;

    let profile = Path::new(options.profile_dir(definition));
    single_component(profile)?;
    let outputs = if flatten_default_target {
        vec![target_dir.join(profile)]
    } else {
        let targets = resolved_targets(&options, &cli_config, &file_config, environment)?;
        if targets.is_empty() {
            vec![target_dir.join(profile)]
        } else {
            targets
                .iter()
                .map(|target| {
                    let target = target_component(target)?;
                    Ok(target_dir.join(target).join(profile))
                })
                .collect::<Result<_>>()?
        }
    };
    Ok(Layout { workspace, outputs })
}

/// Move `<target_dir>/<client_target>/<profile>` to `<target_dir>/<profile>` inside the
/// disposable remote workspace so default client-target builds match local Cargo's layout.
pub(crate) fn flatten_default_target_output(
    request: &RunRequest,
    run_artifact: Option<&mut RunArtifact>,
) -> Result<()> {
    let Some(definition) =
        crate::definitions::find(&request.argv).and_then(|def| def.cargo.as_ref())
    else {
        return Ok(());
    };
    let root = canonicalize(Path::new(&request.root))?;
    let cwd = canonicalize(Path::new(&request.cwd))?;
    let environment = |name: &str| {
        request
            .env
            .get(name)
            .map(OsString::from)
            .or_else(|| std::env::var_os(name))
    };
    let options = CargoOptions::parse(&request.argv, &definition.release_flags);
    let effective_cwd = effective_working_directory(&root, &cwd, options.chdir)?;
    let workspace = workspace_root(&root, &effective_cwd, options.manifest_path)?;
    let file_config = project_cargo_config(&effective_cwd, &environment)?;
    let cli_config = cli_cargo_config(&effective_cwd, &options.config)?;
    let target_dir = target_directory(
        &effective_cwd,
        &workspace,
        &options,
        &environment,
        &file_config,
        &cli_config,
        &definition.target_dir,
    );
    let target_dir = canonicalize(&target_dir)?;
    require_within(&target_dir, &root)?;

    let profile = Path::new(options.profile_dir(definition));
    single_component(profile)?;
    let targets = resolved_targets(&options, &cli_config, &file_config, &environment)?;
    let [target] = targets.as_slice() else {
        return Ok(());
    };
    let target = target_component(target)?;
    let src = target_dir.join(target).join(profile);
    let dst = target_dir.join(profile);
    if !src.is_dir() || src == dst {
        return Ok(());
    }
    let canonical_src = canonicalize(&src)?;
    require_within(&canonical_src, &root)?;

    // In cross-builds, Cargo may also create host build-script/proc-macro directories at
    // `<target_dir>/<profile>`. Replace that host-only directory inside this disposable
    // workspace so only the client target's outputs are collected back to the client.
    match fs::symlink_metadata(&dst) {
        Ok(meta) if meta.file_type().is_dir() => {
            fs::remove_dir_all(&dst)
                .with_context(|| format!("replace host output directory {}", dst.display()))?;
        }
        Ok(_) => {
            fs::remove_file(&dst)
                .with_context(|| format!("replace output path {}", dst.display()))?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("inspect output path {}", dst.display()));
        }
    }
    fs::rename(&canonical_src, &dst).with_context(|| {
        format!(
            "move default-target output {} to {}",
            canonical_src.display(),
            dst.display()
        )
    })?;

    if let Some(artifact) = run_artifact {
        let rel_src = path_string(canonical_src.strip_prefix(&root)?)?;
        let rel_dst = path_string(dst.strip_prefix(&root)?)?;
        artifact.executable = rewrite_relative_prefix(&artifact.executable, &rel_src, &rel_dst);
        for dir in &mut artifact.library_dirs {
            *dir = rewrite_relative_prefix(dir, &rel_src, &rel_dst);
        }
    }
    Ok(())
}

fn rewrite_relative_prefix(path: &str, old_prefix: &str, new_prefix: &str) -> String {
    if path == old_prefix {
        new_prefix.to_owned()
    } else if let Some(rest) = path
        .strip_prefix(old_prefix)
        .and_then(|s| s.strip_prefix('/'))
    {
        format!("{new_prefix}/{rest}")
    } else {
        path.to_owned()
    }
}

fn resolved_targets(
    options: &CargoOptions<'_>,
    cli_config: &BuildConfig,
    file_config: &BuildConfig,
    environment: &impl Fn(&str) -> Option<OsString>,
) -> Result<Vec<String>> {
    if !options.targets.is_empty() {
        Ok(options.targets.iter().map(ToString::to_string).collect())
    } else if let Some(targets) = &cli_config.targets {
        Ok(targets.as_vec())
    } else if let Some(target) = environment("CARGO_BUILD_TARGET") {
        let target = target
            .into_string()
            .map_err(|_| anyhow::anyhow!("CARGO_BUILD_TARGET is not UTF-8"))?;
        Ok(vec![target])
    } else {
        Ok(file_config
            .targets
            .as_ref()
            .map(Targets::as_vec)
            .unwrap_or_default())
    }
}

/// Prepare the final `cargo build` argv on the worker for a `cargo run` request.
pub(crate) fn prepare_run_build_argv(
    request: &RunRequest,
    run_options: &CargoRunOptions,
) -> Result<Vec<String>> {
    let mut argv = request.argv.clone();
    if run_options.target_name.is_none() && !run_options.example && run_options.package.is_none() {
        let root = canonicalize(Path::new(&request.root))?;
        let cwd = canonicalize(Path::new(&request.cwd))?;
        let options = CargoOptions::parse(&request.argv, &[]);
        let effective_cwd = effective_working_directory(&root, &cwd, options.chdir)?;
        if let Some(manifest) = find_manifest_path(&root, &effective_cwd, options.manifest_path)?
            && let Some(details) = read_toml::<Manifest>(&manifest)?
            && let Some(default_run) = details.package.and_then(|pkg| pkg.default_run)
        {
            argv.push("--bin".to_owned());
            argv.push(default_run);
        }
    }
    if run_options.message_format == CargoMessageFormat::InjectJson {
        argv.push("--message-format=json-render-diagnostics".to_owned());
    }
    Ok(argv)
}

#[derive(Deserialize)]
struct ArtifactMessage {
    reason: String,
    manifest_path: Option<PathBuf>,
    target: Option<ArtifactTarget>,
    executable: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ArtifactTarget {
    #[serde(default)]
    kind: Vec<String>,
    name: String,
}

/// Identify the runnable executable and package metadata built for `cargo run`.
pub(crate) fn resolve_run_artifact(
    request: &RunRequest,
    run_options: &CargoRunOptions,
    stdout: &[u8],
) -> Result<RunArtifact> {
    let root = canonicalize(Path::new(&request.root))?;
    let cwd = canonicalize(Path::new(&request.cwd))?;
    let options = CargoOptions::parse(&request.argv, &[]);
    let effective_cwd = effective_working_directory(&root, &cwd, options.chdir)?;
    let expected_kind = if run_options.example {
        "example"
    } else {
        "bin"
    };

    if run_options.message_format == CargoMessageFormat::NonJson {
        return resolve_run_artifact_from_layout(request, run_options, &root, &cwd, &effective_cwd);
    }

    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for line in stdout.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_slice::<ArtifactMessage>(line) else {
            continue;
        };
        if message.reason != "compiler-artifact" {
            continue;
        }
        let (Some(executable), Some(target)) = (message.executable, message.target) else {
            continue;
        };
        if !target.kind.iter().any(|kind| kind == expected_kind) {
            continue;
        }
        let Ok(canonical_exe) = canonicalize(&executable) else {
            continue;
        };
        if !canonical_exe.starts_with(&root) || !canonical_exe.is_file() {
            continue;
        }
        if !seen.insert(canonical_exe.clone()) {
            continue;
        }
        candidates.push((target.name, canonical_exe, message.manifest_path));
    }

    if let Some(name) = &run_options.target_name {
        candidates.retain(|(target_name, _, _)| target_name == name);
    }

    if candidates.len() > 1
        && !run_options.example
        && let Some(selected) =
            select_default_run(&root, &effective_cwd, options.manifest_path, &candidates)?
    {
        candidates = vec![selected];
    }

    if candidates.is_empty() {
        bail!(
            "cargo build produced no runnable {expected_kind} target (specify one with --bin or --example)"
        );
    }
    if candidates.len() > 1 {
        let names: Vec<_> = candidates
            .iter()
            .map(|(name, _, _)| name.as_str())
            .collect();
        bail!(
            "could not determine which {expected_kind} to run (built: {}); pass --{expected_kind} <NAME> or set package.default-run in Cargo.toml",
            names.join(", ")
        );
    }

    let (_, executable, manifest_path) = candidates.pop().unwrap();
    let manifest_dir = match manifest_path {
        Some(path) => {
            let manifest = canonicalize(&path)?;
            require_within(&manifest, &root)?;
            manifest
                .parent()
                .context("Cargo manifest has no parent directory")?
                .to_owned()
        }
        None => effective_cwd,
    };
    build_run_artifact(&root, &executable, &manifest_dir, run_options.example)
}

fn select_default_run(
    root: &Path,
    effective_cwd: &Path,
    manifest_path: Option<&str>,
    candidates: &[(String, PathBuf, Option<PathBuf>)],
) -> Result<Option<(String, PathBuf, Option<PathBuf>)>> {
    if let Some(invoking) = find_manifest_path(root, effective_cwd, manifest_path)?
        && let Some(default_run) =
            read_toml::<Manifest>(&invoking)?.and_then(|m| m.package.and_then(|p| p.default_run))
        && let Some(found) = candidates.iter().find(|(name, _, path)| {
            name == &default_run
                && path
                    .as_ref()
                    .and_then(|p| canonicalize(p).ok())
                    .is_some_and(|p| p == invoking)
        })
    {
        return Ok(Some(found.clone()));
    }
    let unique_manifests: HashSet<PathBuf> = candidates
        .iter()
        .filter_map(|(_, _, path)| path.as_ref().and_then(|p| canonicalize(p).ok()))
        .collect();
    if unique_manifests.len() == 1
        && let Some(manifest) = unique_manifests.into_iter().next()
        && let Some(default_run) =
            read_toml::<Manifest>(&manifest)?.and_then(|m| m.package.and_then(|p| p.default_run))
        && let Some(found) = candidates.iter().find(|(name, _, _)| name == &default_run)
    {
        return Ok(Some(found.clone()));
    }
    Ok(None)
}

fn resolve_run_artifact_from_layout(
    request: &RunRequest,
    run_options: &CargoRunOptions,
    root: &Path,
    cwd: &Path,
    effective_cwd: &Path,
) -> Result<RunArtifact> {
    let definition = crate::definitions::find(&request.argv)
        .and_then(|def| def.cargo.as_ref())
        .context("missing Cargo build definition")?;
    let environment = |name: &str| {
        request
            .env
            .get(name)
            .map(OsString::from)
            .or_else(|| std::env::var_os(name))
    };
    let build_layout = layout(root, cwd, &request.argv, &environment, definition, false)?;
    let output_dir = build_layout
        .outputs
        .first()
        .context("missing Cargo output directory")?;
    let bin_dir = if run_options.example {
        output_dir.join("examples")
    } else {
        output_dir.clone()
    };
    let options = CargoOptions::parse(&request.argv, &definition.release_flags);
    let manifest = find_manifest_path(root, effective_cwd, options.manifest_path)?;
    let manifest_dir = manifest
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_owned)
        .unwrap_or_else(|| effective_cwd.to_owned());
    let name = if let Some(name) = &run_options.target_name {
        name.clone()
    } else if let Some(path) = &manifest
        && let Some(pkg) = read_toml::<Manifest>(path)?.and_then(|m| m.package)
    {
        pkg.default_run
            .or(pkg.name)
            .context("could not determine binary name from Cargo.toml; pass --bin <NAME>")?
    } else {
        bail!(
            "could not determine binary name; pass --bin <NAME> or omit non-JSON --message-format"
        );
    };
    let executable = canonicalize(&bin_dir.join(&name)).with_context(|| {
        format!(
            "expected built executable {name:?} in {}",
            bin_dir.display()
        )
    })?;
    build_run_artifact(root, &executable, &manifest_dir, run_options.example)
}

fn build_run_artifact(
    root: &Path,
    executable: &Path,
    manifest_dir: &Path,
    example: bool,
) -> Result<RunArtifact> {
    require_within(executable, root)?;
    ensure!(
        executable.is_file(),
        "built executable is not a regular file: {}",
        executable.display()
    );
    require_within(manifest_dir, root)?;
    let profile_dir = executable.parent().and_then(|parent| {
        if example {
            parent.parent()
        } else {
            Some(parent)
        }
    });
    let mut library_dirs = Vec::new();
    if let Some(profile_dir) = profile_dir {
        for candidate in [profile_dir.join("deps"), profile_dir.to_owned()] {
            if candidate.is_dir()
                && let Ok(canonical) = canonicalize(&candidate)
                && canonical.starts_with(root)
                && let Ok(relative) = canonical.strip_prefix(root)
            {
                let rel = path_string(relative)?;
                if !library_dirs.contains(&rel) {
                    library_dirs.push(rel);
                }
            }
        }
    }
    Ok(RunArtifact {
        executable: path_string(executable.strip_prefix(root)?)?,
        manifest_dir: path_string(manifest_dir.strip_prefix(root)?)?,
        library_dirs,
    })
}

fn effective_working_directory(root: &Path, cwd: &Path, chdir: Option<&str>) -> Result<PathBuf> {
    match chdir {
        Some(dir) => {
            let resolved = canonicalize(&cwd.join(dir))?;
            require_within(&resolved, root)
                .context("Cargo -C working directory must be inside this invocation's workspace")?;
            Ok(resolved)
        }
        None => Ok(cwd.to_path_buf()),
    }
}

fn target_directory(
    cwd: &Path,
    workspace: &Path,
    options: &CargoOptions<'_>,
    environment: &impl Fn(&str) -> Option<OsString>,
    file: &BuildConfig,
    cli: &BuildConfig,
    default: &str,
) -> PathBuf {
    options
        .target_dir
        .map(|value| cwd.join(value))
        .or_else(|| environment("CARGO_TARGET_DIR").map(|value| cwd.join(value)))
        .or_else(|| cli.target_dir.clone())
        .or_else(|| environment("CARGO_BUILD_TARGET_DIR").map(|value| cwd.join(value)))
        .or_else(|| file.target_dir.clone())
        .unwrap_or_else(|| workspace.join(default))
}

fn target_component(target: &str) -> Result<&Path> {
    ensure!(
        target != "host-tuple",
        "Cargo collection requires an explicit target triple instead of host-tuple"
    );
    let path = Path::new(target);
    let path = if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        Path::new(
            path.file_stem()
                .context("invalid custom Cargo target file")?,
        )
    } else {
        path
    };
    single_component(path)?;
    Ok(path)
}

fn single_component(path: &Path) -> Result<()> {
    ensure!(
        matches!(path.components().next(), Some(Component::Normal(_)))
            && path.components().count() == 1,
        "invalid Cargo output directory name: {}",
        path.display()
    );
    Ok(())
}

#[derive(Deserialize)]
struct Manifest {
    package: Option<Package>,
    workspace: Option<Workspace>,
}

#[derive(Deserialize)]
struct Package {
    name: Option<String>,
    workspace: Option<PathBuf>,
    #[serde(rename = "default-run")]
    default_run: Option<String>,
}

#[derive(Deserialize)]
struct Workspace {
    #[serde(default)]
    exclude: Vec<String>,
}

fn find_manifest_path(
    root: &Path,
    cwd: &Path,
    manifest_path: Option<&str>,
) -> Result<Option<PathBuf>> {
    let manifest = if let Some(path) = manifest_path {
        Some(cwd.join(path))
    } else {
        cwd.ancestors()
            .take_while(|directory| directory.starts_with(root))
            .map(|directory| directory.join("Cargo.toml"))
            .find(|path| path.is_file())
    };
    let Some(manifest) = manifest else {
        return Ok(None);
    };
    let manifest = canonicalize(&manifest)?;
    require_within(&manifest, root)?;
    Ok(Some(manifest))
}

fn workspace_root(root: &Path, cwd: &Path, manifest_path: Option<&str>) -> Result<PathBuf> {
    let manifest = find_manifest_path(root, cwd, manifest_path)?
        .context("Cargo.toml not found from the command working directory")?;
    let directory = manifest
        .parent()
        .context("Cargo.toml has no parent directory")?;
    let details: Manifest =
        read_toml(&manifest)?.with_context(|| format!("missing {}", manifest.display()))?;
    if details.workspace.is_some() {
        return Ok(directory.to_owned());
    }
    if let Some(workspace) = details.package.and_then(|package| package.workspace) {
        let workspace = canonicalize(&directory.join(workspace))?;
        require_within(&workspace, root)?;
        return Ok(workspace);
    }
    for parent in directory.ancestors().skip(1) {
        let Some(candidate) = read_toml::<Manifest>(&parent.join("Cargo.toml"))? else {
            continue;
        };
        if let Some(workspace) = candidate.workspace {
            if workspace_excludes(&workspace, parent, directory)? {
                break;
            }
            require_within(parent, root)?;
            return Ok(parent.to_owned());
        }
    }
    Ok(directory.to_owned())
}

fn workspace_excludes(workspace: &Workspace, root: &Path, package: &Path) -> Result<bool> {
    let relative = package.strip_prefix(root)?;
    let options = MatchOptions {
        require_literal_separator: true,
        ..MatchOptions::new()
    };
    for exclusion in &workspace.exclude {
        let pattern = Pattern::new(exclusion)?;
        if relative
            .ancestors()
            .any(|path| pattern.matches_path_with(path, options))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Default, Deserialize)]
struct CargoConfig {
    include: Option<toml::Value>,
    #[serde(default)]
    build: BuildConfig,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct BuildConfig {
    target_dir: Option<PathBuf>,
    build_dir: Option<PathBuf>,
    #[serde(rename = "target")]
    targets: Option<Targets>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Targets {
    One(String),
    Many(Vec<String>),
}

impl Targets {
    fn as_vec(&self) -> Vec<String> {
        match self {
            Self::One(target) => vec![target.clone()],
            Self::Many(targets) => targets.clone(),
        }
    }
}

impl BuildConfig {
    fn apply(&mut self, config: CargoConfig, base: &Path) -> Result<()> {
        ensure!(
            config.include.is_none(),
            "Cargo configuration include overlays are not supported for collection"
        );
        if let Some(dir) = config.build.target_dir {
            self.target_dir = Some(base.join(dir));
        }
        if let Some(dir) = config.build.build_dir {
            self.build_dir = Some(base.join(dir));
        }
        match config.build.targets {
            Some(Targets::Many(targets)) => match &mut self.targets {
                Some(Targets::Many(current)) => current.extend(targets),
                _ => self.targets = Some(Targets::Many(targets)),
            },
            Some(targets) => self.targets = Some(targets),
            None => {}
        }
        Ok(())
    }
}

fn project_cargo_config(
    cwd: &Path,
    environment: &impl Fn(&str) -> Option<OsString>,
) -> Result<BuildConfig> {
    let mut config = BuildConfig::default();
    let home = environment("CARGO_HOME")
        .map(|value| cwd.join(value))
        .or_else(|| environment("HOME").map(|value| cwd.join(value).join(".cargo")));
    if let Some(home) = &home {
        let base = home.parent().unwrap_or(home);
        read_config_dir(&mut config, home, base)?;
    }
    let ancestors: Vec<_> = cwd.ancestors().collect();
    for parent in ancestors.into_iter().rev() {
        let directory = parent.join(".cargo");
        if Some(&directory) != home.as_ref() {
            read_config_dir(&mut config, &directory, parent)?;
        }
    }
    Ok(config)
}

fn read_config_dir(config: &mut BuildConfig, directory: &Path, base: &Path) -> Result<()> {
    if let Some(loaded) = read_toml::<CargoConfig>(&directory.join("config"))? {
        config.apply(loaded, base)?;
    } else if let Some(loaded) = read_toml::<CargoConfig>(&directory.join("config.toml"))? {
        config.apply(loaded, base)?;
    }
    Ok(())
}

fn cli_cargo_config(cwd: &Path, overrides: &[&str]) -> Result<BuildConfig> {
    let mut config = BuildConfig::default();
    for &value in overrides {
        if value.contains('=') {
            let loaded = toml::from_str(value).context("parse Cargo --config value")?;
            config.apply(loaded, cwd)?;
        } else {
            let path = cwd.join(value);
            let loaded =
                read_toml(&path)?.with_context(|| format!("missing {}", path.display()))?;
            let base = path
                .parent()
                .and_then(Path::parent)
                .unwrap_or(Path::new("/"));
            config.apply(loaded, base)?;
        }
    }
    Ok(config)
}

fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read_to_string(path) {
        Ok(contents) => toml::from_str(&contents)
            .map(Some)
            .with_context(|| format!("parse {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Scan synced `.rs` files in `root` for compile-time `env!("CARGO_MANIFEST_DIR")`
/// or `option_env!("CARGO_MANIFEST_DIR")` uses that could bake the remote workspace
/// path into the compiled binary.
pub(crate) fn find_compile_time_manifest_dir_uses(
    root: &Path,
    excluded: &[ExcludedPath],
    include_tests: bool,
) -> Vec<String> {
    let excluded_dirs: HashSet<PathBuf> = excluded
        .iter()
        .filter(|entry| entry.directory)
        .map(|entry| PathBuf::from(std::ffi::OsStr::from_bytes(&entry.path)))
        .collect();
    let excluded_files: HashSet<PathBuf> = excluded
        .iter()
        .filter(|entry| !entry.directory)
        .map(|entry| PathBuf::from(std::ffi::OsStr::from_bytes(&entry.path)))
        .collect();

    let mut matches = Vec::new();
    let mut walk = WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter();
    while let Some(entry) = walk.next() {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let file_name = entry.file_name().to_str();
        if entry.file_type().is_dir() {
            if excluded_dirs.contains(relative)
                || matches!(file_name, Some(".git" | "target" | "node_modules"))
                || (!include_tests && file_name == Some("tests"))
            {
                walk.skip_current_dir();
            }
            continue;
        }
        if !entry.file_type().is_file() || excluded_files.contains(relative) {
            continue;
        }
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("rs")
            || file_name == Some("build.rs")
        {
            continue;
        }
        let Ok(contents) = fs::read_to_string(entry.path()) else {
            continue;
        };
        if has_compile_time_manifest_dir_use(&contents)
            && let Some(text) = relative.to_str()
        {
            matches.push(text.to_owned());
        }
    }
    matches.sort();
    matches
}

pub(crate) fn has_compile_time_manifest_dir_use(source: &str) -> bool {
    if !source.contains("CARGO_MANIFEST_DIR") {
        return false;
    }
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut pending_cfg_test = false;
    let mut cfg_test_depth: usize = 0;
    let mut include_delims: Vec<u8> = Vec::new();

    while i < len {
        // Line comment `// ...`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < len && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                break;
            }
            continue;
        }
        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        if let Some(end) = skip_raw_string(bytes, i) {
            i = end;
            continue;
        }
        // Regular string literal `"..."`
        if bytes[i] == b'"' {
            i = skip_quoted_string(bytes, i);
            continue;
        }
        // Character literal `'a'`, `'\''`, `'{'` (without eating lifetimes like `'a`)
        if bytes[i] == b'\'' {
            if let Some(end) = skip_char_literal(source, i) {
                i = end;
                continue;
            }
            i += 1;
            continue;
        }
        // Attribute `#[cfg(test)]`
        if cfg_test_depth == 0
            && i + 1 < len
            && bytes[i] == b'#'
            && bytes[i + 1] == b'['
            && let Some(end) = match_cfg_test_attr(bytes, i)
        {
            pending_cfg_test = true;
            i = end;
            continue;
        }
        // Track `#[cfg(test)]` block delimiters and `include*!(...)` macro delimiters
        match bytes[i] {
            b'{' => {
                if cfg_test_depth > 0 {
                    cfg_test_depth += 1;
                } else if pending_cfg_test {
                    pending_cfg_test = false;
                    cfg_test_depth = 1;
                }
                if !include_delims.is_empty() {
                    include_delims.push(b'}');
                }
                i += 1;
                continue;
            }
            b'}' => {
                cfg_test_depth = cfg_test_depth.saturating_sub(1);
                if include_delims.last() == Some(&b'}') {
                    include_delims.pop();
                }
                i += 1;
                continue;
            }
            b'(' => {
                if !include_delims.is_empty() {
                    include_delims.push(b')');
                }
                i += 1;
                continue;
            }
            b')' => {
                if include_delims.last() == Some(&b')') {
                    include_delims.pop();
                }
                i += 1;
                continue;
            }
            b'[' => {
                if !include_delims.is_empty() {
                    include_delims.push(b']');
                }
                i += 1;
                continue;
            }
            b']' => {
                if include_delims.last() == Some(&b']') {
                    include_delims.pop();
                }
                i += 1;
                continue;
            }
            b';' => {
                if cfg_test_depth == 0 {
                    pending_cfg_test = false;
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        // Identifiers and macro invocations
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            if cfg_test_depth > 0 {
                continue;
            }
            let ident = &source[start..i];
            if matches!(ident, "include_str" | "include_bytes" | "include") {
                let mut cursor = skip_ws(bytes, i);
                if cursor < len && bytes[cursor] == b'!' {
                    cursor = skip_ws(bytes, cursor + 1);
                    if let Some(close) = cursor.checked_sub(0).and_then(|pos| {
                        bytes.get(pos).and_then(|&b| match b {
                            b'(' => Some(b')'),
                            b'[' => Some(b']'),
                            b'{' => Some(b'}'),
                            _ => None,
                        })
                    }) {
                        include_delims.push(close);
                        i = cursor + 1;
                        continue;
                    }
                }
            } else if include_delims.is_empty()
                && matches!(ident, "env" | "option_env")
                && matches_manifest_dir_macro(bytes, i)
            {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_quoted_string(bytes: &[u8], mut i: usize) -> usize {
    i += 1; // opening '"'
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == b'"' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if matches!(bytes.get(i), Some(b'b' | b'c')) && bytes.get(i + 1) == Some(&b'r') {
        i += 2;
    } else if bytes.get(i) == Some(&b'r') {
        i += 1;
    } else {
        return None;
    }
    // Avoid matching identifiers like `return` or `bar"..."`.
    if start > 0 && is_ident_continue(bytes[start - 1]) {
        return None;
    }
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

fn skip_char_literal(source: &str, start: usize) -> Option<usize> {
    let rest = &source[start + 1..];
    let mut chars = rest.chars();
    let first = chars.next()?;
    if first == '\\' {
        let mut cursor = start + 2;
        let bytes = source.as_bytes();
        while cursor < bytes.len() && cursor - start <= 12 {
            if bytes[cursor] == b'\'' {
                return Some(cursor + 1);
            }
            if bytes[cursor] == b'\n' {
                return None;
            }
            cursor += 1;
        }
        return None;
    }
    if first != '\'' && first != '\n' && chars.next() == Some('\'') {
        return Some(start + 1 + first.len_utf8() + 1);
    }
    None
}

fn match_cfg_test_attr(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = skip_ws(bytes, start + 2); // after `#[`
    if !bytes.get(i..)?.starts_with(b"cfg") {
        return None;
    }
    i += 3;
    if bytes.get(i).is_some_and(|&b| is_ident_continue(b)) {
        return None;
    }
    i = skip_ws(bytes, i);
    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    i = skip_ws(bytes, i + 1);
    if !bytes.get(i..)?.starts_with(b"test") {
        return None;
    }
    i += 4;
    if bytes.get(i).is_some_and(|&b| is_ident_continue(b)) {
        return None;
    }
    i = skip_ws(bytes, i);
    if bytes.get(i) != Some(&b')') {
        return None;
    }
    i = skip_ws(bytes, i + 1);
    if bytes.get(i) != Some(&b']') {
        return None;
    }
    Some(i + 1)
}

fn matches_manifest_dir_macro(bytes: &[u8], after_ident: usize) -> bool {
    let mut i = skip_ws(bytes, after_ident);
    if bytes.get(i) != Some(&b'!') {
        return false;
    }
    i = skip_ws(bytes, i + 1);
    let close = match bytes.get(i) {
        Some(b'(') => b')',
        Some(b'[') => b']',
        Some(b'{') => b'}',
        _ => return false,
    };
    i = skip_ws(bytes, i + 1);
    let needle = b"\"CARGO_MANIFEST_DIR\"";
    if !bytes.get(i..).is_some_and(|rest| rest.starts_with(needle)) {
        return false;
    }
    i = skip_ws(bytes, i + needle.len());
    matches!(bytes.get(i), Some(&b) if b == close || b == b',')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_cargo_run_into_build_argv_and_app_args() {
        let parsed = parse_cargo_run(&strings(&[
            "cargo",
            "+nightly",
            "-C",
            "crates/api",
            "r",
            "--release",
            "--bin",
            "server",
            "--features",
            "tls",
            "--",
            "--port",
            "8080",
        ]))
        .unwrap();
        assert_eq!(
            parsed.build_argv,
            strings(&[
                "cargo",
                "+nightly",
                "-C",
                "crates/api",
                "build",
                "--release",
                "--bin",
                "server",
                "--features",
                "tls",
            ])
        );
        assert_eq!(parsed.app_args, strings(&["--port", "8080"]));
        assert_eq!(parsed.chdir.as_deref(), Some("crates/api"));
        assert!(!parsed.no_exec);
        assert!(!parsed.options.example);
        assert_eq!(parsed.options.target_name.as_deref(), Some("server"));
        assert_eq!(
            parsed.options.message_format,
            CargoMessageFormat::InjectJson
        );

        // Positional app arguments without `--` stop Cargo option parsing immediately.
        let positional = parse_cargo_run(&strings(&[
            "cargo",
            "run",
            "--example",
            "demo",
            "subcmd",
            "--target-dir",
            "/local/keep",
        ]))
        .unwrap();
        assert_eq!(
            positional.build_argv,
            strings(&["cargo", "build", "--example", "demo"])
        );
        assert_eq!(
            positional.app_args,
            strings(&["subcmd", "--target-dir", "/local/keep"])
        );
        assert!(positional.options.example);
        assert_eq!(positional.options.target_name.as_deref(), Some("demo"));

        // `--help` before `--` is a no-op; `-- --help` is an app argument.
        let help = parse_cargo_run(&strings(&["cargo", "run", "--help"])).unwrap();
        assert!(help.no_exec);
        assert_eq!(help.build_argv, strings(&["cargo", "run", "--help"]));
        let app_help = parse_cargo_run(&strings(&["cargo", "run", "--", "--help"])).unwrap();
        assert!(!app_help.no_exec);
        assert_eq!(app_help.app_args, strings(&["--help"]));

        // `--message-format` modes.
        let human = parse_cargo_run(&strings(&["cargo", "run", "--message-format=human"])).unwrap();
        assert_eq!(human.options.message_format, CargoMessageFormat::InjectJson);
        assert_eq!(human.build_argv, strings(&["cargo", "build"]));
        let user_json =
            parse_cargo_run(&strings(&["cargo", "run", "--message-format=json"])).unwrap();
        assert_eq!(
            user_json.options.message_format,
            CargoMessageFormat::UserJson
        );
        let short =
            parse_cargo_run(&strings(&["cargo", "run", "--message-format", "short"])).unwrap();
        assert_eq!(short.options.message_format, CargoMessageFormat::NonJson);

        assert!(parse_cargo_run(&strings(&["cargo", "build"])).is_none());
    }

    #[test]
    fn detects_only_runtime_compile_time_manifest_dir_macros() {
        for should_warn in [
            r#"fn main() { let p = env!("CARGO_MANIFEST_DIR"); }"#,
            r#"fn main() { let p = option_env!( "CARGO_MANIFEST_DIR" ); }"#,
            r#"fn main() { let p = std::env!("CARGO_MANIFEST_DIR", "missing"); }"#,
            r#"#[cfg(test)] mod tests; fn main() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
            r#"#[cfg(test)] mod tests { fn t() { let _ = '{'; } } fn main() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
            r#"fn f<'a>(s: &'a str) { let c = '"'; let _ = (s, c, env!("CARGO_MANIFEST_DIR")); }"#,
        ] {
            assert!(
                has_compile_time_manifest_dir_use(should_warn),
                "expected warning for: {should_warn}"
            );
        }

        for safe in [
            r#"const DATA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/a.txt"));"#,
            r#"const BIN: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/a.bin"));"#,
            r#"include!(concat!(env!("CARGO_MANIFEST_DIR"), "/gen.rs"));"#,
            r#"fn main() { let _ = std::env::var("CARGO_MANIFEST_DIR"); }"#,
            r#"// let _ = env!("CARGO_MANIFEST_DIR");"#,
            r#"/* /* nested */ env!("CARGO_MANIFEST_DIR") */"#,
            r#"const S: &str = "env!(\"CARGO_MANIFEST_DIR\")";"#,
            r##"const R: &str = r#"env!("CARGO_MANIFEST_DIR")"#;"##,
            r#"#[cfg(test)] mod tests { fn t() { let _ = env!("CARGO_MANIFEST_DIR"); } }"#,
            r#"fn main() { let _ = my_env!("CARGO_MANIFEST_DIR"); }"#,
        ] {
            assert!(
                !has_compile_time_manifest_dir_use(safe),
                "unexpected warning for: {safe}"
            );
        }
    }

    #[test]
    fn scans_project_skipping_build_rs_tests_and_ignored_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::create_dir_all(root.join("ignored_dir")).unwrap();
        fs::write(
            root.join("build.rs"),
            r#"fn main() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
        )
        .unwrap();
        fs::write(
            root.join("tests/it.rs"),
            r#"fn t() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
        )
        .unwrap();
        fs::write(
            root.join("ignored_dir/gen.rs"),
            r#"fn g() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
        )
        .unwrap();
        fs::write(
            root.join("src/main.rs"),
            r#"fn main() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
        )
        .unwrap();
        let excluded = vec![ExcludedPath {
            path: b"ignored_dir".to_vec(),
            directory: true,
        }];
        assert_eq!(
            find_compile_time_manifest_dir_uses(root, &excluded, false),
            vec!["src/main.rs"]
        );
        assert_eq!(
            find_compile_time_manifest_dir_uses(root, &excluded, true),
            vec!["src/main.rs", "tests/it.rs"]
        );
    }

    #[test]
    fn flattens_default_target_output_replacing_host_profile_dir_and_updating_artifact() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname='api'\n").unwrap();
        // Simulate host proc-macro/build-script output at `target/debug/` alongside
        // client-target output at `target/aarch64-apple-darwin/debug/`.
        fs::create_dir_all(root.join("target/debug/build")).unwrap();
        fs::write(root.join("target/debug/build/host-script"), "linux-elf").unwrap();
        fs::create_dir_all(root.join("target/aarch64-apple-darwin/debug/deps")).unwrap();
        fs::write(root.join("target/aarch64-apple-darwin/debug/api"), "mach-o").unwrap();
        fs::write(
            root.join("target/aarch64-apple-darwin/debug/deps/lib.dylib"),
            "dylib",
        )
        .unwrap();

        let mut request = RunRequest {
            root: path_string(&root).unwrap(),
            cache_root: None,
            client_target: Some("aarch64-apple-darwin".to_owned()),
            cwd: path_string(&root).unwrap(),
            argv: strings(&["cargo", "build"]),
            env: BTreeMap::from([(
                "CARGO_BUILD_TARGET".to_owned(),
                "aarch64-apple-darwin".to_owned(),
            )]),
            terminal: crate::protocol::TerminalState::default(),
            cargo_run: None,
        };
        let mut artifact = RunArtifact {
            executable: "target/aarch64-apple-darwin/debug/api".to_owned(),
            manifest_dir: String::new(),
            library_dirs: vec![
                "target/aarch64-apple-darwin/debug/deps".to_owned(),
                "target/aarch64-apple-darwin/debug".to_owned(),
            ],
        };
        flatten_default_target_output(&request, Some(&mut artifact)).unwrap();
        assert_eq!(fs::read(root.join("target/debug/api")).unwrap(), b"mach-o");
        assert!(root.join("target/debug/deps/lib.dylib").is_file());
        assert!(!root.join("target/debug/build/host-script").exists());
        assert!(!root.join("target/aarch64-apple-darwin/debug").exists());
        assert_eq!(artifact.executable, "target/debug/api");
        assert_eq!(
            artifact.library_dirs,
            vec!["target/debug/deps", "target/debug"]
        );

        // Release builds flatten to `target/release/`.
        fs::create_dir_all(root.join("target/aarch64-apple-darwin/release")).unwrap();
        fs::write(
            root.join("target/aarch64-apple-darwin/release/api"),
            "mach-o-rel",
        )
        .unwrap();
        request.argv = strings(&["cargo", "build", "--release"]);
        flatten_default_target_output(&request, None).unwrap();
        assert_eq!(
            fs::read(root.join("target/release/api")).unwrap(),
            b"mach-o-rel"
        );
    }
}
