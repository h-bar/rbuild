use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use ignore::gitignore::GitignoreBuilder;
use walkdir::WalkDir;

use crate::config::Project;
use crate::protocol::ExcludedPath;

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(crate) fn read_ignore(root: &Path) -> Result<Option<String>> {
    let path = root.join(".rbuildignore");
    match fs::read_to_string(&path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

pub(crate) fn effective_ignore(
    root: &Path,
    user_default_ignore: Option<&[String]>,
) -> Result<Option<String>> {
    if let Some(contents) = read_ignore(root)? {
        return Ok(Some(contents));
    }
    match user_default_ignore {
        Some([]) => Ok(None),
        Some(patterns) => Ok(Some(patterns.join("\n"))),
        None => Ok(Some(crate::config::DEFAULT_IGNORE_PATTERNS.join("\n"))),
    }
}

pub(crate) fn is_path_excluded(
    root: &Path,
    target: &Path,
    user_default_ignore: Option<&[String]>,
) -> Result<bool> {
    let Ok(relative) = target.strip_prefix(root) else {
        return Ok(false);
    };
    if relative.as_os_str().is_empty() {
        return Ok(false);
    }
    let Some(contents) = effective_ignore(root, user_default_ignore)? else {
        return Ok(false);
    };
    let matcher = build_matcher(root, &contents)?;
    if matcher.is_empty() {
        return Ok(false);
    }
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if matcher.matched(&current, true).is_ignore() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn build_matcher(root: &Path, contents: &str) -> Result<ignore::gitignore::Gitignore> {
    let mut builder = GitignoreBuilder::new(root);
    let contents = contents.trim_start_matches('\u{feff}');
    for (line, pattern) in contents.lines().enumerate() {
        builder
            .add_line(None, pattern)
            .with_context(|| format!(".rbuildignore line {}", line + 1))?;
    }
    builder.build().context("parse .rbuildignore")
}

pub(crate) fn excluded_paths(root: &Path, contents: Option<&str>) -> Result<Vec<ExcludedPath>> {
    let Some(contents) = contents else {
        return Ok(Vec::new());
    };
    let matcher = build_matcher(root, contents)?;
    if matcher.is_empty() {
        return Ok(Vec::new());
    }

    let mut excluded = Vec::new();
    let mut walk = WalkDir::new(root).min_depth(1).into_iter();
    while let Some(entry) = walk.next() {
        let entry = entry.with_context(|| format!("scan {}", root.display()))?;
        let directory = entry.file_type().is_dir();
        if matcher.matched(entry.path(), directory).is_ignore() {
            let relative = entry.path().strip_prefix(root)?;
            excluded.push(ExcludedPath {
                path: relative.as_os_str().as_bytes().to_vec(),
                directory,
            });
            if directory {
                walk.skip_current_dir();
            }
        }
    }
    Ok(excluded)
}

pub(crate) fn upload(project: &Project, local_excludes: &[ExcludedPath]) -> Result<()> {
    let mut rules = Vec::new();
    for excluded in local_excludes {
        add_rule(&mut rules, b'H', &excluded.path, excluded.directory)?;
    }

    let mut command = rsync(project, false)?;
    command.arg("--delete-before");
    if !rules.is_empty() {
        command.arg("--filter=merge -");
    }
    command
        .arg("--")
        .arg(project.root.join(""))
        .arg("rbuild-remote:./");
    transfer(command, &rules, "source sync")
}

pub(crate) fn download(project: &Project, files: &[String]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    // Remote builds are independent. Only publishing to the same local checkout
    // needs serialization, so two rsync receivers cannot interleave artifacts.
    let destination = fs::File::open(&project.root).context("open collection destination")?;
    loop {
        if unsafe { libc::flock(destination.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error).context("lock local collection destination");
        }
    }
    let mut paths = Vec::new();
    for file in files {
        validate_relative(file.as_bytes())?;
        paths.extend_from_slice(b"./");
        paths.extend_from_slice(file.as_bytes());
        paths.push(0);
    }
    let mut command = rsync(project, true)?;
    command
        .arg("--files-from=-")
        .arg("--")
        .arg("rbuild-remote:./")
        .arg(project.root.join(""));
    transfer(command, &paths, "collection")
}

fn rsync(project: &Project, preserve_times: bool) -> Result<Command> {
    let mut command = Command::new("rsync");
    // macOS's openrsync and GNU rsync quote remote arguments differently.
    // Keep rsync's remote path fixed and quote the remote directory ourselves.
    // Uploads omit -t so fresh workspace files take nanosecond timestamps from
    // the remote worker's clock, avoiding cross-host clock skew and 1-second
    // openrsync mtime truncation against shared native build caches. Downloads
    // use -c (--checksum) so page-aligned binaries rebuilt within the same
    // whole second are never skipped by rsync's size+mtime quick check. Both
    // directions enable -z (--compress) to reduce transfer time over slower
    // network links.
    let flags = if preserve_times { "-rlptcz0" } else { "-rlpz0" };
    let remote_shell =
        "sh -c 'shift; exec ssh -T -- \"$RBUILD_RSYNC_HOST\" \"$RBUILD_RSYNC_PREFIX $*\"' --";
    command
        .args([flags, "-e", remote_shell])
        .env("RBUILD_RSYNC_HOST", &project.config.remote.host)
        .env(
            "RBUILD_RSYNC_PREFIX",
            format!(
                "cd {} && exec",
                shell_quote(
                    project
                        .config
                        .remote
                        .root
                        .as_deref()
                        .context("missing prepared workspace")?
                )
            ),
        );
    Ok(command)
}

fn transfer(mut command: Command, input: &[u8], phase: &str) -> Result<()> {
    let mut child = command
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .spawn()
        .with_context(|| format!("start rsync for {phase}"))?;
    let sent = if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)
    } else {
        Ok(())
    };
    let status = child
        .wait()
        .with_context(|| format!("wait for rsync during {phase}"))?;
    ensure!(status.success(), "{phase} failed ({status})");
    sent.with_context(|| format!("write rsync file list for {phase}"))
}

fn validate_relative(path: &[u8]) -> Result<()> {
    ensure!(
        !path.contains(&0)
            && !path
                .split(|byte| *byte == b'/')
                .any(|component| matches!(component, b"" | b"." | b"..")),
        "invalid project-relative transfer path {:?}",
        OsStr::from_bytes(path)
    );
    Ok(())
}

fn add_rule(rules: &mut Vec<u8>, action: u8, path: &[u8], directory: bool) -> Result<()> {
    validate_relative(path)?;
    rules.extend_from_slice(&[action, b' ', b'/']);
    let wildcard = path.iter().any(|byte| matches!(byte, b'*' | b'?' | b'['));
    for byte in path {
        match byte {
            b'*' => rules.extend_from_slice(b"[*]"),
            b'?' => rules.extend_from_slice(b"[?]"),
            b'[' => rules.extend_from_slice(b"[[]"),
            b'\\' if wildcard => rules.extend_from_slice(b"\\\\"),
            _ => rules.push(*byte),
        }
    }
    if directory {
        rules.push(b'/');
    }
    rules.push(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn exclusions_apply_in_order_and_do_not_follow_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        fs::create_dir_all(path.join("a/skip")).unwrap();
        fs::write(path.join("a/skip/keep.txt"), "").unwrap();
        fs::write(path.join("other.txt"), "").unwrap();
        fs::write(path.join("keep.txt"), "").unwrap();
        symlink(path.join("a/skip"), path.join("skip")).unwrap();
        let mut excluded =
            excluded_paths(path, Some("*.txt\n!keep.txt\nskip/\n!a/skip/keep.txt")).unwrap();
        excluded.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(excluded.len(), 2);
        assert_eq!(excluded[0].path, b"a/skip");
        assert!(excluded[0].directory);
        assert_eq!(excluded[1].path, b"other.txt");
        assert!(!excluded[1].directory);
    }

    #[test]
    fn rsync_enables_compression_for_uploads_and_downloads() {
        let project = Project {
            root: std::path::PathBuf::from("/tmp/project"),
            config: crate::config::ProjectConfig {
                remote: crate::config::RemoteConfig {
                    host: "example-host".to_string(),
                    root: Some("/remote/workspace".to_string()),
                    runner: "~/.local/bin/rbuild".to_string(),
                },
                env: Default::default(),
            },
        };
        let upload_args: Vec<_> = rsync(&project, false)
            .unwrap()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let download_args: Vec<_> = rsync(&project, true)
            .unwrap()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(upload_args.first().map(String::as_str), Some("-rlpz0"));
        assert_eq!(download_args.first().map(String::as_str), Some("-rlptcz0"));
    }
}
