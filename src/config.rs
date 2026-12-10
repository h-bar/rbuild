use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::paths::{join_path, lexical_absolute, map_value_from, path_string};
use crate::protocol::{RunRequest, TerminalState};
use crate::tools::definitions::{self, Environment};

pub(crate) const DEFAULT_IGNORE_PATTERNS: &[&str] =
    &[".git", "target/", "node_modules/", ".DS_Store"];

#[derive(Debug)]
pub struct Project {
    pub root: PathBuf,
    pub config: ProjectConfig,
}

#[derive(Debug, Default, Clone)]
pub struct DiscoverOptions {
    pub host: Option<String>,
    pub root: Option<PathBuf>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserConfig {
    pub remote: UserRemoteConfig,
    pub env: Environment,
    pub sync: SyncConfig,
    pub local: LocalConfig,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserRemoteConfig {
    pub host: Option<String>,
    pub runner: Option<String>,
    pub root: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyncConfig {
    pub default_ignore: Option<Vec<String>>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalConfig {
    pub hosts: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub remote: RemoteConfig,
    #[serde(default)]
    pub env: Environment,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProjectConfig {
    #[serde(default)]
    remote: UserRemoteConfig,
    #[serde(default)]
    env: Environment,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteConfig {
    pub host: String,
    #[serde(default = "default_runner")]
    pub runner: String,
    pub root: Option<String>,
}

fn default_runner() -> String {
    "~/.local/bin/rbuild".to_owned()
}

impl UserConfig {
    pub fn load() -> Result<Self> {
        Self::load_with_env(|name| std::env::var_os(name))
    }

    pub(crate) fn load_with_env(env: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let Some(path) = user_config_path(env) else {
            return Ok(Self::default());
        };
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let config: Self =
            toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))?;
        config
            .validate()
            .with_context(|| format!("invalid {}", path.display()))?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if let Some(host) = &self.remote.host {
            validate_host(host)?;
        }
        if let Some(runner) = &self.remote.runner {
            validate_runner(runner)?;
        }
        if let Some(root) = &self.remote.root {
            validate_remote_root(root)?;
        }
        validate_environment(&self.env)?;
        for host in &self.local.hosts {
            ensure!(
                !host.is_empty() && !host.contains('\0') && !host.contains(char::is_whitespace),
                "local.hosts entries must be nonempty host names"
            );
        }
        Ok(())
    }
}

fn user_config_path(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(xdg) = env("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Some(path.join("rbuild/config.toml"));
        }
    }
    let home = env("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".config/rbuild/config.toml"))
}

impl Project {
    pub fn discover(start: &Path) -> Result<Self> {
        Self::resolve(start, &DiscoverOptions::default(), &UserConfig::default())
    }

    pub fn resolve(start: &Path, options: &DiscoverOptions, user: &UserConfig) -> Result<Self> {
        Self::resolve_with_target(start, None, options, user)
    }

    pub fn resolve_with_target(
        cwd: &Path,
        target_dir: Option<&Path>,
        options: &DiscoverOptions,
        user: &UserConfig,
    ) -> Result<Self> {
        let cwd = fs::canonicalize(cwd)
            .with_context(|| format!("resolve working directory {}", cwd.display()))?;
        let start = match target_dir {
            Some(dir) => fs::canonicalize(dir)
                .with_context(|| format!("resolve command directory {}", dir.display()))?,
            None => cwd.clone(),
        };

        if let Some(explicit_root) = &options.root {
            let candidate = if explicit_root.is_absolute() {
                explicit_root.clone()
            } else {
                cwd.join(explicit_root)
            };
            let root = fs::canonicalize(&candidate)
                .with_context(|| format!("resolve --root {}", candidate.display()))?;
            ensure!(
                root.is_dir(),
                "--root {} is not a directory",
                root.display()
            );
            ensure!(
                start.starts_with(&root),
                "{} {} is outside --root {}",
                if target_dir.is_some() {
                    "command target"
                } else {
                    "working directory"
                },
                start.display(),
                root.display()
            );
            let project_toml = read_raw_project_config(&root.join("rbuild.toml"))?;
            let fallback_remote = if options.host.is_none()
                && project_toml
                    .as_ref()
                    .and_then(|p| p.remote.host.as_ref())
                    .is_none()
                && user.remote.host.is_none()
            {
                find_fallback_remote(&cwd)?
            } else {
                None
            };
            let config = merge_project_config(
                user,
                project_toml.as_ref(),
                fallback_remote.as_ref(),
                options.host.as_deref(),
            )
            .with_context(|| {
                if project_toml.is_some() {
                    format!("invalid {}", root.join("rbuild.toml").display())
                } else {
                    format!("resolve remote configuration for {}", root.display())
                }
            })?;
            return Ok(Self { root, config });
        }

        let mut ignored_boundary: Option<PathBuf> = None;
        let mut ignored_remote: Option<UserRemoteConfig> = None;
        for ancestor in start.ancestors() {
            let path = ancestor.join("rbuild.toml");
            let Some(project_toml) = read_raw_project_config(&path)? else {
                continue;
            };
            if crate::client::sync::is_path_excluded(
                ancestor,
                &start,
                user.sync.default_ignore.as_deref(),
            )? {
                ignored_boundary = Some(ancestor.to_owned());
                if project_toml.remote.host.is_some() {
                    ignored_remote = Some(UserRemoteConfig {
                        host: project_toml.remote.host,
                        runner: project_toml.remote.runner,
                        root: None,
                    });
                }
                break;
            }
            let fallback_remote = if options.host.is_none()
                && project_toml.remote.host.is_none()
                && user.remote.host.is_none()
            {
                find_fallback_remote(&cwd)?
            } else {
                None
            };
            let config = merge_project_config(
                user,
                Some(&project_toml),
                fallback_remote.as_ref(),
                options.host.as_deref(),
            )
            .with_context(|| format!("invalid {}", path.display()))?;
            return Ok(Self {
                root: ancestor.to_owned(),
                config,
            });
        }

        let fallback_remote = if options.host.is_none() && user.remote.host.is_none() {
            match ignored_remote {
                Some(remote) => Some(remote),
                None => find_fallback_remote(&cwd)?,
            }
        } else {
            None
        };

        if options.host.is_some() || user.remote.host.is_some() || fallback_remote.is_some() {
            let root = find_adhoc_root(
                &start,
                ignored_boundary.as_deref(),
                user.sync.default_ignore.as_deref(),
            )?;
            let config = merge_project_config(
                user,
                None,
                fallback_remote.as_ref(),
                options.host.as_deref(),
            )
            .with_context(|| format!("resolve remote configuration for {}", root.display()))?;
            return Ok(Self { root, config });
        }

        bail!(
            "rbuild.toml not found from {} (add rbuild.toml, configure ~/.config/rbuild/config.toml, pass --host, or set RBUILD_HOST)",
            start.display()
        );
    }
}

fn find_fallback_remote(cwd: &Path) -> Result<Option<UserRemoteConfig>> {
    for ancestor in cwd.ancestors() {
        let path = ancestor.join("rbuild.toml");
        let Some(project_toml) = read_raw_project_config(&path)? else {
            continue;
        };
        if project_toml.remote.host.is_some() {
            return Ok(Some(UserRemoteConfig {
                host: project_toml.remote.host,
                runner: project_toml.remote.runner,
                root: None,
            }));
        }
    }
    Ok(None)
}

fn read_raw_project_config(path: &Path) -> Result<Option<RawProjectConfig>> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let config: RawProjectConfig =
        toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(config))
}

fn merge_project_config(
    user: &UserConfig,
    project: Option<&RawProjectConfig>,
    fallback_remote: Option<&UserRemoteConfig>,
    host_override: Option<&str>,
) -> Result<ProjectConfig> {
    let host = host_override
        .map(str::to_owned)
        .or_else(|| project.and_then(|p| p.remote.host.clone()))
        .or_else(|| user.remote.host.clone())
        .or_else(|| fallback_remote.and_then(|r| r.host.clone()))
        .context(
            "no remote host configured (add rbuild.toml, set remote.host in ~/.config/rbuild/config.toml, pass --host, or set RBUILD_HOST)",
        )?;
    let used_fallback_host = host_override.is_none()
        && project.and_then(|p| p.remote.host.as_ref()).is_none()
        && user.remote.host.is_none()
        && fallback_remote.and_then(|r| r.host.as_ref()).is_some();
    let runner = if used_fallback_host {
        project
            .and_then(|p| p.remote.runner.clone())
            .or_else(|| fallback_remote.and_then(|r| r.runner.clone()))
            .or_else(|| user.remote.runner.clone())
    } else {
        project
            .and_then(|p| p.remote.runner.clone())
            .or_else(|| user.remote.runner.clone())
            .or_else(|| fallback_remote.and_then(|r| r.runner.clone()))
    }
    .unwrap_or_else(default_runner);
    let root = project
        .and_then(|p| p.remote.root.clone())
        .or_else(|| user.remote.root.clone());

    let mut env = user.env.clone();
    if let Some(project) = project {
        env.forward.extend(project.env.forward.iter().cloned());
        env.paths.extend(project.env.paths.iter().cloned());
        env.set.extend(project.env.set.clone());
    }

    let config = ProjectConfig {
        remote: RemoteConfig { host, runner, root },
        env,
    };
    config.validate()?;
    Ok(config)
}

fn find_adhoc_root(
    start: &Path,
    stop_before: Option<&Path>,
    user_default_ignore: Option<&[String]>,
) -> Result<PathBuf> {
    let mut ancestors = Vec::new();
    for dir in start.ancestors() {
        if stop_before.is_some_and(|boundary| dir == boundary) {
            break;
        }
        if dir != start && crate::client::sync::is_path_excluded(dir, start, user_default_ignore)? {
            break;
        }
        if dir.join(".git").exists() {
            return Ok(dir.to_owned());
        }
        ancestors.push(dir);
    }
    if let Some(&workspace_root) = ancestors.iter().find(|dir| {
        dir.join("pnpm-workspace.yaml").is_file() || has_cargo_workspace(&dir.join("Cargo.toml"))
    }) {
        return Ok(workspace_root.to_owned());
    }
    if let Some(&pkg_root) = ancestors
        .iter()
        .find(|dir| dir.join("Cargo.toml").is_file() || dir.join("package.json").is_file())
    {
        return Ok(pkg_root.to_owned());
    }
    Ok(start.to_owned())
}

fn has_cargo_workspace(path: &Path) -> bool {
    fs::read_to_string(path)
        .ok()
        .and_then(|contents| contents.parse::<toml::Value>().ok())
        .is_some_and(|value| value.get("workspace").is_some())
}

fn validate_host(host: &str) -> Result<()> {
    ensure!(
        !host.is_empty()
            && !host.starts_with('-')
            && !host.contains(char::is_whitespace)
            && !host.contains('\0'),
        "remote.host must be an SSH destination"
    );
    Ok(())
}

fn validate_runner(runner: &str) -> Result<()> {
    ensure!(
        !runner.is_empty() && !runner.contains('\0'),
        "remote.runner must be nonempty"
    );
    Ok(())
}

fn validate_remote_root(root: &str) -> Result<()> {
    ensure!(
        !root.contains('\0'),
        "remote settings cannot contain NUL bytes"
    );
    let path = Path::new(root);
    ensure!(
        path.is_absolute() || root.starts_with("~/"),
        "remote.root must be absolute or start with ~/"
    );
    if path.is_absolute() {
        ensure!(
            lexical_absolute(path) != Path::new("/"),
            "remote.root must be a workspace directory below /"
        );
    }
    Ok(())
}

fn validate_environment(env: &Environment) -> Result<()> {
    for name in env.forward.iter().chain(&env.paths).chain(env.set.keys()) {
        ensure!(
            !name.is_empty() && !name.contains(['=', '\0']),
            "invalid environment variable name {name:?}"
        );
    }
    for (name, value) in &env.set {
        ensure!(
            !value.contains('\0'),
            "environment variable {name:?} contains a NUL byte"
        );
    }
    Ok(())
}

impl ProjectConfig {
    fn validate(&self) -> Result<()> {
        validate_host(&self.remote.host)?;
        validate_runner(&self.remote.runner)?;
        if let Some(root) = &self.remote.root {
            validate_remote_root(root)?;
        }
        validate_environment(&self.env)?;
        Ok(())
    }
}

pub fn prepare_invocation(
    project: &Project,
    cwd: &Path,
    argv: &[String],
    local_env: &BTreeMap<String, String>,
    terminal: TerminalState,
) -> Result<RunRequest> {
    ensure!(!argv.is_empty(), "no command supplied");
    let cwd = fs::canonicalize(cwd)
        .with_context(|| format!("resolve working directory {}", cwd.display()))?;
    let root = project
        .config
        .remote
        .root
        .as_ref()
        .context("remote workspace has not been prepared")?;
    let remote_root = Path::new(root);
    ensure!(
        remote_root.is_absolute(),
        "remote workspace must be resolved before preparing a command"
    );
    let cwd_within_project = cwd.strip_prefix(&project.root).ok();
    let remote_cwd = match cwd_within_project {
        Some(relative_cwd) => path_string(&join_path(remote_root, relative_cwd))?,
        None => path_string(remote_root)?,
    };
    let relative_base = cwd_within_project.is_none().then_some(cwd.as_path());
    let definition = definitions::find(argv);
    let defaults = definition.map(|definition| &definition.env);
    let settings = &project.config.env;

    let env_relative_base = relative_base.map(|base| {
        if definition.is_some_and(|definition| definition.cargo.is_some()) {
            crate::tools::cargo::effective_local_cwd(base, argv)
        } else {
            base.to_path_buf()
        }
    });

    let mut env = defaults.map(|env| env.set.clone()).unwrap_or_default();
    let forward: BTreeSet<_> = defaults
        .into_iter()
        .flat_map(|env| &env.forward)
        .chain(&settings.forward)
        .collect();
    let paths: BTreeSet<_> = defaults
        .into_iter()
        .flat_map(|env| &env.paths)
        .chain(&settings.paths)
        .collect();
    for name in forward {
        if let Some(value) = local_env.get(name) {
            let value = if paths.contains(name) {
                map_value_from(
                    value,
                    env_relative_base.as_deref(),
                    &project.root,
                    remote_root,
                )?
            } else {
                value.clone()
            };
            env.insert(name.clone(), value);
        }
    }
    env.extend(settings.set.clone());
    env.insert("PWD".to_owned(), remote_cwd.clone());

    let mut argv = argv.to_owned();
    if let Some(definition) = definition {
        if definition.pnpm.is_some() {
            crate::tools::pnpm::map_args(
                &mut argv,
                &definition.path_args,
                &project.root,
                remote_root,
                relative_base,
            )?;
        } else {
            map_args(
                &mut argv,
                &definition.path_args,
                &project.root,
                remote_root,
                relative_base,
            )?;
        }
    }
    Ok(RunRequest {
        root: root.clone(),
        cache_root: None,
        client_target: Some(env!("RBUILD_TARGET").to_owned()),
        cwd: remote_cwd,
        argv,
        env,
        terminal,
        cargo_run: None,
    })
}

fn map_args(
    argv: &mut [String],
    options: &[String],
    local: &Path,
    remote: &Path,
    relative_base: Option<&Path>,
) -> Result<()> {
    let mut effective_base = relative_base.map(Path::to_path_buf);
    let mut args = argv[1..].iter_mut();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if let Some((name, value)) = arg.split_once('=')
            && options.iter().any(|option| option == name)
        {
            let mapped = map_option_value(
                name,
                value,
                relative_base,
                &mut effective_base,
                local,
                remote,
            )?;
            *arg = format!("{name}={mapped}");
        } else if (arg.starts_with("-C") || arg.starts_with("-m"))
            && arg.len() > 2
            && options.iter().any(|option| option == &arg[..2])
        {
            let name = &arg[..2];
            let value = &arg[2..];
            let mapped = map_option_value(
                name,
                value,
                relative_base,
                &mut effective_base,
                local,
                remote,
            )?;
            *arg = format!("{name}{mapped}");
        } else if options.contains(arg)
            && let Some(value) = args.next()
        {
            if value == "--" {
                break;
            }
            *value = map_option_value(
                arg,
                value,
                relative_base,
                &mut effective_base,
                local,
                remote,
            )?;
        }
    }
    Ok(())
}

fn map_option_value(
    name: &str,
    value: &str,
    relative_base: Option<&Path>,
    effective_base: &mut Option<PathBuf>,
    local: &Path,
    remote: &Path,
) -> Result<String> {
    let base = if name == "-C" {
        relative_base
    } else {
        effective_base.as_deref()
    };
    let mapped = map_value_from(value, base, local, remote)?;
    if name == "-C"
        && let Some(origin) = relative_base
    {
        *effective_base = Some(origin.join(value));
    }
    Ok(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "\
        [remote]\n\
        host = 'ubuntu-dev'\n\
        runner = '/opt/rbuild'\n\
        root = '/srv/work/project'\n\
        [env]\n\
        forward = ['BUILD_LABEL', 'LOCAL_PATH', 'RUSTFLAGS', 'MISSING']\n\
        paths = ['LOCAL_PATH']\n\
        [env.set]\n\
        RUSTFLAGS = 'explicit'\n\
        PWD = '/ignored'\n\
        ";

    #[test]
    fn only_the_host_is_required_and_explicit_empty_paths_are_rejected() {
        let config: ProjectConfig = toml::from_str("[remote]\nhost='test-host'\n").unwrap();
        config.validate().unwrap();
        assert_eq!(config.remote.runner, "~/.local/bin/rbuild");
        assert!(config.remote.root.is_none());
        for field in ["runner=''", "root=''", "root='relative'", "root='/a/..'"] {
            let config: ProjectConfig =
                toml::from_str(&format!("[remote]\nhost='test-host'\n{field}\n")).unwrap();
            assert!(config.validate().is_err(), "{field}");
        }
        let config: ProjectConfig =
            toml::from_str("[remote]\nhost='test-host'\nroot='~/builds'\nrunner='rbuild'\n")
                .unwrap();
        config.validate().unwrap();
    }

    #[test]
    fn project_discovery_rejects_project_command_definitions() {
        let temp = tempfile::tempdir().unwrap();
        for invalid in ["\n[commands]\n", "\ncollect = ['artifact']\n"] {
            fs::write(
                temp.path().join("rbuild.toml"),
                format!("{invalid}\n{CONFIG}"),
            )
            .unwrap();
            assert!(Project::discover(temp.path()).is_err());
        }
    }

    #[test]
    fn prepares_exact_arguments_and_merges_forwarded_environment() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("crate");
        fs::create_dir(&nested).unwrap();
        fs::write(temp.path().join("rbuild.toml"), CONFIG).unwrap();
        let project = Project::discover(&nested).unwrap();
        let manifest = project.root.join("crate/Cargo.toml").display().to_string();
        let target = project.root.join("target custom").display().to_string();
        let unmapped = project.root.join("../elsewhere").display().to_string();
        let argv = vec![
            "cargo".to_owned(),
            "-C".to_owned(),
            nested.display().to_string(),
            "build".to_owned(),
            "--manifest-path".to_owned(),
            manifest.clone(),
            format!("--target-dir={target}"),
            "--config".to_owned(),
            unmapped.clone(),
            "--".to_owned(),
            format!("--manifest-path={manifest}"),
        ];
        let local_env = BTreeMap::from([
            ("RUSTFLAGS".to_owned(), "local".to_owned()),
            ("CARGO_ENCODED_RUSTFLAGS".to_owned(), "a\u{1f}b".to_owned()),
            ("CARGO_TARGET_DIR".to_owned(), target.clone()),
            (
                "CARGO_BUILD_TARGET".to_owned(),
                "x86_64-unknown-linux-gnu".to_owned(),
            ),
            ("BUILD_LABEL".to_owned(), String::new()),
            ("LOCAL_PATH".to_owned(), manifest),
            ("HOME".to_owned(), "/local/home".to_owned()),
        ]);
        let request = prepare_invocation(
            &project,
            &nested,
            &argv,
            &local_env,
            TerminalState::default(),
        )
        .unwrap();
        let mut expected = argv;
        expected[2] = "/srv/work/project/crate".to_owned();
        expected[5] = "/srv/work/project/crate/Cargo.toml".to_owned();
        expected[6] = "--target-dir=/srv/work/project/target custom".to_owned();
        assert_eq!(request.argv, expected);
        assert_eq!(
            request.client_target.as_deref(),
            Some(env!("RBUILD_TARGET"))
        );
        assert_eq!(
            request.env["CARGO_BUILD_TARGET"],
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(request.cwd, "/srv/work/project/crate");
        assert_eq!(request.env["PWD"], request.cwd);
        assert_eq!(request.env["RUSTFLAGS"], "explicit");
        assert_eq!(request.env["CARGO_ENCODED_RUSTFLAGS"], "a\u{1f}b");
        assert_eq!(
            request.env["CARGO_TARGET_DIR"],
            "/srv/work/project/target custom"
        );
        assert_eq!(request.env["BUILD_LABEL"], "");
        assert_eq!(request.env["LOCAL_PATH"], expected[5]);
        assert!(!request.env.contains_key("HOME"));
        assert!(!request.env.contains_key("MISSING"));
    }

    #[test]
    fn cargo_forwards_net_logging_and_color_vars_by_default() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("rbuild.toml"), CONFIG).unwrap();
        let project = Project::discover(temp.path()).unwrap();
        let argv = vec!["cargo".to_owned(), "build".to_owned()];
        let local_env = BTreeMap::from([
            ("CARGO_NET_GIT_FETCH_WITH_CLI".to_owned(), "true".to_owned()),
            ("CARGO_NET_OFFLINE".to_owned(), "true".to_owned()),
            ("RUST_BACKTRACE".to_owned(), "full".to_owned()),
            ("RUST_LOG".to_owned(), "debug".to_owned()),
            ("CARGO_TERM_COLOR".to_owned(), "always".to_owned()),
        ]);
        let request = prepare_invocation(
            &project,
            temp.path(),
            &argv,
            &local_env,
            TerminalState::default(),
        )
        .unwrap();
        assert_eq!(request.env["CARGO_NET_GIT_FETCH_WITH_CLI"], "true");
        assert_eq!(request.env["CARGO_NET_OFFLINE"], "true");
        assert_eq!(request.env["RUST_BACKTRACE"], "full");
        assert_eq!(request.env["RUST_LOG"], "debug");
        assert_eq!(request.env["CARGO_TERM_COLOR"], "always");
    }

    #[test]
    fn resolves_user_config_explicit_root_and_nested_ignored_checkouts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let parent = root.join("icepack");
        let nested = parent.join("target/daemon-src/cospace");
        let nested_sub = nested.join("crates/cli");
        fs::create_dir_all(&nested_sub).unwrap();
        fs::create_dir(nested.join(".git")).unwrap();
        fs::write(
            parent.join("rbuild.toml"),
            "[remote]\nhost = 'parent-host'\n",
        )
        .unwrap();
        fs::write(parent.join(".rbuildignore"), ".git\ntarget/\n").unwrap();

        let user: UserConfig = toml::from_str(
            "[remote]\nhost = 'user-host'\nrunner = '/opt/rbuild'\n[sync]\ndefault_ignore = ['.git', 'target/']\n[local]\nhosts = ['ubuntu-dev']\n",
        )
        .unwrap();
        user.validate().unwrap();

        // Explicit `--root .` inside nested checkout stays at `nested` and does not walk up.
        let explicit = Project::resolve(
            &nested,
            &DiscoverOptions {
                host: Some("cli-host".to_owned()),
                root: Some(PathBuf::from(".")),
            },
            &user,
        )
        .unwrap();
        assert_eq!(explicit.root, nested);
        assert_eq!(explicit.config.remote.host, "cli-host");
        assert_eq!(explicit.config.remote.runner, "/opt/rbuild");

        // Without `--root`, nested checkout inside ancestor's ignored `target/` detaches from
        // `icepack/rbuild.toml` and selects `cospace/.git` as its ad-hoc root.
        let nested_auto =
            Project::resolve(&nested_sub, &DiscoverOptions::default(), &user).unwrap();
        assert_eq!(nested_auto.root, nested);
        assert_eq!(nested_auto.config.remote.host, "user-host");

        // Normal non-ignored subdirectory inside `icepack` still uses `icepack/rbuild.toml`.
        let normal_sub = parent.join("crates/core");
        fs::create_dir_all(&normal_sub).unwrap();
        let normal = Project::resolve(&normal_sub, &DiscoverOptions::default(), &user).unwrap();
        assert_eq!(normal.root, parent);
        assert_eq!(normal.config.remote.host, "parent-host");
        assert_eq!(normal.config.remote.runner, "/opt/rbuild");
    }

    #[test]
    fn resolves_manifest_path_target_and_remaps_relative_args_when_cwd_is_outside_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let parent = root.join("icepack");
        let nested = parent.join("target/daemon-src/cospace");
        let member = nested.join("crates/cli");
        fs::create_dir_all(&member).unwrap();
        // No `.git` in `nested` (e.g. tarball extraction), only a Cargo workspace.
        fs::write(
            nested.join("Cargo.toml"),
            "[workspace]\nmembers = ['crates/*']\n",
        )
        .unwrap();
        fs::write(member.join("Cargo.toml"), "[package]\nname = 'cli'\n").unwrap();
        // Parent has `rbuild.toml` (with explicit `remote.root`) and NO `.rbuildignore`
        // (relying on default ignores that exclude `target/`).
        fs::write(
            parent.join("rbuild.toml"),
            "[remote]\nhost = 'parent-host'\nrunner = '/opt/rbuild'\nroot = '/srv/icepack'\n",
        )
        .unwrap();

        // Resolving from `cwd = icepack` with `target_dir = nested/crates/cli` and NO user config:
        // detaches via default `target/` ignore, picks `nested` (workspace root), and inherits
        // only `host` + `runner` from `parent/rbuild.toml` (never `parent`'s `remote.root`).
        let mut resolved = Project::resolve_with_target(
            &parent,
            Some(&member),
            &DiscoverOptions::default(),
            &UserConfig::default(),
        )
        .unwrap();
        assert_eq!(resolved.root, nested);
        assert_eq!(resolved.config.remote.host, "parent-host");
        assert_eq!(resolved.config.remote.runner, "/opt/rbuild");
        assert!(resolved.config.remote.root.is_none());

        // Explicit `--root target/daemon-src/cospace` from `cwd = icepack` is allowed when
        // the command target is inside `--root`, and rejected when outside `--root`.
        let explicit = Project::resolve_with_target(
            &parent,
            Some(&member),
            &DiscoverOptions {
                host: None,
                root: Some(PathBuf::from("target/daemon-src/cospace")),
            },
            &UserConfig::default(),
        )
        .unwrap();
        assert_eq!(explicit.root, nested);
        assert_eq!(explicit.config.remote.host, "parent-host");

        let wrong_root = Project::resolve_with_target(
            &parent,
            Some(&parent),
            &DiscoverOptions {
                host: None,
                root: Some(PathBuf::from("target/daemon-src/cospace")),
            },
            &UserConfig::default(),
        );
        assert!(wrong_root.is_err());

        // `prepare_invocation` when `cwd` (`icepack`) is outside `project.root` (`nested`):
        // `remote_cwd` defaults to `remote_root` and relative Cargo path args/env remap cleanly.
        resolved.config.remote.root = Some("/srv/remote/run-1".to_owned());
        let argv = vec![
            "cargo".to_owned(),
            "build".to_owned(),
            "--manifest-path".to_owned(),
            "target/daemon-src/cospace/crates/cli/Cargo.toml".to_owned(),
            "--target-dir=target/daemon-src/cospace/custom-out".to_owned(),
        ];
        let local_env = BTreeMap::from([(
            "CARGO_TARGET_DIR".to_owned(),
            "target/daemon-src/cospace/env-out".to_owned(),
        )]);
        let request = prepare_invocation(
            &resolved,
            &parent,
            &argv,
            &local_env,
            TerminalState::default(),
        )
        .unwrap();
        assert_eq!(request.cwd, "/srv/remote/run-1");
        assert_eq!(request.env["PWD"], "/srv/remote/run-1");
        assert_eq!(
            request.argv,
            vec![
                "cargo",
                "build",
                "--manifest-path",
                "/srv/remote/run-1/crates/cli/Cargo.toml",
                "--target-dir=/srv/remote/run-1/custom-out",
            ]
        );
        assert_eq!(request.env["CARGO_TARGET_DIR"], "/srv/remote/run-1/env-out");

        // `-C target/daemon-src/cospace` updates the base for subsequent relative `--manifest-path`.
        let chdir_argv = vec![
            "cargo".to_owned(),
            "-C".to_owned(),
            "target/daemon-src/cospace".to_owned(),
            "build".to_owned(),
            "--manifest-path".to_owned(),
            "crates/cli/Cargo.toml".to_owned(),
        ];
        let chdir_request = prepare_invocation(
            &resolved,
            &parent,
            &chdir_argv,
            &BTreeMap::new(),
            TerminalState::default(),
        )
        .unwrap();
        assert_eq!(
            chdir_request.argv,
            vec![
                "cargo",
                "-C",
                "/srv/remote/run-1",
                "build",
                "--manifest-path",
                "/srv/remote/run-1/crates/cli/Cargo.toml",
            ]
        );

        // Relative `--target-dir` pointing outside `project.root` becomes an absolute local path
        // (so the worker rejects it instead of silently targeting `<nested>/target/outside`).
        let outside_argv = vec![
            "cargo".to_owned(),
            "build".to_owned(),
            "--manifest-path".to_owned(),
            "target/daemon-src/cospace/Cargo.toml".to_owned(),
            "--target-dir".to_owned(),
            "target/outside".to_owned(),
        ];
        let outside_request = prepare_invocation(
            &resolved,
            &parent,
            &outside_argv,
            &BTreeMap::new(),
            TerminalState::default(),
        )
        .unwrap();
        assert_eq!(
            outside_request.argv[5],
            path_string(&parent.join("target/outside")).unwrap()
        );

        // `--manifest-path=`, `-m`, and `-m<path>` forms all remap cleanly when `cwd` is outside root.
        for (argv, expected) in [
            (
                vec![
                    "cargo".to_owned(),
                    "build".to_owned(),
                    "--manifest-path=target/daemon-src/cospace/Cargo.toml".to_owned(),
                ],
                vec![
                    "cargo",
                    "build",
                    "--manifest-path=/srv/remote/run-1/Cargo.toml",
                ],
            ),
            (
                vec![
                    "cargo".to_owned(),
                    "build".to_owned(),
                    "-m".to_owned(),
                    "target/daemon-src/cospace/crates/cli/Cargo.toml".to_owned(),
                ],
                vec![
                    "cargo",
                    "build",
                    "-m",
                    "/srv/remote/run-1/crates/cli/Cargo.toml",
                ],
            ),
            (
                vec![
                    "cargo".to_owned(),
                    "build".to_owned(),
                    "-mtarget/daemon-src/cospace/Cargo.toml".to_owned(),
                ],
                vec!["cargo", "build", "-m/srv/remote/run-1/Cargo.toml"],
            ),
        ] {
            let req = prepare_invocation(
                &resolved,
                &parent,
                &argv,
                &BTreeMap::new(),
                TerminalState::default(),
            )
            .unwrap();
            assert_eq!(req.argv, expected);
        }

        // `--root` WITHOUT a command target rejects `cwd` outside `--root`.
        let cwd_outside_root = Project::resolve(
            &parent,
            &DiscoverOptions {
                host: None,
                root: Some(PathBuf::from("target/daemon-src/cospace")),
            },
            &UserConfig::default(),
        );
        assert!(
            cwd_outside_root
                .unwrap_err()
                .to_string()
                .contains("working directory"),
            "expected working directory outside --root error"
        );

        // `default_ignore = []` disables default `target/` detachment when no `.rbuildignore` exists.
        let no_default_ignore = UserConfig {
            sync: SyncConfig {
                default_ignore: Some(Vec::new()),
            },
            ..UserConfig::default()
        };
        let attached = Project::resolve_with_target(
            &parent,
            Some(&member),
            &DiscoverOptions::default(),
            &no_default_ignore,
        )
        .unwrap();
        assert_eq!(attached.root, parent);

        // Detached checkout with its own `rbuild.toml` omitting `host` inherits parent `host`
        // AND pairs parent `runner` over an unrelated `user.remote.runner` consistently in both
        // auto-discovery and `--root`.
        fs::write(nested.join("rbuild.toml"), "[env]\nforward = ['CUSTOM']\n").unwrap();
        let runner_only_user = UserConfig {
            remote: UserRemoteConfig {
                host: None,
                runner: Some("/unrelated/user/rbuild".to_owned()),
                root: None,
            },
            ..UserConfig::default()
        };
        for opts in [
            DiscoverOptions::default(),
            DiscoverOptions {
                host: None,
                root: Some(PathBuf::from("target/daemon-src/cospace")),
            },
        ] {
            let proj =
                Project::resolve_with_target(&parent, Some(&member), &opts, &runner_only_user)
                    .unwrap();
            assert_eq!(proj.root, nested);
            assert_eq!(proj.config.remote.host, "parent-host");
            assert_eq!(proj.config.remote.runner, "/opt/rbuild");
            assert_eq!(proj.config.env.forward, vec!["CUSTOM"]);
        }
    }
}
