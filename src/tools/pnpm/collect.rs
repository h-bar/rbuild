//! pnpm workspace output discovery, package manifest globbing, and path validation.
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;
use serde_json::Value;
use walkdir::WalkDir;

use super::Arguments;
use crate::paths::{
    canonicalize, path_string, require_within, resolve_output, validate_collected_path,
};
use crate::protocol::RunRequest;
use crate::tools::definitions::PnpmDefinition;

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

pub(super) struct OutputPattern {
    matcher: GlobMatcher,
    exclude: bool,
}

impl OutputPattern {
    pub(super) fn new(pattern: &str) -> Result<Self> {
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

    pub(super) fn matches(&self, relative: &Path) -> bool {
        relative.ancestors().any(|path| self.matcher.is_match(path))
    }
}

fn select(root: &Path, path: &Path, files: &mut BTreeSet<String>) -> Result<()> {
    files.insert(validate_collected_path(root, path)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::protocol::TerminalState;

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
        crate::tools::collection::collect(&request)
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
