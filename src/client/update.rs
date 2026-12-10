//! Automatic remote `rbuild` worker version matching and atomic remote updates.
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use super::sync::shell_quote;
use crate::config::Project;

pub(crate) const CLIENT_VERSION_STRING: &str = env!("RBUILD_VERSION_STRING");
const CLIENT_BUILD_REV: &str = env!("RBUILD_BUILD_REV");
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const CLIENT_SOURCE_DIR: &str = env!("RBUILD_SOURCE_DIR");
const CLIENT_GIT_REV: &str = env!("RBUILD_GIT_REV");
const CLIENT_DIRTY: bool =
    env!("RBUILD_DIRTY").len() == 1 && env!("RBUILD_DIRTY").as_bytes()[0] == b'1';
const REPO_URL: &str = env!("CARGO_PKG_REPOSITORY");

const REMOTE_UPDATE_SCRIPT: &str = r#"
set -euo pipefail

expected_version=$1
expected_rev=$2
runner=$3
remote_exe=$4
remote_target=$5
mode=$6
pkg_version=$7
repo_url=$8
git_rev=$9

die() { printf 'rbuild: remote update: %s\n' "$*" >&2; exit 1; }

atomic_install() {
    local src=$1 dst=$2 tmp
    mkdir -p -- "$(dirname -- "$dst")"
    tmp=$(mktemp "$(dirname -- "$dst")/.rbuild.XXXXXX")
    install -m 755 -- "$src" "$tmp"
    mv -f -- "$tmp" "$dst"
}

version_matches() {
    local actual=$1
    if [[ -n $expected_rev ]]; then
        [[ $actual == "$expected_version" ]]
    else
        [[ $actual == "$expected_version" ]] || {
            [[ $actual == "$expected_version ("*")"* ]] && [[ $actual != *"-dirty-"* ]]
        }
    fi
}

resolve_runner() {
    local r=$1
    if [[ $r == ~/* ]]; then
        printf '%s\n' "$HOME/${r#~/}"
    elif [[ $r == */* ]]; then
        printf '%s\n' "$r"
    else
        command -v -- "$r" || die "cannot locate remote runner '$r'"
    fi
}

parse_launcher() {
    local launcher=$1 line candidate
    while IFS= read -r line; do
        if [[ $line == source\ * ]]; then
            candidate=${line#source }
            candidate=${candidate%% *}
            if [[ -f $candidate ]]; then
                prefix=$(dirname -- "$candidate")
            fi
        elif [[ $line == exec\ * ]]; then
            candidate=${line#exec }
            candidate=${candidate% \"\$@\"}
            candidate=${candidate% \$@}
            if [[ -n $candidate && $candidate == /* ]]; then
                target_bin=$candidate
            fi
        fi
    done < "$launcher"
}

prefix=""
target_bin=""
if [[ -n $remote_exe ]]; then
    target_bin=$remote_exe
    candidate_prefix=$(dirname -- "$(dirname -- "$target_bin")")
    if [[ -f "$candidate_prefix/env.sh" ]]; then
        prefix=$candidate_prefix
    fi
else
    runner_path=$(resolve_runner "$runner")
    if [[ -f $runner_path ]] && [[ $(head -c 2 "$runner_path" 2>/dev/null || true) == '#!' ]]; then
        parse_launcher "$runner_path"
    fi
    if [[ -z $target_bin ]]; then
        if [[ -n $prefix && -x "$prefix/bin/rbuild" ]]; then
            target_bin="$prefix/bin/rbuild"
        else
            target_bin=$runner_path
        fi
    fi
fi

prefix=${prefix:-$HOME/.local/share/rbuild/setup}
[[ -n $target_bin ]] || die "could not determine remote rbuild binary path"
mkdir -p -- "$prefix"

lock_dir=""
tmp_dir=""
cleanup() {
    if [[ -n $tmp_dir ]]; then
        rm -rf -- "$tmp_dir"
    fi
    if [[ -n $lock_dir ]]; then
        rmdir -- "$lock_dir" 2>/dev/null || true
    fi
}
trap cleanup EXIT

if command -v flock >/dev/null 2>&1; then
    exec 9>"$prefix/update.lock"
    flock 9
else
    lock_dir="$prefix/update.lock.d"
    tries=0
    while ! mkdir -- "$lock_dir" 2>/dev/null; do
        tries=$((tries + 1))
        [[ $tries -lt 600 ]] || die "timed out waiting for remote update lock"
        sleep 0.1
    done
fi

current_version=$("$target_bin" --version 2>/dev/null || true)
if version_matches "$current_version"; then
    exit 0
fi

if [[ -f "$prefix/env.sh" ]]; then
    # shellcheck disable=SC1091
    source "$prefix/env.sh"
fi
if [[ -d "$prefix/cargo" ]]; then
    export CARGO_HOME="$prefix/cargo"
fi
if [[ -d "$HOME/.cargo/bin" ]]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

verify_and_install() {
    local candidate=$1 actual
    actual=$("$candidate" --version 2>/dev/null || true)
    version_matches "$actual" || return 1
    atomic_install "$candidate" "$target_bin"
}

detect_target() {
    if [[ -n $remote_target ]]; then
        printf '%s\n' "$remote_target"
        return 0
    fi
    if command -v rustc >/dev/null 2>&1; then
        rustc -vV | sed -n 's/^host: //p'
        return 0
    fi
    local os arch
    os=$(uname -s)
    arch=$(uname -m)
    case "$os:$arch" in
        Linux:x86_64) printf 'x86_64-unknown-linux-gnu\n' ;;
        Linux:aarch64|Linux:arm64) printf 'aarch64-unknown-linux-musl\n' ;;
        *) return 1 ;;
    esac
}

verify_sha256() {
    local file=$1 sums=$2 expected actual
    expected=$(awk -v f="$(basename -- "$file")" '$2 == f || $2 == "*" f { print $1; exit }' "$sums")
    [[ -n $expected ]] || return 1
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum -- "$file" | awk '{print $1}')
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 -- "$file" | awk '{print $1}')
    else
        return 1
    fi
    [[ $actual == "$expected" ]]
}

build_from_source_dir() {
    local src_dir=$1 host built
    command -v cargo >/dev/null 2>&1 || die "cargo is required on the remote host to build updated rbuild"
    host=$(detect_target) || die "could not determine remote host target"
    RBUILD_BUILD_REV="$expected_rev" cargo build --locked --release --bin rbuild \
        --manifest-path "$src_dir/Cargo.toml" \
        --target "$host" \
        --target-dir "$prefix/build" >&2
    built="$prefix/build/$host/release/rbuild"
    verify_and_install "$built" || die "built remote binary version did not match expected '$expected_version'"
}

tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/rbuild-update.XXXXXX")

if [[ $mode == source ]]; then
    tar -xzf - -C "$tmp_dir"
    build_from_source_dir "$tmp_dir"
    exit 0
fi

# Try prebuilt GitHub Release matching the client's version and revision first.
host=$(detect_target || true)
release_target=""
case "$host" in
    x86_64-unknown-linux-gnu) release_target="x86_64-unknown-linux-gnu" ;;
    aarch64-unknown-linux-gnu|aarch64-unknown-linux-musl) release_target="aarch64-unknown-linux-musl" ;;
esac
if [[ -n $release_target && -n $repo_url && -n $pkg_version ]] && command -v curl >/dev/null 2>&1 && command -v tar >/dev/null 2>&1; then
    archive="rbuild-v${pkg_version}-${release_target}.tar.gz"
    base_url="${repo_url%/}/releases/download/v${pkg_version}"
    if curl --proto '=https' --tlsv1.2 -fsSL --retry 2 "$base_url/SHA256SUMS.txt" -o "$tmp_dir/SHA256SUMS.txt" 2>/dev/null \
        && curl --proto '=https' --tlsv1.2 -fsSL --retry 2 "$base_url/$archive" -o "$tmp_dir/$archive" 2>/dev/null \
        && verify_sha256 "$tmp_dir/$archive" "$tmp_dir/SHA256SUMS.txt"; then
        mkdir -p -- "$tmp_dir/extract"
        tar -xzf "$tmp_dir/$archive" -C "$tmp_dir/extract"
        extracted="$tmp_dir/extract/rbuild-v${pkg_version}-${release_target}/rbuild"
        if [[ -x $extracted ]] && verify_and_install "$extracted"; then
            exit 0
        fi
    fi
fi

# Fallback: fetch the exact git commit and rebuild incrementally in $prefix/build.
if [[ -n $git_rev && -n $repo_url ]] && command -v git >/dev/null 2>&1 && command -v cargo >/dev/null 2>&1; then
    repo_git="${repo_url%.git}.git"
    git_dir="$prefix/src"
    if [[ ! -d "$git_dir/.git" ]]; then
        git init -q "$git_dir"
        git -C "$git_dir" remote add origin "$repo_git"
    else
        git -C "$git_dir" remote set-url origin "$repo_git"
    fi
    git -C "$git_dir" fetch --depth 1 origin "$git_rev" >&2
    git -C "$git_dir" checkout -q --detach "$git_rev"
    build_from_source_dir "$git_dir"
    exit 0
fi

die "could not find a matching remote release or source for '$expected_version' (run 'rbuild setup' or set RBUILD_AUTO_UPDATE=0)"
"#;

#[derive(Debug, PartialEq, Eq)]
enum UpdateSource {
    LocalSource { root: PathBuf, files: Vec<String> },
    RemoteReleaseOrGit,
}

pub(crate) fn versions_match(remote_version: Option<&str>) -> bool {
    versions_match_inner(remote_version, CLIENT_VERSION_STRING, CLIENT_BUILD_REV)
}

fn versions_match_inner(
    remote_version: Option<&str>,
    client_version: &str,
    client_rev: &str,
) -> bool {
    let Some(remote) = remote_version else {
        return false;
    };
    if !client_rev.is_empty() {
        remote == client_version
    } else {
        remote == client_version
            || (remote.starts_with(&format!("{client_version} ("))
                && remote.ends_with(')')
                && !remote.contains("-dirty-"))
    }
}

pub(crate) fn auto_update_enabled(value: Option<&OsStr>) -> Result<bool> {
    let Some(value) = value else {
        return Ok(true);
    };
    let text = value
        .to_str()
        .context("invalid RBUILD_AUTO_UPDATE value (must be valid UTF-8)")?;
    match text.to_ascii_lowercase().as_str() {
        "" | "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => bail!(
            "invalid RBUILD_AUTO_UPDATE value {text:?} (expected 1/true/yes/on or 0/false/no/off)"
        ),
    }
}

pub(crate) fn update_remote_worker(
    project: &Project,
    remote_version: Option<&str>,
    remote_target: Option<&str>,
    remote_executable: Option<&str>,
) -> Result<()> {
    let old = remote_version.unwrap_or("unknown");
    let mut stderr = io::stderr().lock();
    let _ = writeln!(
        stderr,
        "rbuild: updating remote worker on {} ({old} -> {CLIENT_VERSION_STRING})...",
        project.config.remote.host
    );
    let _ = stderr.flush();
    drop(stderr);

    let source = choose_update_source(
        CLIENT_SOURCE_DIR,
        env::current_dir().ok().as_deref(),
        CLIENT_DIRTY,
        CLIENT_GIT_REV,
    );
    let (mode, tarball) = match &source {
        UpdateSource::LocalSource { root, files } => ("source", Some(pack_source(root, files)?)),
        UpdateSource::RemoteReleaseOrGit => ("release-or-git", None),
    };

    let remote_cmd = build_remote_command(
        CLIENT_VERSION_STRING,
        CLIENT_BUILD_REV,
        &project.config.remote.runner,
        remote_executable.unwrap_or(""),
        remote_target.unwrap_or(""),
        mode,
        CLIENT_VERSION,
        REPO_URL,
        CLIENT_GIT_REV,
    );

    let mut child = Command::new("ssh")
        .args(["-T", "--", &project.config.remote.host, &remote_cmd])
        .stdin(if tarball.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        // Never allow updater output to pollute the user's command stdout.
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| {
            format!(
                "start SSH connection to {} for remote worker update",
                project.config.remote.host
            )
        })?;

    if let Some(bytes) = tarball {
        let mut stdin = child.stdin.take().expect("piped SSH stdin");
        stdin
            .write_all(&bytes)
            .context("stream rbuild sources to remote host for worker update")?;
    }

    let output = child
        .wait_with_output()
        .context("wait for remote worker update")?;
    if !output.stdout.is_empty() {
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(&output.stdout);
        let _ = stderr.flush();
    }
    ensure!(
        output.status.success(),
        "automatic remote worker update failed on {} ({}); run 'rbuild setup' or set RBUILD_AUTO_UPDATE=0",
        project.config.remote.host,
        output.status
    );
    Ok(())
}

fn choose_update_source(
    compiled_source_dir: &str,
    cwd: Option<&Path>,
    dirty: bool,
    git_rev: &str,
) -> UpdateSource {
    let mut candidates = Vec::new();
    if !compiled_source_dir.is_empty() {
        candidates.push(PathBuf::from(compiled_source_dir));
    }
    if let Some(dir) = cwd {
        candidates.push(dir.to_path_buf());
    }
    for dir in candidates {
        let Ok(files) = source_files(&dir) else {
            continue;
        };
        if dirty {
            return UpdateSource::LocalSource { root: dir, files };
        }
        if !git_rev.is_empty() {
            if matches_clean_git_commit(&dir, git_rev) {
                return UpdateSource::LocalSource { root: dir, files };
            }
            continue;
        }
        return UpdateSource::LocalSource { root: dir, files };
    }
    UpdateSource::RemoteReleaseOrGit
}

fn matches_clean_git_commit(root: &Path, expected_rev: &str) -> bool {
    let Ok(head) = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .current_dir(root)
        .output()
    else {
        return false;
    };
    if !head.status.success()
        || String::from_utf8(head.stdout)
            .ok()
            .as_deref()
            .map(str::trim)
            != Some(expected_rev)
    {
        return false;
    }
    let Ok(status) = Command::new("git")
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
    status.status.success() && status.stdout.is_empty()
}

fn source_files(root: &Path) -> io::Result<Vec<String>> {
    let required = [
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        "definitions/commands.toml",
        "scripts/setup-linux.sh",
    ];
    let mut files = Vec::new();
    for relative in required {
        if !root.join(relative).is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, relative));
        }
        files.push(relative.to_owned());
    }
    collect_rs_files(root, &root.join("src"), &mut files)?;
    if !files.iter().any(|file| file == "src/main.rs") {
        return Err(io::Error::new(io::ErrorKind::NotFound, "src/main.rs"));
    }
    files.sort();
    Ok(files)
}

fn collect_rs_files(root: &Path, dir: &Path, files: &mut Vec<String>) -> io::Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<_>>()?;
    entries.sort();
    for path in entries {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            collect_rs_files(root, &path, files)?;
        } else if metadata.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("rs")
        {
            let relative = path
                .strip_prefix(root)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let normalized = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push(normalized);
        }
    }
    Ok(())
}

fn pack_source(root: &Path, files: &[String]) -> Result<Vec<u8>> {
    let output = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .args(["-czf", "-", "-C"])
        .arg(root)
        .arg("--")
        .args(files)
        .output()
        .with_context(|| format!("archive rbuild sources from {}", root.display()))?;
    ensure!(
        output.status.success(),
        "archive rbuild sources failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

#[allow(clippy::too_many_arguments)]
fn build_remote_command(
    expected_version: &str,
    expected_rev: &str,
    runner: &str,
    remote_exe: &str,
    remote_target: &str,
    mode: &str,
    pkg_version: &str,
    repo_url: &str,
    git_rev: &str,
) -> String {
    let args = [
        expected_version,
        expected_rev,
        runner,
        remote_exe,
        remote_target,
        mode,
        pkg_version,
        repo_url,
        git_rev,
    ]
    .into_iter()
    .map(shell_quote)
    .collect::<Vec<_>>()
    .join(" ");
    format!("bash -c {} -- {args}", shell_quote(REMOTE_UPDATE_SCRIPT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_auto_update_env_with_default_enabled() {
        for enabled in [
            None,
            Some(""),
            Some("1"),
            Some("true"),
            Some("YES"),
            Some("on"),
        ] {
            assert!(auto_update_enabled(enabled.map(OsStr::new)).unwrap());
        }
        for disabled in [Some("0"), Some("false"), Some("NO"), Some("off")] {
            assert!(!auto_update_enabled(disabled.map(OsStr::new)).unwrap());
        }
        assert!(auto_update_enabled(Some(OsStr::new("invalid"))).is_err());
    }

    #[test]
    fn matches_clean_and_dirty_versions_accurately() {
        assert!(versions_match_inner(
            Some("rbuild 0.0.1 (c19be9b3a12e)"),
            "rbuild 0.0.1 (c19be9b3a12e)",
            "c19be9b3a12e"
        ));
        assert!(!versions_match_inner(
            Some("rbuild 0.0.1 (aaaaaaaaaaaa)"),
            "rbuild 0.0.1 (c19be9b3a12e)",
            "c19be9b3a12e"
        ));
        assert!(!versions_match_inner(
            None,
            "rbuild 0.0.1 (c19be9b3a12e)",
            "c19be9b3a12e"
        ));
        assert!(!versions_match_inner(
            Some("rbuild 0.0.1 (c19be9b3a12e-dirty-100)"),
            "rbuild 0.0.1 (c19be9b3a12e-dirty-200)",
            "c19be9b3a12e-dirty-200"
        ));
        // Non-git build (empty rev) matches bare or clean git-stamped version of same release.
        assert!(versions_match_inner(
            Some("rbuild 0.0.1 (c19be9b3a12e)"),
            "rbuild 0.0.1",
            ""
        ));
        assert!(!versions_match_inner(
            Some("rbuild 0.0.1 (c19be9b3a12e-dirty-100)"),
            "rbuild 0.0.1",
            ""
        ));
    }

    #[test]
    fn selects_local_source_when_checkout_is_valid() {
        let matched = choose_update_source(CLIENT_SOURCE_DIR, None, true, "");
        assert!(matches!(matched, UpdateSource::LocalSource { .. }));

        let wrong_commit = choose_update_source(
            CLIENT_SOURCE_DIR,
            None,
            false,
            "0000000000000000000000000000000000000000",
        );
        assert_eq!(wrong_commit, UpdateSource::RemoteReleaseOrGit);

        let temp = tempfile::tempdir().unwrap();
        let missing =
            choose_update_source(temp.path().to_str().unwrap(), Some(temp.path()), true, "");
        assert_eq!(missing, UpdateSource::RemoteReleaseOrGit);
    }

    #[test]
    fn remote_update_script_has_valid_bash_syntax() {
        let output = Command::new("bash")
            .args(["-n", "-c", REMOTE_UPDATE_SCRIPT])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
