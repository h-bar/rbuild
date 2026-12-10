//! Cargo-specific target defaults, cache configuration, and output layout resolution.
mod flatten;
mod manifest_dir;
mod run;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use glob::{MatchOptions, Pattern};
use serde::Deserialize;

use super::definitions::{self, CargoDefinition};
use crate::paths::{canonicalize, path_string, require_within, resolve_output};
use crate::protocol::RunRequest;

pub(crate) use flatten::flatten_default_target_output;
pub(crate) use manifest_dir::find_compile_time_manifest_dir_uses;
pub(crate) use run::{
    CargoRunInvocation, parse_cargo_run, prepare_run_build_argv, resolve_run_artifact,
};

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

fn is_help_or_version_invocation(argv: &[String]) -> bool {
    argv.iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V"))
}

/// Resolve the local directory targeted by an explicit `--manifest-path` / `-m` or `-C`
/// option in a Cargo build/run invocation. Fails fast if an explicit path does not exist.
pub(crate) fn invocation_target_dir(cwd: &Path, argv: &[String]) -> Result<Option<PathBuf>> {
    if !definitions::is_cargo_build_or_run(argv) || is_help_or_version_invocation(argv) {
        return Ok(None);
    }
    let options = CargoOptions::parse(argv, &[]);
    let base = match options.chdir {
        Some(dir) => {
            let candidate = cwd.join(dir);
            let resolved = fs::canonicalize(&candidate)
                .with_context(|| format!("resolve Cargo -C directory {}", candidate.display()))?;
            ensure!(
                resolved.is_dir(),
                "Cargo -C path is not a directory: {}",
                resolved.display()
            );
            resolved
        }
        None => cwd.to_path_buf(),
    };
    if let Some(manifest) = options.manifest_path {
        let candidate = base.join(manifest);
        let resolved = fs::canonicalize(&candidate)
            .with_context(|| format!("resolve Cargo manifest path {}", candidate.display()))?;
        ensure!(
            resolved.is_file(),
            "Cargo manifest path is not a file: {}",
            resolved.display()
        );
        let dir = resolved
            .parent()
            .context("Cargo manifest has no parent directory")?;
        return Ok(Some(dir.to_path_buf()));
    }
    if options.chdir.is_some() {
        return Ok(Some(base));
    }
    Ok(None)
}

/// Return Cargo's effective local working directory after applying `-C`, if present.
pub(crate) fn effective_local_cwd(cwd: &Path, argv: &[String]) -> PathBuf {
    let options = CargoOptions::parse(argv, &[]);
    match options.chdir {
        Some(dir) => cwd.join(dir),
        None => cwd.to_path_buf(),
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
pub(super) struct CargoOptions<'a> {
    pub chdir: Option<&'a str>,
    pub manifest_path: Option<&'a str>,
    pub target_dir: Option<&'a str>,
    pub targets: Vec<&'a str>,
    pub profile: Option<&'a str>,
    pub release: bool,
    pub config: Vec<&'a str>,
}

impl<'a> CargoOptions<'a> {
    pub(super) fn parse(argv: &'a [String], release_flags: &[String]) -> Self {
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

    pub(super) fn profile_dir<'b>(&'b self, definition: &'b CargoDefinition) -> &'b str {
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

pub(super) fn resolved_targets(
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

pub(super) fn effective_working_directory(
    root: &Path,
    cwd: &Path,
    chdir: Option<&str>,
) -> Result<PathBuf> {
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

pub(super) fn target_directory(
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

pub(super) fn target_component(target: &str) -> Result<&Path> {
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

pub(super) fn single_component(path: &Path) -> Result<()> {
    ensure!(
        matches!(path.components().next(), Some(Component::Normal(_)))
            && path.components().count() == 1,
        "invalid Cargo output directory name: {}",
        path.display()
    );
    Ok(())
}

#[derive(Deserialize)]
pub(super) struct Manifest {
    pub package: Option<Package>,
    workspace: Option<Workspace>,
}

#[derive(Deserialize)]
pub(super) struct Package {
    pub name: Option<String>,
    workspace: Option<PathBuf>,
    #[serde(rename = "default-run")]
    pub default_run: Option<String>,
}

#[derive(Deserialize)]
struct Workspace {
    #[serde(default)]
    exclude: Vec<String>,
}

pub(super) fn find_manifest_path(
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

pub(super) fn workspace_root(
    root: &Path,
    cwd: &Path,
    manifest_path: Option<&str>,
) -> Result<PathBuf> {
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
pub(super) struct BuildConfig {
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

pub(super) fn project_cargo_config(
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

pub(super) fn cli_cargo_config(cwd: &Path, overrides: &[&str]) -> Result<BuildConfig> {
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

pub(super) fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read_to_string(path) {
        Ok(contents) => toml::from_str(&contents)
            .map(Some)
            .with_context(|| format!("parse {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}
