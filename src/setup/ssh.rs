//! SSH, remote file upload, path expansion, and local process helpers for `rbuild setup`.
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::client::sync::shell_quote;

pub(super) fn expand_remote(path: &str, home: &str) -> Result<String> {
    let expanded = if let Some(rest) = path.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        path.to_owned()
    };
    ensure!(
        expanded.starts_with('/')
            && expanded != "/"
            && !expanded.contains('\0')
            && !expanded.contains('\n'),
        "remote path must be absolute or start with ~/: {path:?}"
    );
    Ok(expanded)
}

pub(super) fn expand_local_tilde(path: &Path) -> Result<PathBuf> {
    if let Ok(rest) = path.strip_prefix("~") {
        let home = env::var("HOME").context("HOME environment variable is unset")?;
        return Ok(PathBuf::from(home).join(rest));
    }
    Ok(path.to_path_buf())
}

pub(super) fn probe_remote(host: &str) -> Result<(String, String)> {
    let output = ssh_capture(
        host,
        r#"printf "\nRBUILD_PROBE\t%s\t%s\n" "$(uname -s)" "$HOME""#,
    )?;
    parse_probe_output(&output)
}

fn parse_probe_output(stdout: &str) -> Result<(String, String)> {
    for line in stdout.lines().rev() {
        if let Some(rest) = line.strip_prefix("RBUILD_PROBE\t") {
            let mut parts = rest.splitn(2, '\t');
            let os = parts.next().unwrap_or("");
            let home = parts.next().unwrap_or("");
            if !os.is_empty() && !home.is_empty() {
                return Ok((os.to_owned(), home.to_owned()));
            }
        }
    }
    bail!("could not determine remote OS and HOME over SSH")
}

pub(super) fn upload_file(host: &str, local: &Path, remote: &str, checksum: &str) -> Result<()> {
    if remote_checksum_matches(host, remote, checksum)? {
        return Ok(());
    }
    let command = remote_upload_command(remote)?;
    let file = File::open(local).with_context(|| format!("open {}", local.display()))?;
    eprintln!("+ ssh -T -- {host} {}", shell_quote(&command));
    let status = Command::new("ssh")
        .args(["-T", "--", host, &command])
        .stdin(Stdio::from(file))
        .status()
        .with_context(|| format!("upload {} to {host}:{remote}", local.display()))?;
    ensure!(
        status.success(),
        "failed uploading {} to {host}:{remote}",
        local.display()
    );
    Ok(())
}

pub(super) fn upload_bytes(host: &str, bytes: &[u8], remote: &str, checksum: &str) -> Result<()> {
    if remote_checksum_matches(host, remote, checksum)? {
        return Ok(());
    }
    let command = remote_upload_command(remote)?;
    ssh_stream_stdin(host, &command, bytes)
}

fn remote_checksum_matches(host: &str, remote: &str, expected: &str) -> Result<bool> {
    let cmd = format!(
        "test ! -f {} || sha256sum {}",
        shell_quote(remote),
        shell_quote(remote)
    );
    let stdout = ssh_capture(host, &cmd)?;
    Ok(stdout.split_whitespace().next() == Some(expected))
}

fn remote_upload_command(remote: &str) -> Result<String> {
    let parent = Path::new(remote)
        .parent()
        .and_then(|p| p.to_str())
        .context("remote upload path must have a parent directory")?;
    let part = format!("{remote}.part");
    Ok(format!(
        "mkdir -p {} && cat > {} && mv {} {}",
        shell_quote(parent),
        shell_quote(&part),
        shell_quote(&part),
        shell_quote(remote)
    ))
}

pub(super) fn ssh_run(host: &str, command: &str, tty: bool) -> Result<()> {
    let flag = if tty { "-t" } else { "-T" };
    eprintln!("+ ssh {flag} -- {host} {}", shell_quote(command));
    let status = Command::new("ssh")
        .args([flag, "--", host, command])
        .status()
        .with_context(|| format!("run ssh against {host}"))?;
    ensure!(
        status.success(),
        "remote command failed on {host} ({status})"
    );
    Ok(())
}

fn ssh_capture(host: &str, command: &str) -> Result<String> {
    eprintln!("+ ssh -T -- {host} {}", shell_quote(command));
    let output = Command::new("ssh")
        .args(["-T", "--", host, command])
        .output()
        .with_context(|| format!("run ssh against {host}"))?;
    ensure_output(output, &format!("ssh {host}"))
}

pub(super) fn ssh_stream_stdin(host: &str, command: &str, input: &[u8]) -> Result<()> {
    eprintln!("+ ssh -T -- {host} {}", shell_quote(command));
    let mut child = Command::new("ssh")
        .args(["-T", "--", host, command])
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("start ssh against {host}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input).context("write to ssh stdin")?;
    }
    let status = child
        .wait()
        .with_context(|| format!("wait for ssh against {host}"))?;
    ensure!(
        status.success(),
        "remote command failed on {host} ({status})"
    );
    Ok(())
}

pub(super) fn run_checked(program: &str, args: &[&str]) -> Result<()> {
    let joined: Vec<String> = std::iter::once(program.to_owned())
        .chain(args.iter().map(|s| (*s).to_owned()))
        .collect();
    eprintln!("+ {}", shell_join(&joined));
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("start {program}"))?;
    ensure!(status.success(), "{program} failed ({status})");
    Ok(())
}

pub(super) fn capture(program: &str, args: &[&str]) -> Result<String> {
    let joined: Vec<String> = std::iter::once(program.to_owned())
        .chain(args.iter().map(|s| (*s).to_owned()))
        .collect();
    eprintln!("+ {}", shell_join(&joined));
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("start {program}"))?;
    Ok(ensure_output(output, program)?.trim().to_owned())
}

fn ensure_output(output: Output, label: &str) -> Result<String> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            bail!("{label} failed ({}): {}", output.status, stderr.trim());
        }
        bail!("{label} failed ({})", output.status);
    }
    String::from_utf8(output.stdout).with_context(|| format!("non-UTF-8 output from {label}"))
}

pub(super) fn which(tool: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(tool);
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

pub(super) fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(
                            b,
                            b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-' | b'_'
                        )
                })
            {
                arg.clone()
            } else {
                shell_quote(arg)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_probe_ignores_login_banners() {
        let output =
            "Welcome to Ubuntu!\nmotd warning\nRBUILD_PROBE\tLinux\t/home/test\ntrailing banner\n";
        let (os, home) = parse_probe_output(output).unwrap();
        assert_eq!(os, "Linux");
        assert_eq!(home, "/home/test");
    }

    #[test]
    fn remote_upload_command_quotes_special_characters() {
        let remote = "/remote/odd ' path/$(literal)/sdk.tar.gz";
        let cmd = remote_upload_command(remote).unwrap();
        assert!(cmd.contains(&shell_quote(remote)));
        assert!(cmd.contains(&shell_quote(&format!("{remote}.part"))));
    }
}
