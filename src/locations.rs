use std::ffi::OsString;
use std::fs;
use std::os::unix::{ffi::OsStrExt, fs::DirBuilderExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};

pub(crate) struct Locations {
    pub root: PathBuf,
    pub cache: PathBuf,
}

/// A stable, readable checkout identifier, independent of the invocation cwd.
/// The hash distinguishes equal directory names; it is not a security boundary.
pub(crate) fn project_key(root: &Path) -> String {
    let name: String = root
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .take(40)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in root.as_os_str().as_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    format!("{name}-{hash:016x}")
}

pub(crate) fn resolve(
    root: Option<&str>,
    project: &str,
    environment: impl Fn(&str) -> Option<OsString>,
) -> Result<Locations> {
    if let Some(root) = root {
        let root = match root.strip_prefix("~/") {
            Some(suffix) => home(&environment)?.join(suffix),
            None => PathBuf::from(root),
        };
        ensure!(
            root.is_absolute(),
            "remote.root must be absolute or start with ~/"
        );
        // Keep existing explicitly configured roots and their warm caches intact.
        return Ok(Locations {
            cache: root.join(".rbuild"),
            root,
        });
    }
    ensure!(
        Path::new(project).components().count() == 1
            && matches!(
                Path::new(project).components().next(),
                Some(Component::Normal(_))
            ),
        "invalid project identifier for default remote directories"
    );
    Ok(Locations {
        root: xdg("XDG_STATE_HOME", ".local/state", &environment)?
            .join("rbuild/projects")
            .join(project),
        cache: xdg("XDG_CACHE_HOME", ".cache", &environment)?
            .join("rbuild/projects")
            .join(project),
    })
}

fn home(environment: &impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    let home = PathBuf::from(
        environment("HOME").context("remote HOME is unset; configure absolute remote paths")?,
    );
    ensure!(home.is_absolute(), "remote HOME must be absolute");
    Ok(home)
}

fn xdg(
    name: &str,
    fallback: &str,
    environment: &impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf> {
    // XDG specifies that empty and relative directory overrides are ignored.
    match environment(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        Some(path) => Ok(path),
        None => Ok(home(environment)?.join(fallback)),
    }
}

pub(crate) fn create_private(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("create persistent directory {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_use_remote_home_and_absolute_xdg_overrides() {
        let defaults = resolve(None, "project-123", |name| {
            (name == "HOME").then(|| "/remote/home".into())
        })
        .unwrap();
        assert_eq!(
            defaults.root,
            Path::new("/remote/home/.local/state/rbuild/projects/project-123")
        );
        assert_eq!(
            defaults.cache,
            Path::new("/remote/home/.cache/rbuild/projects/project-123")
        );
        let overridden = resolve(None, "project-123", |name| match name {
            "XDG_STATE_HOME" => Some("/persistent/state".into()),
            "XDG_CACHE_HOME" => Some("/persistent/cache".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            overridden.root,
            Path::new("/persistent/state/rbuild/projects/project-123")
        );
        assert_eq!(
            overridden.cache,
            Path::new("/persistent/cache/rbuild/projects/project-123")
        );
        for value in ["", "relative"] {
            let ignored = resolve(None, "project-123", |name| {
                Some(
                    if name == "HOME" {
                        "/remote/home"
                    } else {
                        value
                    }
                    .into(),
                )
            })
            .unwrap();
            assert_eq!(ignored.root, defaults.root);
            assert_eq!(ignored.cache, defaults.cache);
        }
        for project in ["", ".", "..", "../escape", "/absolute"] {
            assert!(resolve(None, project, |_| Some("/remote/home".into())).is_err());
        }
    }

    #[test]
    fn explicit_roots_retain_their_existing_cache_location() {
        let absolute = resolve(Some("/existing/project"), "", |_| None).unwrap();
        assert_eq!(absolute.cache, Path::new("/existing/project/.rbuild"));
        let relative =
            resolve(Some("~/projects/app"), "", |_| Some("/remote/home".into())).unwrap();
        assert_eq!(relative.root, Path::new("/remote/home/projects/app"));
        assert_eq!(
            relative.cache,
            Path::new("/remote/home/projects/app/.rbuild")
        );
        assert!(resolve(None, "app", |_| None).is_err());
        assert!(resolve(Some("relative/path"), "", |_| None).is_err());
    }

    #[test]
    fn project_identifiers_are_stable_and_distinguish_checkouts_with_the_same_name() {
        let first = project_key(Path::new("/one/project"));
        assert_eq!(first, project_key(Path::new("/one/project")));
        assert_ne!(first, project_key(Path::new("/two/project")));
        assert!(first.starts_with("project-"));
        assert!(
            project_key(Path::new("/one/project ' $(text)"))
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        );
    }
}
