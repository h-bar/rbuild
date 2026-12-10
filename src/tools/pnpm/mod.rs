//! pnpm owns workspace/filter selection and all cache configuration. These
//! rules only translate known project paths and collect declared package outputs.
mod collect;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::paths::map_value_from;

pub(crate) use collect::{collect, validate};

pub(super) struct OptionValue {
    pub name: String,
    pub index: usize,
    // Offset past `--name=` or `-C` for an attached value; zero for a separate value.
    pub offset: usize,
}

#[derive(Default)]
pub(super) struct Arguments {
    pub command: String,
    pub script: Option<String>,
    pub options: Vec<OptionValue>,
    pub operands: Vec<usize>,
    pub flags: Vec<String>,
    pub help: bool,
}

impl Arguments {
    pub(super) fn parse(argv: &[String]) -> Self {
        let mut parsed = Self::default();
        let mut index = 1;
        while index < argv.len() {
            let arg = &argv[index];
            if arg == "--" {
                if matches!(
                    parsed.command.as_str(),
                    "deploy" | "pack" | "add" | "link" | "ln" | "patch-commit"
                ) {
                    parsed.operands.extend(index + 1..argv.len());
                }
                break;
            }
            if arg.starts_with('-') {
                parsed.flags.push(arg.clone());
                parsed.help |= matches!(arg.as_str(), "--help" | "-h" | "--version" | "-v");
                if let Some((name, _)) = arg.split_once('=') {
                    parsed.options.push(OptionValue {
                        name: name.to_owned(),
                        index,
                        offset: name.len() + 1,
                    });
                } else if (arg.starts_with("-C") || arg.starts_with("-F")) && arg.len() > 2 {
                    parsed.options.push(OptionValue {
                        name: arg[..2].to_owned(),
                        index,
                        offset: 2,
                    });
                } else if (takes_value(arg) || (arg == "-p" && parsed.command == "dlx"))
                    && index + 1 < argv.len()
                    && argv[index + 1] != "--"
                {
                    parsed.options.push(OptionValue {
                        name: arg.clone(),
                        index: index + 1,
                        offset: 0,
                    });
                    index += 1;
                }
            } else if parsed.command.is_empty() {
                parsed.command = arg.clone();
                // Shorthand scripts, test/start, and their arguments are opaque.
                if !builtin(arg) {
                    break;
                }
            } else if matches!(
                parsed.command.as_str(),
                "run" | "run-script" | "exec" | "dlx"
            ) {
                parsed.script = Some(arg.clone());
                // Options after the script/executable name belong to that program,
                // even without a `--` separator.
                break;
            } else {
                parsed.operands.push(index);
            }
            index += 1;
        }
        parsed
    }

    pub(super) fn value<'a>(&self, argv: &'a [String], name: &str) -> Option<&'a str> {
        self.options
            .iter()
            .rev()
            .find(|option| option.name == name)
            .map(|option| &argv[option.index][option.offset..])
    }

    pub(super) fn directory(&self, argv: &[String], cwd: &Path) -> PathBuf {
        self.options
            .iter()
            .rev()
            .find(|option| matches!(option.name.as_str(), "--dir" | "-C"))
            .map(|option| cwd.join(&argv[option.index][option.offset..]))
            .unwrap_or_else(|| cwd.to_owned())
    }

    pub(super) fn collects(&self) -> bool {
        !self.help
            && !self.command.is_empty()
            && !matches!(
                self.command.as_str(),
                "help"
                    | "config"
                    | "store"
                    | "list"
                    | "ls"
                    | "ll"
                    | "la"
                    | "why"
                    | "outdated"
                    | "audit"
                    | "root"
                    | "bin"
                    | "env"
                    | "setup"
                    | "completion"
                    | "completions"
                    | "server"
                    | "login"
                    | "logout"
                    | "whoami"
                    | "view"
                    | "info"
                    | "publish"
                    | "pm"
            )
    }
}

fn builtin(command: &str) -> bool {
    matches!(
        command,
        "run"
            | "run-script"
            | "exec"
            | "dlx"
            | "install"
            | "i"
            | "add"
            | "remove"
            | "rm"
            | "uninstall"
            | "un"
            | "update"
            | "up"
            | "upgrade"
            | "import"
            | "dedupe"
            | "rebuild"
            | "rb"
            | "prune"
            | "fetch"
            | "pack"
            | "deploy"
            | "link"
            | "ln"
            | "unlink"
            | "patch"
            | "patch-commit"
            | "patch-remove"
            | "approve-builds"
            | "ignored-builds"
            | "help"
            | "config"
            | "store"
            | "list"
            | "ls"
            | "ll"
            | "la"
            | "why"
            | "outdated"
            | "audit"
            | "root"
            | "bin"
            | "env"
            | "setup"
            | "completion"
            | "completions"
            | "server"
            | "login"
            | "logout"
            | "whoami"
            | "view"
            | "info"
            | "publish"
            | "pm"
    )
}

fn takes_value(option: &str) -> bool {
    matches!(
        option,
        "-C" | "--dir"
            | "-F"
            | "--filter"
            | "--filter-prod"
            | "--store-dir"
            | "--cache-dir"
            | "--state-dir"
            | "--global-dir"
            | "--global-bin-dir"
            | "--virtual-store-dir"
            | "--modules-dir"
            | "--lockfile-dir"
            | "--pack-destination"
            | "--out"
            | "--pack-gzip-level"
            | "--env-file"
            | "--allow-build"
            | "--package"
            | "--userconfig"
            | "--npmrc-auth-file"
            | "--config"
            | "--registry"
            | "--reporter"
            | "--loglevel"
            | "--workspace-concurrency"
            | "--child-concurrency"
            | "--network-concurrency"
            | "--resume-from"
            | "--workspace-packages"
            | "--test-pattern"
            | "--changed-files-ignore-pattern"
            | "--use-node-version"
            | "--node-version"
            | "--node-linker"
            | "--package-import-method"
            | "--resolution-mode"
            | "--depth"
            | "--tag"
            | "--access"
            | "--otp"
            | "--cpu"
            | "--os"
            | "--libc"
            | "--patches-dir"
            | "--edit-dir"
            | "--proxy"
            | "--https-proxy"
            | "--noproxy"
            | "--local-address"
    )
}

pub(crate) fn is_supported(argv: &[String]) -> bool {
    let parsed = Arguments::parse(argv);
    if parsed.help {
        return false;
    }
    match parsed.command.as_str() {
        "pack" | "deploy" => true,
        "run" | "run-script" => parsed.script.as_deref().is_some_and(is_build_script),
        command if !command.is_empty() && !builtin(command) => is_build_script(command),
        _ => false,
    }
}

pub(crate) fn command_label(argv: &[String]) -> Option<String> {
    let executable = Path::new(argv.first()?).file_name()?.to_str()?;
    if executable != "pnpm" {
        return None;
    }
    let parsed = Arguments::parse(argv);
    if parsed.command.is_empty() {
        return None;
    }
    if matches!(parsed.command.as_str(), "run" | "run-script")
        && let Some(script) = &parsed.script
    {
        return Some(format!("pnpm {} {script}", parsed.command));
    }
    Some(format!("pnpm {}", parsed.command))
}

fn is_build_script(name: &str) -> bool {
    matches!(name, "build" | "compile" | "bundle")
        || name
            .strip_prefix("build:")
            .is_some_and(|rest| !rest.is_empty())
        || name
            .strip_suffix(":build")
            .is_some_and(|rest| !rest.is_empty())
        || name
            .strip_prefix("compile:")
            .is_some_and(|rest| !rest.is_empty())
        || name
            .strip_prefix("bundle:")
            .is_some_and(|rest| !rest.is_empty())
}

pub(crate) fn invocation_target_dir(cwd: &Path, argv: &[String]) -> Result<Option<PathBuf>> {
    let Some(executable) = argv
        .first()
        .and_then(|arg| Path::new(arg).file_name())
        .and_then(|name| name.to_str())
    else {
        return Ok(None);
    };
    if executable != "pnpm" || !is_supported(argv) {
        return Ok(None);
    }
    let parsed = Arguments::parse(argv);
    let has_dir = parsed
        .options
        .iter()
        .any(|option| matches!(option.name.as_str(), "--dir" | "-C"));
    if !has_dir {
        return Ok(None);
    }
    let candidate = parsed.directory(argv, cwd);
    let resolved = fs::canonicalize(&candidate)
        .with_context(|| format!("resolve pnpm directory {}", candidate.display()))?;
    ensure!(
        resolved.is_dir(),
        "pnpm directory is not a directory: {}",
        resolved.display()
    );
    Ok(Some(resolved))
}

pub(crate) fn map_args(
    argv: &mut [String],
    options: &[String],
    local: &Path,
    remote: &Path,
    relative_base: Option<&Path>,
) -> Result<()> {
    let parsed = Arguments::parse(argv);
    let effective_base = relative_base.map(|base| parsed.directory(argv, base));
    for option in parsed.options {
        let filter = matches!(option.name.as_str(), "--filter" | "--filter-prod" | "-F");
        if options.contains(&option.name) || filter {
            let value = &argv[option.index];
            let mapped = if filter {
                map_filter(
                    &value[option.offset..],
                    effective_base.as_deref(),
                    local,
                    remote,
                )?
            } else {
                // Native pnpm resolves `--dir`, `-C`, and `--env-file` relative to the
                // invocation working directory rather than the `--dir`/`-C` directory.
                let base = if matches!(option.name.as_str(), "--dir" | "-C" | "--env-file") {
                    relative_base
                } else {
                    effective_base.as_deref()
                };
                map_value_from(&value[option.offset..], base, local, remote)?
            };
            argv[option.index] = format!("{}{}", &value[..option.offset], mapped);
        }
    }
    if matches!(
        parsed.command.as_str(),
        "deploy" | "add" | "link" | "ln" | "pack" | "patch-commit"
    ) {
        let operand_is_path = matches!(parsed.command.as_str(), "deploy" | "pack");
        for index in parsed.operands {
            let value = &argv[index];
            let prefix = ["file:", "link:"]
                .into_iter()
                .find(|prefix| value.starts_with(prefix))
                .unwrap_or("");
            let tail = &value[prefix.len()..];
            let base = if operand_is_path || !prefix.is_empty() || is_relative_path(tail) {
                effective_base.as_deref()
            } else {
                None
            };
            argv[index] = format!("{prefix}{}", map_value_from(tail, base, local, remote)?);
        }
    }
    Ok(())
}

fn map_filter(
    value: &str,
    effective_base: Option<&Path>,
    local: &Path,
    remote: &Path,
) -> Result<String> {
    if let Some(start) = value.find('{')
        && let Some(end) = value[start + 1..].find('}')
    {
        let end = start + 1 + end;
        return Ok(format!(
            "{}{}{}",
            &value[..=start],
            map_value_from(&value[start + 1..end], effective_base, local, remote)?,
            &value[end..]
        ));
    }
    let suffix = value.strip_prefix('!').unwrap_or(value);
    let suffix = suffix.strip_prefix("...").unwrap_or(suffix);
    let suffix = suffix.strip_prefix('^').unwrap_or(suffix);
    let base = is_relative_path(suffix).then_some(effective_base).flatten();
    Ok(format!(
        "{}{}",
        &value[..value.len() - suffix.len()],
        map_value_from(suffix, base, local, remote)?
    ))
}

fn is_relative_path(value: &str) -> bool {
    matches!(value, "." | "..") || value.starts_with("./") || value.starts_with("../")
}

#[cfg(test)]
mod tests {
    use super::collect::OutputPattern;
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn maps_only_pnpm_paths_before_the_script_or_executable() {
        let paths = strings(&["--dir", "-C", "--pack-destination"]);
        for tail in [
            strings(&["build", "--dir", "/local/keep"]),
            strings(&["run", "--filter", "build", "build", "--dir=/local/keep"]),
            strings(&["run", "--shell-emulator", "build", "--dir=/local/keep"]),
            strings(&["exec", "--filter=build", "node", "--dir", "/local/keep"]),
            strings(&["test", "--dir=/local/keep"]),
            strings(&["dlx", "--package=foo", "node", "-C/local/keep"]),
        ] {
            for prefix in [
                strings(&["--dir", "/local/app"]),
                strings(&["-C/local/app"]),
            ] {
                let mut argv = strings(&["pnpm", "--filter", "build"]);
                argv.extend(prefix);
                let tail_start = argv.len();
                argv.extend(tail.clone());
                map_args(
                    &mut argv,
                    &paths,
                    Path::new("/local"),
                    Path::new("/remote"),
                    None,
                )
                .unwrap();
                assert_eq!(&argv[tail_start..], tail);
                assert!(argv.iter().any(|arg| arg.contains("/remote/app")));
            }
        }
        let mut argv = strings(&[
            "pnpm",
            "pack",
            "--pack-destination=/local/tarballs",
            "--",
            "--dir",
            "/local/keep",
        ]);
        map_args(
            &mut argv,
            &paths,
            Path::new("/local"),
            Path::new("/remote"),
            None,
        )
        .unwrap();
        assert_eq!(
            argv,
            strings(&[
                "pnpm",
                "pack",
                "--pack-destination=/remote/tarballs",
                "--",
                "--dir",
                "/remote/keep"
            ])
        );
    }

    #[test]
    fn maps_directory_filters_and_local_package_operands_without_rewriting_names() {
        let mut argv = strings(&[
            "pnpm",
            "--filter",
            "!{./packages/*}...",
            "--filter=!{ /local/keep }",
            "--filter",
            "!{/local/packages/*}...",
            "--filter=...^/local/pkg",
            "-F@scope/name",
            "add",
            "file:/local/vendor/pkg.tgz",
            "named-dependency",
        ]);
        map_args(
            &mut argv,
            &[],
            Path::new("/local"),
            Path::new("/remote"),
            None,
        )
        .unwrap();
        assert_eq!(
            argv,
            strings(&[
                "pnpm",
                "--filter",
                "!{./packages/*}...",
                "--filter=!{ /local/keep }",
                "--filter",
                "!{/remote/packages/*}...",
                "--filter=...^/remote/pkg",
                "-F@scope/name",
                "add",
                "file:/remote/vendor/pkg.tgz",
                "named-dependency"
            ])
        );
        assert!(
            OutputPattern::new("./assets//images/../*")
                .unwrap()
                .matches(Path::new("assets/icon.svg"))
        );
        assert!(
            OutputPattern::new(".")
                .unwrap()
                .matches(Path::new("arbitrary/result"))
        );
        assert!(OutputPattern::new("../escape").is_err());
        assert!(OutputPattern::new("lib/!(*.test.js)").is_err());
    }

    #[test]
    fn maps_relative_pnpm_dir_env_file_filters_and_operands_when_cwd_is_outside_root() {
        let paths = strings(&[
            "--dir",
            "-C",
            "--env-file",
            "--pack-destination",
            "--out",
            "--lockfile-dir",
        ]);
        let mut argv = strings(&[
            "pnpm",
            "--dir",
            "target/web",
            "--env-file",
            "target/web/.env",
            "--filter",
            "{./packages/a}",
            "--filter",
            "../outside",
            "--filter",
            "build",
            "pack",
            "--pack-destination",
            "archives",
            ".",
        ]);
        map_args(
            &mut argv,
            &paths,
            Path::new("/parent/target/web"),
            Path::new("/remote"),
            Some(Path::new("/parent")),
        )
        .unwrap();
        assert_eq!(
            argv,
            strings(&[
                "pnpm",
                "--dir",
                "/remote",
                "--env-file",
                "/remote/.env",
                "--filter",
                "{/remote/packages/a}",
                "--filter",
                "/parent/target/web/../outside",
                "--filter",
                "build",
                "pack",
                "--pack-destination",
                "/remote/archives",
                "/remote",
            ])
        );
        assert!(
            invocation_target_dir(
                Path::new("/nonexistent-base"),
                &strings(&["pnpm", "--dir", "missing", "build"])
            )
            .is_err()
        );
    }
}
