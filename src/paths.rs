use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use walkdir::WalkDir;

pub(crate) fn canonicalize(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).with_context(|| format!("resolve {}", path.display()))
}

pub(crate) fn lexical_absolute(path: &Path) -> PathBuf {
    debug_assert!(path.is_absolute());
    let mut absolute = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                absolute.pop();
            }
            _ => absolute.push(part),
        }
    }
    absolute
}

pub(crate) fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
        .map(str::to_owned)
}

pub(crate) fn join_path(root: &Path, suffix: &Path) -> PathBuf {
    if suffix.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(suffix)
    }
}

pub(crate) fn map_value_from(
    value: &str,
    relative_base: Option<&Path>,
    local_root: &Path,
    remote_root: &Path,
) -> Result<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let candidate = Path::new(value);
    let owned;
    let path = if candidate.is_absolute() {
        candidate
    } else if let Some(base) = relative_base {
        owned = base.join(candidate);
        owned.as_path()
    } else {
        return Ok(value.to_owned());
    };
    // An absolute value can start with an alias for the project root, such as /var on macOS.
    // Checking ancestors from longest to shortest catches paths like `.../root/../root/file`
    // and preserves internal symlinks when the remaining suffix contains no `..`.
    if let Some(prefix) = path.ancestors().find(|ancestor| {
        *ancestor == local_root
            || std::fs::canonicalize(ancestor).is_ok_and(|root| root == local_root)
    }) {
        let suffix = path.strip_prefix(prefix)?;
        if !suffix
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return path_string(&join_path(remote_root, suffix));
        }
    }
    // Fall back to step-by-step symlink + `..` resolution (supporting nonexistent leaf paths)
    // so valid paths that step out and re-enter `local_root` map cleanly without allowing
    // symlinks pointing outside `local_root` to be canceled lexically back in.
    if let Ok(resolved) = resolve_output(path) {
        let canonical_root =
            std::fs::canonicalize(local_root).unwrap_or_else(|_| local_root.to_path_buf());
        if let Ok(suffix) = resolved.strip_prefix(&canonical_root) {
            return path_string(&join_path(remote_root, suffix));
        }
    }
    path_string(path)
}

pub(crate) fn require_within(path: &Path, root: &Path) -> Result<()> {
    ensure!(
        path.starts_with(root),
        "{} is outside the project root {}",
        path.display(),
        root.display()
    );
    Ok(())
}

/// Resolve existing symlinks without requiring an output directory to exist yet.
pub(crate) fn resolve_output(path: &Path) -> Result<PathBuf> {
    anyhow::ensure!(path.is_absolute(), "output path must be absolute");
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            _ => {
                resolved.push(part);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(_) => {
                        resolved = std::fs::canonicalize(&resolved)
                            .with_context(|| format!("resolve {}", resolved.display()))?
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("resolve output directory"),
                }
            }
        }
    }
    Ok(resolved)
}

/// Ensure a collected file, symlink, or directory tree (including nested symlinks)
/// stays within `root` without non-portable absolute remote links.
pub(crate) fn validate_collected_path(root: &Path, candidate: &Path) -> Result<String> {
    let relative = candidate.strip_prefix(root).with_context(|| {
        format!(
            "{} is outside the project root {}",
            candidate.display(),
            root.display()
        )
    })?;
    for entry in WalkDir::new(candidate).follow_links(false) {
        let entry =
            entry.with_context(|| format!("inspect collected path {}", candidate.display()))?;
        if entry.file_type().is_symlink() {
            let target = std::fs::read_link(entry.path())
                .with_context(|| format!("read symlink {}", entry.path().display()))?;
            ensure!(
                !target.is_absolute(),
                "symlink {} points outside the project root {}",
                entry.path().display(),
                root.display()
            );
            let parent = entry.path().parent().context("symlink has no parent")?;
            require_within(&resolve_output(&parent.join(target))?, root)?;
        } else {
            require_within(&canonicalize(entry.path())?, root)?;
        }
    }
    path_string(relative)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn map_value(value: &str, local_root: &Path, remote_root: &Path) -> Result<String> {
        map_value_from(value, None, local_root, remote_root)
    }

    #[test]
    fn path_mapping_supports_project_aliases_and_missing_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let local_root = temp.path().join("local");
        std::fs::create_dir(&local_root).unwrap();
        let local_root = local_root.canonicalize().unwrap();
        let alias = local_root.with_file_name("aliased project");
        symlink(&local_root, &alias).unwrap();
        let remote_root = Path::new("/srv/remote project");

        let child = path_string(&alias.join("not yet/created")).unwrap();
        assert_eq!(
            map_value(&child, &local_root, remote_root).unwrap(),
            "/srv/remote project/not yet/created"
        );
        let outside = path_string(&alias.join("../elsewhere")).unwrap();
        assert_eq!(
            map_value(&outside, &local_root, remote_root).unwrap(),
            outside
        );
        assert_eq!(
            map_value("not yet/created", &local_root, remote_root).unwrap(),
            "not yet/created"
        );
        // Relative paths resolved from a parent base outside `local_root` map into `remote_root`.
        assert_eq!(
            map_value_from(
                "local/crates/api/Cargo.toml",
                Some(temp.path()),
                &local_root,
                remote_root
            )
            .unwrap(),
            "/srv/remote project/crates/api/Cargo.toml"
        );
        assert_eq!(
            map_value_from(
                "aliased project/not yet/created",
                Some(temp.path()),
                &local_root,
                remote_root
            )
            .unwrap(),
            "/srv/remote project/not yet/created"
        );
        // Relative paths outside `local_root` remain absolute local paths instead of silently
        // becoming relative to `remote_root`.
        assert_eq!(
            map_value_from("other/target", Some(temp.path()), &local_root, remote_root).unwrap(),
            path_string(&temp.path().join("other/target")).unwrap()
        );
        // Valid `..` stepping out of and back into `local_root` maps into `remote_root`.
        assert_eq!(
            map_value_from(
                "local/../local/Cargo.toml",
                Some(temp.path()),
                &local_root,
                remote_root
            )
            .unwrap(),
            "/srv/remote project/Cargo.toml"
        );
        let bounce_abs = path_string(&local_root.join("../local/not yet/out")).unwrap();
        assert_eq!(
            map_value(&bounce_abs, &local_root, remote_root).unwrap(),
            "/srv/remote project/not yet/out"
        );
        // Symlink inside `local_root` pointing outside cannot be canceled lexically back in via `..`.
        let external_dir = temp.path().join("outside-dir");
        std::fs::create_dir(&external_dir).unwrap();
        symlink(&external_dir, local_root.join("escape-link")).unwrap();
        let escaped_bounce = path_string(&local_root.join("escape-link/../elsewhere")).unwrap();
        assert_eq!(
            map_value(&escaped_bounce, &local_root, remote_root).unwrap(),
            escaped_bounce
        );
    }

    #[test]
    fn collected_path_validation_checks_nested_and_dangling_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let nested = root.join("target/debug/build/pkg/out");
        std::fs::create_dir_all(&nested).unwrap();
        let root = root.canonicalize().unwrap();
        let nested = root.join("target/debug/build/pkg/out");

        symlink("../sibling/generated.bin", nested.join("dangling-ok")).unwrap();
        assert_eq!(
            validate_collected_path(&root, &root.join("target/debug/build")).unwrap(),
            "target/debug/build"
        );

        symlink("../../../../../../outside", nested.join("escape-rel")).unwrap();
        assert!(
            validate_collected_path(&root, &root.join("target/debug/build"))
                .unwrap_err()
                .to_string()
                .contains("outside the project root")
        );
        std::fs::remove_file(nested.join("escape-rel")).unwrap();

        symlink(root.join("Cargo.toml"), nested.join("abs-in-root")).unwrap();
        assert!(
            validate_collected_path(&root, &root.join("target/debug/build"))
                .unwrap_err()
                .to_string()
                .contains("outside the project root")
        );
    }
}
