//! pnpm owns workspace/filter selection and all cache configuration. These
//! rules only translate known project paths and collect declared package outputs.
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;
use serde_json::Value;
use walkdir::WalkDir;

use crate::definitions::PnpmDefinition;
use crate::paths::{
    canonicalize, map_value, path_string, require_within, resolve_output, validate_collected_path,
};
use crate::protocol::RunRequest;

struct OptionValue {
    name: String,
    index: usize,
    // Offset past `--name=` or `-C` for an attached value; zero for a separate value.
    offset: usize,
}

#[derive(Default)]
struct Arguments {
    command: String,
    script: Option<String>,
    options: Vec<OptionValue>,
    operands: Vec<usize>,
    flags: Vec<String>,
    help: bool,
}

impl Arguments {
    fn parse(argv: &[String]) -> Self {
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

    fn value<'a>(&self, argv: &'a [String], name: &str) -> Option<&'a str> {
        self.options
            .iter()
            .rev()
            .find(|option| option.name == name)
            .map(|option| &argv[option.index][option.offset..])
    }

    fn directory(&self, argv: &[String], cwd: &Path) -> PathBuf {
        self.options
            .iter()
            .rev()
            .find(|option| matches!(option.name.as_str(), "--dir" | "-C"))
            .map(|option| cwd.join(&argv[option.index][option.offset..]))
            .unwrap_or_else(|| cwd.to_owned())
    }

    fn collects(&self) -> bool {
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

pub(crate) fn map_args(
    argv: &mut [String],
    options: &[String],
    local: &Path,
    remote: &Path,
) -> Result<()> {
    let parsed = Arguments::parse(argv);
    for option in parsed.options {
        let filter = matches!(option.name.as_str(), "--filter" | "--filter-prod" | "-F");
        if options.contains(&option.name) || filter {
            let value = &argv[option.index];
            let mapped = if filter {
                map_filter(&value[option.offset..], local, remote)?
            } else {
                map_value(&value[option.offset..], local, remote)?
            };
            argv[option.index] = format!("{}{}", &value[..option.offset], mapped);
        }
    }
    if matches!(
        parsed.command.as_str(),
        "deploy" | "add" | "link" | "ln" | "pack" | "patch-commit"
    ) {
        for index in parsed.operands {
            let value = &argv[index];
            let prefix = ["file:", "link:"]
                .into_iter()
                .find(|prefix| value.starts_with(prefix))
                .unwrap_or("");
            argv[index] = format!(
                "{prefix}{}",
                map_value(&value[prefix.len()..], local, remote)?
            );
        }
    }
    Ok(())
}

fn map_filter(value: &str, local: &Path, remote: &Path) -> Result<String> {
    if let Some(start) = value.find('{')
        && let Some(end) = value[start + 1..].find('}')
    {
        let end = start + 1 + end;
        return Ok(format!(
            "{}{}{}",
            &value[..=start],
            map_value(&value[start + 1..end], local, remote)?,
            &value[end..]
        ));
    }
    let suffix = value.strip_prefix('!').unwrap_or(value);
    let suffix = suffix.strip_prefix("...").unwrap_or(suffix);
    let suffix = suffix.strip_prefix('^').unwrap_or(suffix);
    Ok(format!(
        "{}{}",
        &value[..value.len() - suffix.len()],
        map_value(suffix, local, remote)?
    ))
}

pub(crate) fn collect(request: &RunRequest, definition: &PnpmDefinition) -> Result<Vec<String>> {
    let args = Arguments::parse(&request.argv);
    if !args.collects() {
        return Ok(Vec::new());
    }
    let root = canonicalize(Path::new(&request.root))?;
    let cwd = working_directory(&root, request, &args)?;
    let entries = project_files(&root)?;
    let mut files = BTreeSet::new();
    let manifests = package_manifests(&root, &cwd, &entries, &args, &request.argv)?;
    for manifest in &manifests {
        let package = manifest.parent().context("package directory")?;
        select(&root, manifest, &mut files)?;
        let metadata: Value = serde_json::from_slice(&fs::read(manifest)?)
            .with_context(|| format!("parse {}", manifest.display()))?;
        let mut patterns = definition.outputs.clone();
        let mut entrypoints = Vec::new();
        for key in ["main", "module", "types", "typings", "bin", "exports"] {
            if let Some(value) = metadata.get(key) {
                declared_paths(value, &mut entrypoints);
            }
        }
        patterns.extend(entrypoints.into_iter().filter(|path| {
            let trimmed = path.trim().trim_start_matches('/');
            !trimmed.is_empty()
                && !Path::new(trimmed)
                    .components()
                    .all(|part| matches!(part, Component::CurDir))
        }));
        if let Some(declared) = metadata.get("files").and_then(Value::as_array) {
            patterns.extend(
                declared
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|path| !path.trim().is_empty())
                    .map(str::to_owned),
            );
        }
        // pnpm mutates manifests/lockfiles for install/add/update/remove, and
        // scripts can do so too. Include native metadata when present.
        let patterns = patterns
            .iter()
            .map(|pattern| OutputPattern::new(pattern))
            .collect::<Result<Vec<_>>>()?;
        for path in &entries {
            if let Ok(relative) = path.strip_prefix(package) {
                let mut included = false;
                for pattern in &patterns {
                    if pattern.matches(relative) {
                        included = !pattern.exclude;
                    }
                }
                if included {
                    select(&root, path, &mut files)?;
                }
            }
        }
    }
    for path in &entries {
        let native_metadata = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name == "pnpm-workspace.yaml"
                    || name == "pnpm-lock.yaml"
                    || (name.starts_with("pnpm-lock.") && name.ends_with(".yaml"))
            });
        if native_metadata {
            select(&root, path, &mut files)?;
        }
    }
    if let Some(dir) = args.value(&request.argv, "--lockfile-dir") {
        let path = resolve_output(&cwd.join(dir).join("pnpm-lock.yaml"))?;
        require_within(&path, &root)?;
        if path.exists() {
            select(&root, &path, &mut files)?;
        }
    }
    if args.command == "pack" {
        if let Some(dir) = args.value(&request.argv, "--pack-destination") {
            let dir = resolve_output(&cwd.join(dir))?;
            require_within(&dir, &root)?;
            for path in &entries {
                if path.parent() == Some(dir.as_path())
                    && path.extension().is_some_and(|extension| extension == "tgz")
                {
                    select(&root, path, &mut files)?;
                }
            }
        }
        if let Some(out) = args.value(&request.argv, "--out") {
            let out = resolve_output(&cwd.join(out))?;
            require_within(&out, &root)?;
            let pattern = OutputPattern::new(
                &path_string(out.strip_prefix(&root)?)?
                    .replace("%s", "*")
                    .replace("%v", "*"),
            )?;
            for path in &entries {
                if pattern.matches(path.strip_prefix(&root)?) {
                    select(&root, path, &mut files)?;
                }
            }
        }
    }
    if args.command == "deploy" {
        for index in args.operands {
            let dir = canonicalize(&cwd.join(&request.argv[index]))?;
            require_within(&dir, &root)?;
            // A deploy directory intentionally includes its portable dependencies.
            for entry in WalkDir::new(&dir).follow_links(false) {
                let entry = entry?;
                if !entry.file_type().is_dir() {
                    select(&root, entry.path(), &mut files)?;
                }
            }
        }
    }
    Ok(files.into_iter().collect())
}

pub(crate) fn validate(request: &RunRequest) -> Result<()> {
    let args = Arguments::parse(&request.argv);
    if !args.collects() {
        return Ok(());
    }
    let root = canonicalize(Path::new(&request.root))?;
    let cwd = working_directory(&root, request, &args)?;
    for name in [
        "--modules-dir",
        "--lockfile-dir",
        "--pack-destination",
        "--out",
    ] {
        if let Some(value) = args.value(&request.argv, name) {
            require_within(&resolve_output(&cwd.join(value))?, &root).with_context(|| {
                format!("pnpm {name} must stay inside this invocation's workspace")
            })?;
        }
    }
    if args.command == "deploy" {
        for index in args.operands {
            require_within(&resolve_output(&cwd.join(&request.argv[index]))?, &root)
                .context("pnpm deployment must stay inside this invocation's workspace")?;
        }
    }
    // Do not treat --store-dir or a global virtual store as final outputs.
    // Their paths and concurrency are governed by pnpm's native configuration.
    Ok(())
}

fn working_directory(root: &Path, request: &RunRequest, args: &Arguments) -> Result<PathBuf> {
    let cwd = canonicalize(&args.directory(&request.argv, Path::new(&request.cwd)))?;
    require_within(&cwd, root)
        .context("pnpm working directory must stay inside this invocation's workspace")?;
    if args
        .flags
        .iter()
        .any(|flag| flag == "-w" || flag == "--workspace-root")
    {
        return Ok(cwd
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .find(|dir| dir.join("pnpm-workspace.yaml").is_file())
            .unwrap_or(&cwd)
            .to_owned());
    }
    Ok(cwd)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Workspace {
    #[serde(default)]
    packages: Vec<String>,
}

fn package_manifests(
    root: &Path,
    cwd: &Path,
    entries: &[PathBuf],
    args: &Arguments,
    argv: &[String],
) -> Result<Vec<PathBuf>> {
    let ignore_workspace = args.flags.iter().any(|arg| arg == "--ignore-workspace");
    let workspace = (!ignore_workspace)
        .then(|| {
            cwd.ancestors()
                .take_while(|dir| dir.starts_with(root))
                .find(|dir| dir.join("pnpm-workspace.yaml").is_file())
        })
        .flatten();
    let Some(workspace) = workspace else {
        return Ok(cwd
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .find(|dir| dir.join("package.json").is_file())
            .map(|dir| vec![dir.join("package.json")])
            .unwrap_or_default());
    };
    let config = workspace.join("pnpm-workspace.yaml");
    require_within(&canonicalize(&config)?, root)?;
    let settings: Option<Workspace> = serde_yaml_ng::from_slice(&fs::read(&config)?)
        .with_context(|| format!("parse {}", config.display()))?;
    let overrides: Vec<_> = args
        .options
        .iter()
        .filter(|option| option.name == "--workspace-packages")
        .map(|option| argv[option.index][option.offset..].to_owned())
        .collect();
    let patterns = if overrides.is_empty() {
        settings.unwrap_or_default().packages
    } else {
        overrides
    };
    let patterns = patterns
        .iter()
        .map(|pattern| OutputPattern::new(pattern))
        .collect::<Result<Vec<_>>>()?;
    let mut manifests = Vec::new();
    for path in entries
        .iter()
        .filter(|path| path.file_name().is_some_and(|name| name == "package.json"))
    {
        let package = path.parent().context("package directory")?;
        let Ok(relative) = package.strip_prefix(workspace) else {
            continue;
        };
        let included = patterns
            .iter()
            .any(|pattern| !pattern.exclude && pattern.matcher.is_match(relative));
        let excluded = patterns
            .iter()
            .any(|pattern| pattern.exclude && pattern.matcher.is_match(relative));
        if relative.as_os_str().is_empty() || (included && !excluded) {
            manifests.push(path.clone());
        }
    }
    Ok(manifests)
}

fn project_files(root: &Path) -> Result<Vec<PathBuf>> {
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || !matches!(
                    entry.file_name().to_str(),
                    Some("node_modules" | ".git" | ".rbuild" | ".pnpm-store")
                )
        })
        .filter_map(|entry| match entry {
            Ok(entry) if entry.file_type().is_dir() => None,
            Ok(entry) => Some(Ok(entry.into_path())),
            Err(error) => Some(Err(error.into())),
        })
        .collect()
}

fn declared_paths(value: &Value, patterns: &mut Vec<String>) {
    match value {
        Value::String(path) => patterns.push(path.clone()),
        Value::Array(values) => values
            .iter()
            .for_each(|value| declared_paths(value, patterns)),
        Value::Object(values) => values
            .values()
            .for_each(|value| declared_paths(value, patterns)),
        _ => {}
    }
}

struct OutputPattern {
    matcher: GlobMatcher,
    exclude: bool,
}

impl OutputPattern {
    fn new(pattern: &str) -> Result<Self> {
        ensure!(
            !["@(", "+(", "?(", "*(", "!("]
                .iter()
                .any(|syntax| pattern.contains(syntax)),
            "pnpm collection does not support extglob pattern {pattern:?}; use ordinary globs or explicit output directories"
        );
        let exclude = pattern.starts_with('!');
        let raw = pattern.strip_prefix('!').unwrap_or(pattern);
        ensure!(
            !raw.is_empty(),
            "pnpm package output must stay within its package: {pattern:?}"
        );
        // Leading '/' in package.json "files" and workspace globs anchors to the package root.
        let rooted = raw.trim_start_matches('/');
        let mut normalized = PathBuf::new();
        for part in Path::new(rooted).components() {
            match part {
                Component::Normal(value) => normalized.push(value),
                Component::CurDir => {}
                Component::ParentDir if normalized.pop() => {}
                _ => anyhow::bail!("pnpm package output must stay within its package: {pattern:?}"),
            }
        }
        let normalized = path_string(&normalized)?;
        let matcher = GlobBuilder::new(if normalized.is_empty() {
            "**"
        } else {
            &normalized
        })
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .with_context(|| format!("unsupported pnpm package output pattern {pattern:?}"))?
        .compile_matcher();
        Ok(Self { matcher, exclude })
    }

    fn matches(&self, relative: &Path) -> bool {
        relative.ancestors().any(|path| self.matcher.is_match(path))
    }
}

fn select(root: &Path, path: &Path, files: &mut BTreeSet<String>) -> Result<()> {
    files.insert(validate_collected_path(root, path)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TerminalState;
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn write(root: &Path, path: &str, contents: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn collected(root: &Path, cwd: &Path, argv: &[&str]) -> Result<Vec<String>> {
        let request = RunRequest {
            root: path_string(root)?,
            cache_root: None,
            client_target: None,
            cwd: path_string(cwd)?,
            argv: strings(argv),
            env: BTreeMap::new(),
            terminal: TerminalState::default(),
            cargo_run: None,
        };
        crate::collection::collect(&request)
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
                map_args(&mut argv, &paths, Path::new("/local"), Path::new("/remote")).unwrap();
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
        map_args(&mut argv, &paths, Path::new("/local"), Path::new("/remote")).unwrap();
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
        map_args(&mut argv, &[], Path::new("/local"), Path::new("/remote")).unwrap();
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
    fn collects_workspace_outputs_metadata_and_package_declared_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        write(&root, "package.json", r#"{"private":true}"#);
        write(
            &root,
            "pnpm-workspace.yaml",
            "packages: ['packages/*', '!packages/excluded']\n",
        );
        write(&root, "pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        write(
            &root,
            "packages/api/package.json",
            r#"{"main":"./generated/index.js","types":"generated/index.d.ts","exports":{".":{"import":"./generated/index.js"}},"files":["assets/**","!assets/private/**"]}"#,
        );
        for path in [
            "packages/api/dist/app.js",
            "packages/api/generated/index.js",
            "packages/api/generated/index.d.ts",
            "packages/api/assets/icon.svg",
            "packages/api/assets/private/key",
            "packages/api/node_modules/dep/dist/app.js",
            "packages/excluded/dist/stale.js",
        ] {
            write(&root, path, "output");
        }
        // Generated manifests must not become workspace packages themselves.
        write(
            &root,
            "packages/api/dist/package.json",
            r#"{"main":"../not-a-workspace-member"}"#,
        );
        write(&root, "packages/excluded/package.json", "{}");
        assert_eq!(
            collected(&root, &root.join("packages/api"), &["pnpm", "-r", "build"]).unwrap(),
            strings(&[
                "package.json",
                "packages/api/assets/icon.svg",
                "packages/api/dist/app.js",
                "packages/api/dist/package.json",
                "packages/api/generated/index.d.ts",
                "packages/api/generated/index.js",
                "packages/api/package.json",
                "pnpm-lock.yaml",
                "pnpm-workspace.yaml",
            ])
        );
    }

    #[test]
    fn optional_outputs_and_help_do_not_fail_but_escapes_do() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        write(&root, "package.json", "{}");
        assert_eq!(
            collected(&root, &root, &["pnpm", "build"]).unwrap(),
            ["package.json"]
        );
        assert!(
            collected(&root, &root, &["pnpm", "install"])
                .unwrap()
                .is_empty()
        );
        assert!(
            collected(&root, &root, &["pnpm", "--help"])
                .unwrap()
                .is_empty()
        );
        assert!(
            collected(&root, &root, &["pnpm", "config", "get", "store-dir"])
                .unwrap()
                .is_empty()
        );
        let external = tempfile::tempdir().unwrap();
        write(external.path(), "result", "outside");
        symlink(external.path().join("result"), root.join("dist")).unwrap();
        assert!(
            collected(&root, &root, &["pnpm", "build"])
                .unwrap_err()
                .to_string()
                .contains("outside the project root")
        );
        fs::remove_file(root.join("dist")).unwrap();
        write(&root, "package.json", r#"{"files":["../escape"]}"#);
        assert!(
            collected(&root, &root, &["pnpm", "build"])
                .unwrap_err()
                .to_string()
                .contains("within its package")
        );
        write(&root, "package.json", r#"{"files":["/../escape"]}"#);
        assert!(
            collected(&root, &root, &["pnpm", "build"])
                .unwrap_err()
                .to_string()
                .contains("within its package")
        );

        // Empty or "." entrypoints must not fail or expand to whole-package "**",
        // while package-root-anchored "/..." entries in "files" must work.
        write(&root, "secret.env", "do-not-collect");
        write(&root, "custom/public.js", "collect");
        write(&root, "custom/private/key.js", "exclude");
        write(
            &root,
            "package.json",
            r#"{"main":"","types":".","exports":{".":"./"},"files":["/custom","!/custom/private",""]}"#,
        );
        assert_eq!(
            collected(&root, &root, &["pnpm", "build"]).unwrap(),
            ["custom/public.js", "package.json"]
        );
    }

    #[test]
    fn pack_and_deploy_collect_explicit_destinations() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        write(&root, "package.json", "{}");
        write(&root, "archives/api-1.0.0.tgz", "archive");
        write(&root, "deployment/app.js", "app");
        write(&root, "deployment/node_modules/dep/index.js", "dependency");
        assert_eq!(
            collected(
                &root,
                &root,
                &["pnpm", "pack", "--pack-destination", "archives"]
            )
            .unwrap(),
            ["archives/api-1.0.0.tgz", "package.json"]
        );
        assert_eq!(
            collected(
                &root,
                &root,
                &["pnpm", "pack", "--out", "archives/%s-%v.tgz"]
            )
            .unwrap(),
            ["archives/api-1.0.0.tgz", "package.json"]
        );
        assert_eq!(
            collected(&root, &root, &["pnpm", "deploy", "deployment"]).unwrap(),
            [
                "deployment/app.js",
                "deployment/node_modules/dep/index.js",
                "package.json"
            ]
        );
    }
}
