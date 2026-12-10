use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // TARGET describes the executable being built, including when rbuild itself
    // is cross-compiled. HOST would describe the machine building it instead.
    let target = std::env::var("TARGET").expect("Cargo supplies TARGET");
    println!("cargo:rustc-env=RBUILD_TARGET={target}");

    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("Cargo supplies CARGO_MANIFEST_DIR");
    let root = Path::new(&manifest_dir);
    let version = std::env::var("CARGO_PKG_VERSION").expect("Cargo supplies CARGO_PKG_VERSION");

    println!("cargo:rerun-if-env-changed=RBUILD_BUILD_REV");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-changed=definitions/commands.toml");
    println!("cargo:rerun-if-changed=scripts/setup-linux.sh");
    watch_tree(&root.join("src"));
    watch_git_metadata(root);

    let (rev, git_rev, dirty) = resolve_revision(root);
    let version_string = if rev.is_empty() {
        format!("rbuild {version}")
    } else {
        format!("rbuild {version} ({rev})")
    };

    println!("cargo:rustc-env=RBUILD_BUILD_REV={rev}");
    println!("cargo:rustc-env=RBUILD_VERSION_STRING={version_string}");
    println!("cargo:rustc-env=RBUILD_GIT_REV={git_rev}");
    println!(
        "cargo:rustc-env=RBUILD_DIRTY={}",
        if dirty { "1" } else { "0" }
    );
    println!("cargo:rustc-env=RBUILD_SOURCE_DIR={manifest_dir}");
}

fn resolve_revision(root: &Path) -> (String, String, bool) {
    if let Ok(explicit) = std::env::var("RBUILD_BUILD_REV") {
        let explicit = explicit.trim().to_owned();
        if !explicit.is_empty() {
            let dirty = explicit.contains("dirty");
            return (explicit, String::new(), dirty);
        }
    }

    let Some((short, full)) = git_head(root) else {
        return (String::new(), String::new(), false);
    };

    if git_sources_clean(root) {
        (short, full, false)
    } else {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        (format!("{short}-dirty-{timestamp}"), String::new(), true)
    }
}

fn git_head(root: &Path) -> Option<(String, String)> {
    let full = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .current_dir(root)
        .output()
        .ok()?;
    if !full.status.success() {
        return None;
    }
    let full = String::from_utf8(full.stdout).ok()?.trim().to_owned();
    if full.len() < 7 || !full.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let short = full[..12.min(full.len())].to_owned();
    Some((short, full))
}

fn git_sources_clean(root: &Path) -> bool {
    let Ok(output) = Command::new("git")
        .args([
            "status",
            "--porcelain",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "definitions",
            "scripts",
            "src",
        ])
        .current_dir(root)
        .output()
    else {
        return false;
    };
    output.status.success() && output.stdout.is_empty()
}

fn watch_git_metadata(root: &Path) {
    let git_dir = root.join(".git");
    if !git_dir.is_dir() {
        return;
    }
    let head = git_dir.join("HEAD");
    if head.is_file() {
        println!("cargo:rerun-if-changed={}", head.display());
        if let Ok(contents) = std::fs::read_to_string(&head)
            && let Some(reference) = contents.trim().strip_prefix("ref: ")
        {
            let ref_path = git_dir.join(reference);
            if ref_path.is_file() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
        }
    }
    let index = git_dir.join("index");
    if index.is_file() {
        println!("cargo:rerun-if-changed={}", index.display());
    }
}

fn watch_tree(dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    println!("cargo:rerun-if-changed={}", dir.display());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    for path in paths {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.'))
        {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            watch_tree(&path);
        } else if meta.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}
