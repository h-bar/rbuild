use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use glob::{MatchOptions, Pattern};

use super::definitions::{self, CollectionBase};
use crate::paths::{canonicalize, path_string, require_within, validate_collected_path};
use crate::protocol::RunRequest;

pub fn collect(request: &RunRequest) -> Result<Vec<String>> {
    collect_with_flatten(request, false)
}

pub fn collect_with_flatten(
    request: &RunRequest,
    flatten_cargo_default_target: bool,
) -> Result<Vec<String>> {
    collect_with_environment(
        request,
        |name| std::env::var_os(name),
        flatten_cargo_default_target,
    )
}

fn collect_with_environment(
    request: &RunRequest,
    inherited: impl Fn(&str) -> Option<OsString>,
    flatten_cargo_default_target: bool,
) -> Result<Vec<String>> {
    let Some(definition) = definitions::find(&request.argv) else {
        return Ok(Vec::new());
    };
    if let Some(pnpm) = &definition.pnpm {
        return super::pnpm::collect(request, pnpm);
    }
    if definition.cargo.is_some() && super::cargo::is_no_op_invocation(&request.argv) {
        return Ok(Vec::new());
    }
    if definition.collect.is_empty() {
        return Ok(Vec::new());
    }

    let root = canonicalize(Path::new(&request.root))?;
    let cwd = canonicalize(Path::new(&request.cwd))?;
    require_within(&cwd, &root)?;
    let environment = |name: &str| {
        request
            .env
            .get(name)
            .map(OsString::from)
            .or_else(|| inherited(name))
    };
    let cargo = definition
        .cargo
        .as_ref()
        .map(|definition| {
            super::cargo::layout(
                &root,
                &cwd,
                &request.argv,
                &environment,
                definition,
                flatten_cargo_default_target,
            )
        })
        .transpose()?;
    let mut files = BTreeSet::new();
    for rule in &definition.collect {
        let bases: &[PathBuf] = match rule.base {
            CollectionBase::Project => std::slice::from_ref(&root),
            CollectionBase::WorkingDirectory => std::slice::from_ref(&cwd),
            CollectionBase::CargoWorkspace => {
                let cargo = cargo
                    .as_ref()
                    .context("missing Cargo workspace definition")?;
                std::slice::from_ref(&cargo.workspace)
            }
            CollectionBase::CargoOutput => {
                &cargo
                    .as_ref()
                    .context("missing Cargo output definition")?
                    .outputs
            }
        };
        for base in bases {
            for pattern in &rule.patterns {
                expand_pattern(&root, base, pattern, &mut files)?;
            }
        }
    }
    Ok(files.into_iter().collect())
}

fn expand_pattern(
    root: &Path,
    base: &Path,
    pattern: &str,
    files: &mut BTreeSet<String>,
) -> Result<()> {
    ensure!(
        !pattern.is_empty()
            && Path::new(pattern)
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "collection pattern must stay within its base: {pattern}"
    );
    require_within(&canonicalize(base)?, root)?;
    let expression = format!("{}/{pattern}", Pattern::escape(&path_string(base)?));
    let mut paths = glob::glob_with(&expression, MatchOptions::new())?.peekable();
    ensure!(
        paths.peek().is_some(),
        "collection pattern {pattern:?} matched nothing in {}",
        base.display()
    );
    for path in paths {
        let path = path?;
        files.insert(validate_collected_path(root, &path)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::protocol::TerminalState;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn request(root: &Path, cwd: &Path, args: &[&str]) -> RunRequest {
        RunRequest {
            root: path_string(root).unwrap(),
            cache_root: None,
            client_target: None,
            cwd: path_string(cwd).unwrap(),
            argv: args.iter().map(ToString::to_string).collect(),
            env: BTreeMap::new(),
            terminal: TerminalState::default(),
            cargo_run: None,
        }
    }

    #[test]
    fn cargo_build_collects_whole_profile_and_workspace_lockfile() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project [rbuild]");
        let cwd = root.join("workspace/crates/api/src");
        fs::create_dir_all(&cwd).unwrap();
        write(
            &root,
            "workspace/Cargo.toml",
            "[workspace]\nmembers=['crates/*']",
        );
        write(
            &root,
            "workspace/crates/api/Cargo.toml",
            "[package]\nname='api'",
        );
        write(&root, "workspace/Cargo.lock", "lockfile");
        write(&root, "workspace/target/debug/api", "binary");
        write(&root, "workspace/target/debug/deps/lib.rlib", "library");
        write(&root, "workspace/target/release/api", "binary");
        write(&root, "workspace/target/release/extra", "another binary");

        let debug = [
            "workspace/Cargo.lock",
            "workspace/target/debug/api",
            "workspace/target/debug/deps",
        ];
        let release = [
            "workspace/Cargo.lock",
            "workspace/target/release/api",
            "workspace/target/release/extra",
        ];
        for (args, expected) in [
            (&["cargo", "build"][..], &debug),
            (&["cargo", "build", "--", "-r"][..], &debug),
            (
                &["cargo", "build", "--release", "--bin", "api"][..],
                &release,
            ),
            (&["cargo", "build", "--bin", "api", "-r"][..], &release),
        ] {
            assert_eq!(
                collect_with_environment(&request(&root, &cwd, args), |_| None, false).unwrap(),
                *expected
            );
        }
        assert_eq!(
            collect_with_environment(
                &request(
                    &root,
                    &root,
                    &["cargo", "-C", "workspace/crates/api", "build"]
                ),
                |_| None,
                false,
            )
            .unwrap(),
            debug
        );
    }

    #[test]
    fn cargo_explicit_layout_overrides_remote_env_and_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        write(&root, "workspace/Cargo.toml", "[package]\nname='api'");
        write(&root, "workspace/Cargo.lock", "lockfile");
        write(
            &root,
            ".cargo/config.toml",
            "[build]\ntarget-dir='build/configured'\ntarget='test-target'",
        );
        write(
            &root,
            "artifacts/wasm32-unknown-unknown/optimized/api.wasm",
            "binary",
        );
        write(&root, "artifacts/custom-target/optimized/api", "binary");
        let alias = temp.path().join("mirror alias");
        symlink(&root, &alias).unwrap();
        let target_dir = path_string(&alias.join("artifacts")).unwrap();
        let request = request(
            &alias,
            &alias,
            &[
                "cargo",
                "build",
                "--manifest-path=workspace/Cargo.toml",
                "--profile",
                "optimized",
                "--target",
                "wasm32-unknown-unknown",
                "--target=./custom-target.json",
                "--target-dir",
                &target_dir,
            ],
        );

        let files = collect_with_environment(
            &request,
            |name| (name == "CARGO_TARGET_DIR").then(|| "different-dir".into()),
            false,
        )
        .unwrap();
        assert_eq!(
            files,
            [
                "artifacts/custom-target/optimized/api",
                "artifacts/wasm32-unknown-unknown/optimized/api.wasm",
                "workspace/Cargo.lock",
            ]
        );
    }

    #[test]
    fn cargo_honors_config_relative_paths_and_run_environment() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cwd = root.join("workspace/src");
        fs::create_dir_all(&cwd).unwrap();
        write(root, "workspace/Cargo.toml", "[package]\nname='api'");
        write(root, "workspace/Cargo.lock", "lockfile");
        write(
            root,
            "workspace/.cargo/config.toml",
            "[build]\ntarget-dir='out'\ntarget=['test-target']",
        );
        write(root, "workspace/out/test-target/debug/api", "config binary");
        write(
            root,
            "workspace/src/env-dir/test-target/debug/api",
            "environment binary",
        );
        let mut request = request(root, &cwd, &["cargo", "build", "--profile=dev"]);

        let files = collect_with_environment(&request, |_| None, false).unwrap();
        assert_eq!(
            files,
            [
                "workspace/Cargo.lock",
                "workspace/out/test-target/debug/api"
            ]
        );

        request
            .env
            .insert("CARGO_TARGET_DIR".to_owned(), "env-dir".to_owned());
        let files = collect_with_environment(
            &request,
            |name| (name == "CARGO_TARGET_DIR").then(|| "different-dir".into()),
            false,
        )
        .unwrap();
        assert_eq!(
            files,
            [
                "workspace/Cargo.lock",
                "workspace/src/env-dir/test-target/debug/api"
            ]
        );
    }

    #[test]
    fn cargo_requires_every_pattern_and_keeps_collection_in_project() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        write(&root, "Cargo.toml", "[package]\nname='api'");
        write(&root, "target/debug/api", "binary");
        let mut request = request(&root, &root, &["cargo", "build"]);
        let missing = collect_with_environment(&request, |_| None, false).unwrap_err();
        assert!(missing.to_string().contains("Cargo.lock"));

        write(temp.path(), "elsewhere/debug/api", "external binary");
        symlink(temp.path().join("elsewhere"), root.join("external-target")).unwrap();
        request
            .env
            .insert("CARGO_TARGET_DIR".to_owned(), "external-target".to_owned());
        let external = collect_with_environment(&request, |_| None, false).unwrap_err();
        assert!(external.to_string().contains("outside the project root"));
    }

    #[test]
    fn non_build_commands_need_no_collection_workspace() {
        for argv in [
            &["record", "build"][..],
            &["cargo", "t"][..],
            &["cargo", "build", "--help"][..],
            &["cargo", "build", "-h"][..],
            &["cargo", "-V", "build"][..],
        ] {
            let request = request(Path::new("/absent"), Path::new("/absent"), argv);
            assert!(
                collect_with_environment(&request, |_| None, false)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn unsupported_layouts_do_not_collect_stale_default_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "Cargo.toml", "[package]\nname='api'");
        write(root, "Cargo.lock", "lockfile");
        write(root, "target/debug/api", "old output");
        write(root, "target/host-tuple/debug/api", "old output");
        let with_target = request(root, root, &["cargo", "build", "--target=host-tuple"]);
        assert!(
            collect_with_environment(&with_target, |_| None, false)
                .unwrap_err()
                .to_string()
                .contains("explicit target triple")
        );
        write(root, ".cargo/config.toml", "include=['alternate.toml']");
        let plain = request(root, root, &["cargo", "build"]);
        assert!(
            collect_with_environment(&plain, |_| None, false)
                .unwrap_err()
                .to_string()
                .contains("include overlays")
        );
    }
}
