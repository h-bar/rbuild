//! Flatten injected default client-target outputs into `target/<profile>/`.
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;

use anyhow::{Context, Result};

use super::{
    CargoOptions, cli_cargo_config, effective_working_directory, project_cargo_config,
    resolved_targets, single_component, target_component, target_directory, workspace_root,
};
use crate::paths::{canonicalize, path_string, require_within};
use crate::protocol::{RunArtifact, RunRequest};
use crate::tools::definitions;

/// Move `<target_dir>/<client_target>/<profile>` to `<target_dir>/<profile>` inside the
/// disposable remote workspace so default client-target builds match local Cargo's layout.
pub(crate) fn flatten_default_target_output(
    request: &RunRequest,
    run_artifact: Option<&mut RunArtifact>,
) -> Result<()> {
    let Some(definition) = definitions::find(&request.argv).and_then(|def| def.cargo.as_ref())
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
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
