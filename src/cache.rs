//! Select native tool defaults and the cache policy for a supported command. Native tools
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
            client_target: None,
            cwd: path_string(cwd).unwrap(),
            argv: args.iter().map(ToString::to_string).collect(),
            env: BTreeMap::new(),
            terminal: TerminalState::default(),
            cargo_run: None,
        }
    }

    #[test]
    fn supported_cargo_commands_and_aliases_share_one_native_cache() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "Cargo.toml", "[package]\nname='api'");
        for command in ["build", "b", "run", "r"] {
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
        for args in [
            &["custom-builder", "build"][..],
            &["cargo", "check"][..],
            &["cargo", "test"][..],
            &["cargo", "doc"][..],
            &["pnpm", "install"][..],
        ] {
            let mut request = request(Path::new("/absent"), Path::new("/absent"), args);
            request.cache_root = Some("/shared".into());
            request.client_target = Some("aarch64-apple-darwin".into());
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
        let request = request(&root, &root, &["cargo", "build"]);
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

    #[test]
    fn cargo_defaults_to_client_target_even_with_explicit_cache_settings() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "Cargo.toml", "[package]\nname='api'");
        for target in ["aarch64-apple-darwin", "x86_64-unknown-linux-musl"] {
            for command in ["build", "b", "run", "r"] {
                let mut request = request(temp.path(), temp.path(), &["cargo", command]);
                request.client_target = Some(target.into());
                request
                    .env
                    .insert("CARGO_BUILD_BUILD_DIR".into(), "target".into());
                assert_eq!(
                    prepare_with_environment(&request, |_| None).unwrap(),
                    BTreeMap::from([("CARGO_BUILD_TARGET".into(), target.into())]),
                );
            }
        }
    }

    #[test]
    fn explicit_cargo_targets_override_the_client_default() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "Cargo.toml", "[package]\nname='api'");
        let mut request = request(root, root, &["cargo", "build"]);
        request.client_target = Some("aarch64-apple-darwin".into());
        for args in [
            vec!["--target", "x86_64-unknown-linux-gnu"],
            vec![
                "--target=x86_64-unknown-linux-gnu",
                "--target=aarch64-unknown-linux-gnu",
            ],
            vec!["--config", "build.target='x86_64-unknown-linux-gnu'"],
            vec!["--config=build.target=['x86_64-unknown-linux-gnu']"],
            vec!["--config", "build.target=[]"],
        ] {
            let mut explicit = request.clone();
            explicit.argv.extend(args.iter().map(ToString::to_string));
            assert!(
                prepare_with_environment(&explicit, |_| None)
                    .unwrap()
                    .is_empty(),
                "{args:?}"
            );
        }
        for value in ["x86_64-unknown-linux-gnu", ""] {
            let mut explicit = request.clone();
            explicit
                .env
                .insert("CARGO_BUILD_TARGET".into(), value.into());
            assert!(
                prepare_with_environment(&explicit, |_| None)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                prepare_with_environment(&request, |name| {
                    (name == "CARGO_BUILD_TARGET").then(|| value.into())
                })
                .unwrap()
                .is_empty()
            );
        }
        // Project config, ancestor config and the remote Cargo home all count
        // as explicit selections, including multiple targets and an empty list.
        for contents in [
            "[build]\ntarget='x86_64-unknown-linux-gnu'",
            "[build]\ntarget=['x86_64-unknown-linux-gnu','aarch64-unknown-linux-gnu']",
            "[build]\ntarget=[]",
        ] {
            write(root, ".cargo/config.toml", contents);
            assert!(
                prepare_with_environment(&request, |_| None)
                    .unwrap()
                    .is_empty()
            );
            let nested = root.join("nested");
            fs::create_dir_all(&nested).unwrap();
            request.cwd = path_string(&nested).unwrap();
            assert!(
                prepare_with_environment(&request, |_| None)
                    .unwrap()
                    .is_empty()
            );
            request.cwd = path_string(root).unwrap();
        }
        fs::remove_file(root.join(".cargo/config.toml")).unwrap();
        let home = tempfile::tempdir().unwrap();
        write(
            home.path(),
            "config.toml",
            "[build]\ntarget='x86_64-unknown-linux-gnu'",
        );
        assert!(
            prepare_with_environment(&request, |name| {
                (name == "CARGO_HOME").then(|| home.path().as_os_str().to_owned())
            })
            .unwrap()
            .is_empty()
        );
        write(
            root,
            "overrides.toml",
            "[build]\ntarget='x86_64-unknown-linux-gnu'",
        );
        request
            .argv
            .extend(["--config".into(), "overrides.toml".into()]);
        assert!(
            prepare_with_environment(&request, |_| None)
                .unwrap()
                .is_empty()
        );
    }
}
