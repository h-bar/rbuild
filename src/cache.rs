//! Select the native cache policy declared by a supported command. Native tools
//! own their cache keys, validity, and locking; the worker only applies defaults.
use std::collections::BTreeMap;
use std::ffi::OsString;

use anyhow::Result;

use crate::definitions::{self, CacheKind};
use crate::protocol::RunRequest;

pub(crate) fn prepare(request: &RunRequest) -> Result<BTreeMap<String, String>> {
    prepare_with_environment(request, |name| std::env::var_os(name))
}

fn prepare_with_environment(
    request: &RunRequest,
    inherited: impl Fn(&str) -> Option<OsString>,
) -> Result<BTreeMap<String, String>> {
    match definitions::find(&request.argv).and_then(|definition| definition.cache) {
        Some(CacheKind::Cargo) => crate::cargo::prepare(request, inherited),
        // pnpm already uses a persistent, content-addressed store and native
        // side-effects cache by default. Preserve its version-specific config,
        // build approvals, remote cache, and concurrent store access unchanged.
        Some(CacheKind::Pnpm) => {
            crate::pnpm::validate(request)?;
            Ok(BTreeMap::new())
        }
        None => Ok(BTreeMap::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::path_string;
    use crate::protocol::TerminalState;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn request(root: &Path, cwd: &Path, args: &[&str]) -> RunRequest {
        RunRequest {
            root: path_string(root).unwrap(),
            cache_root: None,
            cwd: path_string(cwd).unwrap(),
            argv: args.iter().map(ToString::to_string).collect(),
            env: BTreeMap::new(),
            terminal: TerminalState::default(),
        }
    }

    #[test]
    fn supported_cargo_commands_and_aliases_share_one_native_cache() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "Cargo.toml", "[package]\nname='api'");
        for command in ["build", "b", "check", "c", "test", "t", "run", "r"] {
            let mut request = request(temp.path(), temp.path(), &["cargo", command]);
            request.cache_root = Some("/shared".into());
            assert_eq!(
                prepare_with_environment(&request, |_| None).unwrap(),
                BTreeMap::from([("CARGO_BUILD_BUILD_DIR".into(), "/shared/cargo-build".into())]),
                "missing native cache support for cargo {command}",
            );
        }
    }

    #[test]
    fn unrecognized_tools_receive_no_cache_defaults_or_layout_assumptions() {
        for args in [&["custom-builder", "build"][..], &["cargo", "doc"][..]] {
            let mut request = request(Path::new("/absent"), Path::new("/absent"), args);
            request.cache_root = Some("/shared".into());
            assert!(
                prepare_with_environment(&request, |_| panic!("no native settings needed"))
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn cargo_cache_default_preserves_native_environment_and_configuration() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "Cargo.toml", "[package]\nname='api'");
        let mut request = request(root, root, &["cargo", "build"]);
        request.cache_root = Some("/shared".into());
        assert_eq!(
            prepare_with_environment(&request, |_| None).unwrap(),
            BTreeMap::from([("CARGO_BUILD_BUILD_DIR".into(), "/shared/cargo-build".into())])
        );
        assert!(
            prepare_with_environment(&request, |name| (name == "CARGO_BUILD_BUILD_DIR")
                .then(|| "target".into()))
            .unwrap()
            .is_empty()
        );
        request
            .env
            .insert("CARGO_BUILD_BUILD_DIR".into(), "/explicit/cache".into());
        assert!(
            prepare_with_environment(&request, |_| None)
                .unwrap()
                .is_empty()
        );
        request.env.clear();
        write(
            root,
            ".cargo/config.toml",
            "[build]\nbuild-dir='/native/config-cache'",
        );
        assert!(
            prepare_with_environment(&request, |_| None)
                .unwrap()
                .is_empty()
        );
        std::fs::remove_file(root.join(".cargo/config.toml")).unwrap();
        request
            .argv
            .extend(["--config".into(), "build.build-dir='target'".into()]);
        assert!(
            prepare_with_environment(&request, |_| None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn cargo_target_validation_resolves_config_paths_and_symlinks_before_building() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        write(&root, "Cargo.toml", "[package]\nname='api'");
        write(
            &root,
            ".cargo/config.toml",
            "[build]\ntarget-dir='new/output'",
        );
        let request = request(&root, &root, &["cargo", "check"]);
        assert!(prepare_with_environment(&request, |_| None).is_ok());
        assert!(
            !root.join("new").exists(),
            "validation must not create output directories"
        );
        symlink(temp.path(), root.join("escape")).unwrap();
        write(
            &root,
            ".cargo/config.toml",
            "[build]\ntarget-dir='escape/not-yet-created'",
        );
        assert!(
            prepare_with_environment(&request, |_| None)
                .unwrap_err()
                .to_string()
                .contains("inside this invocation's workspace")
        );
    }
}
