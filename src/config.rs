use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::definitions::{self, Environment};
use crate::paths::{join_path, lexical_absolute, map_value, path_string};
use crate::protocol::{RunRequest, TerminalState};

#[derive(Debug)]
pub struct Project {
    pub root: PathBuf,
    pub config: ProjectConfig,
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
pub struct RemoteConfig {
    pub host: String,
    #[serde(default = "default_runner")]
    pub runner: String,
    pub root: Option<String>,
}

fn default_runner() -> String {
    "~/.local/bin/rbuild".to_owned()
}

impl Project {
    pub fn discover(start: &Path) -> Result<Self> {
        let start = fs::canonicalize(start)
            .with_context(|| format!("resolve working directory {}", start.display()))?;
        for root in start.ancestors() {
            let path = root.join("rbuild.toml");
            let contents = match fs::read_to_string(&path) {
                Ok(contents) => contents,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", path.display()));
                }
            };
            let config: ProjectConfig =
                toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))?;
            config
                .validate()
                .with_context(|| format!("invalid {}", path.display()))?;
            return Ok(Self {
                root: root.to_owned(),
                config,
            });
        }
        bail!("rbuild.toml not found from {}", start.display());
    }
}

impl ProjectConfig {
    fn validate(&self) -> Result<()> {
        let host = &self.remote.host;
        ensure!(
            !host.is_empty() && !host.starts_with('-') && !host.contains(char::is_whitespace),
            "remote.host must be an SSH destination"
        );
        ensure!(
            !self.remote.runner.is_empty(),
            "remote.runner must be nonempty"
        );
        if let Some(root) = &self.remote.root {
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
        }
        for value in [&self.remote.host, &self.remote.runner]
            .into_iter()
            .chain(self.remote.root.iter())
        {
            ensure!(
                !value.contains('\0'),
                "remote settings cannot contain NUL bytes"
            );
        }
        for name in self
            .env
            .forward
            .iter()
            .chain(&self.env.paths)
            .chain(self.env.set.keys())
        {
            ensure!(
                !name.is_empty() && !name.contains(['=', '\0']),
                "invalid environment variable name {name:?}"
            );
        }
        for (name, value) in &self.env.set {
            ensure!(
                !value.contains('\0'),
                "environment variable {name:?} contains a NUL byte"
            );
        }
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
    let relative_cwd = cwd.strip_prefix(&project.root).with_context(|| {
        format!(
            "working directory {} is outside project {}",
            cwd.display(),
            project.root.display()
        )
    })?;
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
    let remote_cwd = path_string(&join_path(remote_root, relative_cwd))?;
    let definition = definitions::find(argv);
    let defaults = definition.map(|definition| &definition.env);
    let settings = &project.config.env;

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
                map_value(value, &project.root, remote_root)?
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
            crate::pnpm::map_args(&mut argv, &definition.path_args, &project.root, remote_root)?;
        } else {
            map_args(&mut argv, &definition.path_args, &project.root, remote_root)?;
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

fn map_args(argv: &mut [String], options: &[String], local: &Path, remote: &Path) -> Result<()> {
    let mut args = argv[1..].iter_mut();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if let Some((name, value)) = arg.split_once('=') {
            if options.iter().any(|option| option == name) {
                *arg = format!("{name}={}", map_value(value, local, remote)?);
            }
        } else if (arg.starts_with("-C") || arg.starts_with("-m"))
            && arg.len() > 2
            && options.iter().any(|option| option == &arg[..2])
        {
            *arg = format!("{}{}", &arg[..2], map_value(&arg[2..], local, remote)?);
        } else if options.contains(arg)
            && let Some(value) = args.next()
        {
            if value == "--" {
                break;
            }
            *value = map_value(value, local, remote)?;
        }
    }
    Ok(())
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
}
