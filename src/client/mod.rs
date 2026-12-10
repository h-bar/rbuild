//! Client-side command routing, remote build orchestration, and local fallback.
mod local;
mod session;
pub mod sync;
pub(crate) mod update;

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};

use crate::config::{DiscoverOptions, Project, UserConfig, prepare_invocation};
use crate::protocol::{CargoMessageFormat, TerminalSize, WorkerRequest, WorkerResponse};
use crate::tools::{cargo, definitions, pnpm};

use local::{run_local, run_local_cargo_artifact};
use session::{WorkerConnection, prepare_worker, run_command, terminal_size, terminal_state};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    #[default]
    Auto,
    Local,
    Remote,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClientOptions {
    pub mode: ExecutionMode,
    pub host: Option<String>,
    pub root: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LocalReason {
    Explicit,
    UnsupportedCommand,
    CiEnvironment,
    SelfHost(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedExecution {
    Local(LocalReason),
    Remote { check_self_host: bool },
}

pub fn run(argv: Vec<String>, options: ClientOptions) -> Result<i32> {
    ensure!(!argv.is_empty(), "no command supplied");
    let rbuild_local = env::var_os("RBUILD_LOCAL");
    let ci = env::var_os("CI");
    let github_actions = env::var_os("GITHUB_ACTIONS");
    let check_self_host = match resolve_execution(
        options.mode,
        rbuild_local.as_deref(),
        ci.as_deref(),
        github_actions.as_deref(),
        &argv,
    )? {
        ResolvedExecution::Local(reason) => {
            return run_local(&argv, reason);
        }
        ResolvedExecution::Remote { check_self_host } => check_self_host,
    };

    let cwd = env::current_dir().context("read current directory")?;
    let user_config = UserConfig::load()?;
    let discover_options = DiscoverOptions {
        host: options.host.or_else(|| non_empty_env_string("RBUILD_HOST")),
        root: options.root.or_else(|| non_empty_env_path("RBUILD_ROOT")),
    };
    let cargo_run = cargo::parse_cargo_run(&argv).filter(|run| !run.no_exec);
    let remote_argv = cargo_run
        .as_ref()
        .map(|run| run.build_argv.clone())
        .unwrap_or_else(|| argv.clone());
    let command_target_dir = match cargo::invocation_target_dir(&cwd, &remote_argv)? {
        Some(dir) => Some(dir),
        None => pnpm::invocation_target_dir(&cwd, &remote_argv)?,
    };
    let mut project = Project::resolve_with_target(
        &cwd,
        command_target_dir.as_deref(),
        &discover_options,
        &user_config,
    )?;
    if check_self_host
        && is_local_host(
            &project.config.remote.host,
            &user_config.local.hosts,
            local_hostname().as_deref(),
        )
    {
        return run_local(
            &argv,
            LocalReason::SelfHost(project.config.remote.host.clone()),
        );
    }

    let environment: BTreeMap<String, String> = env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let ignore = sync::effective_ignore(&project.root, user_config.sync.default_ignore.as_deref())?;
    let local_excludes = sync::excluded_paths(&project.root, ignore.as_deref())?;

    if definitions::is_cargo_build_or_run(&argv) && !cargo::is_no_op_invocation(&remote_argv) {
        let include_tests = remote_argv
            .iter()
            .skip(1)
            .take_while(|arg| *arg != "--")
            .any(|arg| matches!(arg.as_str(), "--tests" | "--all-targets"));
        let files = cargo::find_compile_time_manifest_dir_uses(
            &project.root,
            &local_excludes,
            include_tests,
        );
        warn_compile_time_manifest_dir(&files);
    }

    let mut terminal = terminal_state(environment.get("TERM").cloned());
    if let Some(run) = &cargo_run {
        // Reserve stdin for the compiled binary that will run locally after compilation.
        terminal.stdin_tty = false;
        if matches!(
            run.options.message_format,
            CargoMessageFormat::InjectJson | CargoMessageFormat::UserJson
        ) {
            terminal.stdout_tty = false;
        }
    }

    let mut worker = WorkerConnection::connect(&project)?;
    let (mut base, mut root, mut cache_root, remote_version, remote_target, remote_executable) =
        prepare_worker(&mut worker, &project)?;

    let auto_update = update::auto_update_enabled(env::var_os("RBUILD_AUTO_UPDATE").as_deref())?;
    if auto_update && !update::versions_match(remote_version.as_deref()) {
        let _ = worker.request(&WorkerRequest::Cleanup { base, root });
        let _ = worker.close();

        update::update_remote_worker(
            &project,
            remote_version.as_deref(),
            remote_target.as_deref(),
            remote_executable.as_deref(),
        )?;

        worker = WorkerConnection::connect(&project)?;
        let (new_base, new_root, new_cache_root, new_version, _, _) =
            prepare_worker(&mut worker, &project)?;
        ensure!(
            update::versions_match(new_version.as_deref()),
            "remote worker on {} still reports {:?} after update (expected {:?}); run 'rbuild setup' or set RBUILD_AUTO_UPDATE=0",
            project.config.remote.host,
            new_version,
            update::CLIENT_VERSION_STRING
        );
        base = new_base;
        root = new_root;
        cache_root = new_cache_root;
    }

    project.config.remote.root = Some(root.clone());
    let mut request = prepare_invocation(&project, &cwd, &remote_argv, &environment, terminal)?;
    request.cache_root = Some(cache_root);
    request.cargo_run = cargo_run.as_ref().map(|run| run.options.clone());
    sync::upload(&project, &local_excludes)?;

    let TerminalSize { rows, cols } = terminal_size();
    request.terminal.rows = rows;
    request.terminal.cols = cols;
    let terminal = request.terminal.clone();
    worker.send(&WorkerRequest::Run { request })?;
    let WorkerResponse::Finished {
        exit_code,
        files,
        run_artifact,
    } = run_command(&mut worker, &terminal, cargo_run.is_none())?
    else {
        bail!("unexpected response after remote command");
    };
    if exit_code == 0 {
        sync::download(&project, &files)?;
        ensure!(
            matches!(
                worker.request(&WorkerRequest::Cleanup { base, root })?,
                WorkerResponse::Cleaned
            ),
            "unexpected response while removing completed workspace"
        );
    }
    worker.close()?;
    if exit_code != 0 {
        return Ok(exit_code);
    }
    if let Some(run) = cargo_run {
        let artifact = run_artifact.context(
            "remote worker did not return an executable for cargo run (update the remote rbuild worker with 'rbuild setup')",
        )?;
        return run_local_cargo_artifact(&project, &cwd, &run, &artifact);
    }
    Ok(exit_code)
}

fn resolve_execution(
    mode: ExecutionMode,
    rbuild_local: Option<&OsStr>,
    ci: Option<&OsStr>,
    github_actions: Option<&OsStr>,
    argv: &[String],
) -> Result<ResolvedExecution> {
    match mode {
        ExecutionMode::Local => Ok(ResolvedExecution::Local(LocalReason::Explicit)),
        ExecutionMode::Remote => Ok(ResolvedExecution::Remote {
            check_self_host: false,
        }),
        ExecutionMode::Auto => {
            if let Some(local) = parse_local_env(rbuild_local)? {
                if local {
                    return Ok(ResolvedExecution::Local(LocalReason::Explicit));
                }
                if definitions::find(argv).is_some() {
                    return Ok(ResolvedExecution::Remote {
                        check_self_host: false,
                    });
                }
                return Ok(ResolvedExecution::Local(LocalReason::UnsupportedCommand));
            }
            if definitions::find(argv).is_none() {
                return Ok(ResolvedExecution::Local(LocalReason::UnsupportedCommand));
            }
            if is_ci_env(ci, github_actions) {
                return Ok(ResolvedExecution::Local(LocalReason::CiEnvironment));
            }
            Ok(ResolvedExecution::Remote {
                check_self_host: true,
            })
        }
    }
}

fn parse_local_env(value: Option<&OsStr>) -> Result<Option<bool>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .context("invalid RBUILD_LOCAL value (must be valid UTF-8)")?;
    match text.to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "0" | "false" | "no" | "off" => Ok(Some(false)),
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        _ => {
            bail!("invalid RBUILD_LOCAL value {text:?} (expected 1/true/yes/on or 0/false/no/off)")
        }
    }
}

fn is_ci_env(ci: Option<&OsStr>, github_actions: Option<&OsStr>) -> bool {
    [ci, github_actions].into_iter().any(|value| {
        value
            .and_then(OsStr::to_str)
            .is_some_and(|text| matches!(text.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    })
}

fn is_local_host(
    remote_host: &str,
    configured_local_hosts: &[String],
    machine_hostname: Option<&str>,
) -> bool {
    let host_part = remote_host
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(remote_host);
    if configured_local_hosts.iter().any(|entry| {
        entry.eq_ignore_ascii_case(remote_host) || entry.eq_ignore_ascii_case(host_part)
    }) {
        return true;
    }
    if let Some(local) = machine_hostname {
        let local_short = local.split('.').next().unwrap_or(local);
        if host_part.eq_ignore_ascii_case(local)
            || (!host_part.contains('.') && host_part.eq_ignore_ascii_case(local_short))
        {
            return true;
        }
    }
    false
}

fn local_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..len]).ok()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn non_empty_env_string(name: &str) -> Option<String> {
    let value = env::var_os(name)?;
    let text = value.into_string().ok()?;
    (!text.is_empty()).then_some(text)
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    let value = env::var_os(name)?;
    (!value.is_empty()).then(|| PathBuf::from(value))
}

fn warn_compile_time_manifest_dir(files: &[String]) {
    if files.is_empty() {
        return;
    }
    let summary = if files.len() <= 3 {
        files.join(", ")
    } else {
        format!("{} (and {} more)", files[..3].join(", "), files.len() - 3)
    };
    let mut stderr = io::stderr().lock();
    let _ = writeln!(
        stderr,
        "rbuild: warning: compile-time CARGO_MANIFEST_DIR macro found in {summary}; in remote builds env!(\"CARGO_MANIFEST_DIR\") bakes the remote workspace path into the binary. Prefer std::env::var(\"CARGO_MANIFEST_DIR\") at runtime or run with --local."
    );
    let _ = stderr.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_execution_mode_with_cli_precedence_over_env_ci_and_fallback() {
        let supported = ["cargo", "build"].map(str::to_owned);
        let unsupported = ["cargo", "fmt"].map(str::to_owned);

        assert_eq!(
            resolve_execution(
                ExecutionMode::Local,
                Some(OsStr::new("0")),
                None,
                None,
                &supported
            )
            .unwrap(),
            ResolvedExecution::Local(LocalReason::Explicit)
        );
        assert_eq!(
            resolve_execution(
                ExecutionMode::Remote,
                Some(OsStr::new("1")),
                Some(OsStr::new("true")),
                Some(OsStr::new("true")),
                &supported
            )
            .unwrap(),
            ResolvedExecution::Remote {
                check_self_host: false
            }
        );
        assert_eq!(
            resolve_execution(
                ExecutionMode::Remote,
                Some(OsStr::new("invalid")),
                None,
                None,
                &unsupported
            )
            .unwrap(),
            ResolvedExecution::Remote {
                check_self_host: false
            }
        );

        for truthy in ["1", "true", "TRUE", "yes", "on"] {
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    Some(OsStr::new(truthy)),
                    None,
                    None,
                    &supported
                )
                .unwrap(),
                ResolvedExecution::Local(LocalReason::Explicit),
                "expected RBUILD_LOCAL={truthy} to select local mode"
            );
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    Some(OsStr::new(truthy)),
                    None,
                    None,
                    &unsupported
                )
                .unwrap(),
                ResolvedExecution::Local(LocalReason::Explicit),
                "expected RBUILD_LOCAL={truthy} to suppress fallback notice"
            );
        }

        // Unset or empty RBUILD_LOCAL enables CI auto-local and self-host checking.
        for unset in [None, Some("")] {
            let value = unset.map(OsStr::new);
            assert_eq!(
                resolve_execution(ExecutionMode::Auto, value, None, None, &supported).unwrap(),
                ResolvedExecution::Remote {
                    check_self_host: true
                }
            );
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    value,
                    Some(OsStr::new("true")),
                    None,
                    &supported
                )
                .unwrap(),
                ResolvedExecution::Local(LocalReason::CiEnvironment)
            );
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    value,
                    None,
                    Some(OsStr::new("true")),
                    &supported
                )
                .unwrap(),
                ResolvedExecution::Local(LocalReason::CiEnvironment)
            );
            assert_eq!(
                resolve_execution(ExecutionMode::Auto, value, None, None, &unsupported).unwrap(),
                ResolvedExecution::Local(LocalReason::UnsupportedCommand)
            );
        }

        // Explicit falsy RBUILD_LOCAL overrides CI and self-host auto-local.
        for falsy in ["0", "false", "no", "off"] {
            let value = Some(OsStr::new(falsy));
            assert_eq!(
                resolve_execution(
                    ExecutionMode::Auto,
                    value,
                    Some(OsStr::new("true")),
                    Some(OsStr::new("true")),
                    &supported
                )
                .unwrap(),
                ResolvedExecution::Remote {
                    check_self_host: false
                }
            );
            assert_eq!(
                resolve_execution(ExecutionMode::Auto, value, None, None, &unsupported).unwrap(),
                ResolvedExecution::Local(LocalReason::UnsupportedCommand)
            );
        }

        assert!(
            resolve_execution(
                ExecutionMode::Auto,
                Some(OsStr::new("maybe")),
                None,
                None,
                &supported
            )
            .is_err()
        );
    }

    #[test]
    fn detects_local_host_from_user_config_or_machine_hostname() {
        let configured = vec!["my-builder".to_owned(), "dev@box".to_owned()];
        assert!(is_local_host("my-builder", &configured, None));
        assert!(is_local_host("ubuntu@my-builder", &configured, None));
        assert!(is_local_host("dev@box", &configured, None));
        assert!(is_local_host("ubuntu-dev", &[], Some("ubuntu-dev")));
        assert!(is_local_host(
            "ubuntu@ubuntu-dev",
            &[],
            Some("ubuntu-dev.lan")
        ));
        assert!(is_local_host("ubuntu-dev.lan", &[], Some("ubuntu-dev.lan")));
        assert!(!is_local_host(
            "ubuntu-dev.other.example",
            &[],
            Some("ubuntu-dev.lan")
        ));
        assert!(!is_local_host(
            "remote-host",
            &configured,
            Some("ubuntu-dev")
        ));
        assert!(!is_local_host("localhost", &[], Some("ubuntu-dev")));
    }
}
