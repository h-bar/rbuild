use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;

const BUILTIN_DEFINITIONS: &str = include_str!("../definitions/commands.toml");

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Environment {
    pub forward: Vec<String>,
    pub paths: Vec<String>,
    pub set: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Definitions {
    commands: BTreeMap<String, CommandDefinition>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandDefinition {
    pub cache: Option<CacheKind>,
    #[serde(default)]
    pub path_args: Vec<String>,
    #[serde(default)]
    pub env: Environment,
    #[serde(default)]
    pub collect: Vec<CollectionRule>,
    pub cargo: Option<CargoDefinition>,
    pub pnpm: Option<PnpmDefinition>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CacheKind {
    Cargo,
    Pnpm,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PnpmDefinition {
    pub outputs: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CargoDefinition {
    pub target_dir: String,
    pub default_profile: String,
    pub release_profile: String,
    pub release_flags: Vec<String>,
    pub profile_dirs: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CollectionRule {
    pub base: CollectionBase,
    pub patterns: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CollectionBase {
    Project,
    WorkingDirectory,
    CargoWorkspace,
    CargoOutput,
}

pub(crate) fn find(argv: &[String]) -> Option<&'static CommandDefinition> {
    static DEFINITIONS: OnceLock<Definitions> = OnceLock::new();
    let definitions = DEFINITIONS.get_or_init(|| {
        toml::from_str(BUILTIN_DEFINITIONS).expect("invalid built-in command definitions")
    });
    let executable = Path::new(argv.first()?).file_name()?.to_str()?;
    if executable == "cargo" {
        return match cargo_subcommand(argv)? {
            "build" | "b" => definitions.commands.get("cargo build"),
            "check" | "c" => definitions.commands.get("cargo check"),
            "test" | "t" => definitions.commands.get("cargo test"),
            "run" | "r" => definitions.commands.get("cargo run"),
            _ => None,
        };
    }
    definitions.commands.get(executable)
}

pub(crate) fn command_label(argv: &[String]) -> String {
    if let Some(subcommand) = cargo_subcommand(argv) {
        return format!("cargo {subcommand}");
    }
    argv.first().cloned().unwrap_or_default()
}

fn cargo_subcommand(argv: &[String]) -> Option<&str> {
    let executable = Path::new(argv.first()?).file_name()?.to_str()?;
    if executable != "cargo" {
        return None;
    }
    let mut args = argv[1..].iter().map(String::as_str).peekable();
    if args.peek().is_some_and(|arg| arg.starts_with('+')) {
        args.next();
    }
    while let Some(arg) = args.next() {
        match arg {
            "--color" | "--config" | "-Z" | "-C" => {
                args.next();
            }
            "--" => return None,
            flag if flag.starts_with('-') => {}
            subcommand => return Some(subcommand),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_cargo_build_definition_is_selected_by_subcommand() {
        for args in [
            &["cargo", "build"][..],
            &["/remote/bin/cargo", "+stable", "--quiet", "b"][..],
            &["cargo", "--config", "build.jobs=2", "build"][..],
            &["cargo", "-C", "crates/api", "build"][..],
            &["cargo", "-Ccrates/api", "c"][..],
        ] {
            let args: Vec<_> = args.iter().map(ToString::to_string).collect();
            assert!(find(&args).is_some());
        }
        for args in [["cargo", "doc"], ["rsync", "build"], ["cargo", "--"]] {
            assert!(find(&args.map(str::to_owned)).is_none());
        }
    }

    #[test]
    fn command_label_includes_cargo_subcommand_without_leaking_arguments() {
        assert_eq!(
            command_label(&["cargo", "fmt", "--check"].map(str::to_owned)),
            "cargo fmt"
        );
        assert_eq!(
            command_label(
                &[
                    "/usr/bin/cargo",
                    "+nightly",
                    "-C",
                    "crates/a",
                    "clippy",
                    "--all-targets",
                ]
                .map(str::to_owned)
            ),
            "cargo clippy"
        );
        assert_eq!(
            command_label(&["cargo", "--version"].map(str::to_owned)),
            "cargo"
        );
        assert_eq!(
            command_label(&["./script.sh", "--secret", "value"].map(str::to_owned)),
            "./script.sh"
        );
    }
}
