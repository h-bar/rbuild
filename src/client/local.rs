//! Direct local command execution and local launch of remotely built `cargo run` binaries.
use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use super::LocalReason;
use crate::config::Project;
use crate::paths::join_path;
use crate::protocol::RunArtifact;
use crate::tools::cargo::CargoRunInvocation;
use crate::tools::definitions;

pub(super) fn run_local(argv: &[String], reason: LocalReason) -> Result<i32> {
    let (program, args) = argv.split_first().context("no command supplied")?;
    let notice = match reason {
        LocalReason::Explicit => None,
        LocalReason::UnsupportedCommand => {
            let label = definitions::command_label(argv);
            Some(format!(
                "rbuild: unsupported command {label:?}; running locally (pass --remote to run remotely)"
            ))
        }
        LocalReason::CiEnvironment => Some(
            "rbuild: CI environment detected; running locally (pass --remote or set RBUILD_LOCAL=0 to run remotely)"
                .to_owned(),
        ),
        LocalReason::SelfHost(host) => Some(format!(
            "rbuild: remote host {host:?} is this machine; running locally (pass --remote to force SSH)"
        )),
    };
    if let Some(notice) = notice {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "{notice}");
        let _ = stderr.flush();
    }
    let error = Command::new(program).args(args).exec();
    Err(error).with_context(|| format!("execute local command {program:?}"))
}

pub(super) fn run_local_cargo_artifact(
    project: &Project,
    cwd: &Path,
    run: &CargoRunInvocation,
    artifact: &RunArtifact,
) -> Result<i32> {
    let executable = join_path(&project.root, Path::new(&artifact.executable));
    let manifest_dir = join_path(&project.root, Path::new(&artifact.manifest_dir));
    let mut command = Command::new(&executable);
    command
        .args(&run.app_args)
        .env("CARGO_MANIFEST_DIR", &manifest_dir);
    if let Some(dir) = &run.chdir {
        command.current_dir(cwd.join(dir));
    }
    if let Some((var_name, value)) = local_library_path(&project.root, &artifact.library_dirs) {
        command.env(var_name, value);
    }
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    let error = command.exec();
    Err(error).with_context(|| format!("execute collected binary {}", executable.display()))
}

fn local_library_path(
    project_root: &Path,
    library_dirs: &[String],
) -> Option<(&'static str, OsString)> {
    if library_dirs.is_empty() {
        return None;
    }
    #[cfg(target_os = "macos")]
    let var_name = "DYLD_FALLBACK_LIBRARY_PATH";
    #[cfg(not(target_os = "macos"))]
    let var_name = "LD_LIBRARY_PATH";

    let mut paths: Vec<PathBuf> = library_dirs
        .iter()
        .map(|dir| join_path(project_root, Path::new(dir)))
        .collect();
    if let Some(existing) = env::var_os(var_name) {
        paths.extend(env::split_paths(&existing));
    } else {
        #[cfg(target_os = "macos")]
        {
            if let Some(home) = env::var_os("HOME") {
                paths.push(PathBuf::from(home).join("lib"));
            }
            paths.push(PathBuf::from("/usr/local/lib"));
            paths.push(PathBuf::from("/usr/lib"));
        }
    }
    env::join_paths(paths).ok().map(|joined| (var_name, joined))
}
