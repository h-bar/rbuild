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
        let mut args = argv[1..].iter().map(String::as_str).peekable();
        if args.peek().is_some_and(|arg| arg.starts_with('+')) {
            args.next();
        }
        while let Some(arg) = args.next() {
            match arg {
                "build" | "b" => return definitions.commands.get("cargo build"),
                "check" | "c" => return definitions.commands.get("cargo check"),
                "test" | "t" => return definitions.commands.get("cargo test"),
                "run" | "r" => return definitions.commands.get("cargo run"),
                "--color" | "--config" | "-Z" | "-C" => {
                    args.next();
                }
                "--" => break,
                flag if flag.starts_with('-') => {}
                _ => break,
            }
        }
    }
    definitions.commands.get(executable)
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
}
