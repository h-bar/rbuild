//! `cargo run` argument splitting and built executable resolution.
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use super::{
    CargoOptions, Manifest, effective_working_directory, find_manifest_path, layout, read_toml,
};
use crate::paths::{canonicalize, path_string, require_within};
use crate::protocol::{CargoMessageFormat, CargoRunOptions, RunArtifact, RunRequest};
use crate::tools::definitions;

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
    let definition = definitions::find(&request.argv)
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
}
