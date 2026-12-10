use std::io::{self, Write};
use std::path::PathBuf;

use rbuild::client::{ClientOptions, ExecutionMode};

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Worker,
    Setup(Vec<String>),
    Run {
        options: ClientOptions,
        argv: Vec<String>,
    },
    Help(i32),
    Version,
}

fn main() {
    let args: Vec<String> = match std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect()
    {
        Ok(args) => args,
        Err(_) => {
            eprintln!("rbuild: command arguments must be valid UTF-8");
            std::process::exit(2);
        }
    };

    let code = match parse_cli(&args) {
        Ok(Action::Worker) => exit_code(rbuild::worker::run().map(|()| 0)),
        Ok(Action::Setup(rest)) => exit_code(rbuild::setup::run(&rest)),
        Ok(Action::Run { options, argv }) => exit_code(rbuild::client::run(argv, options)),
        Ok(Action::Help(code)) => {
            print_help();
            code
        }
        Ok(Action::Version) => {
            println!("{}", env!("RBUILD_VERSION_STRING"));
            0
        }
        Err(message) => {
            eprintln!("rbuild: {message}");
            2
        }
    };
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    std::process::exit(code);
}

fn exit_code(result: anyhow::Result<i32>) -> i32 {
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("rbuild: {error:#}");
            1
        }
    }
}

fn parse_cli(args: &[String]) -> Result<Action, String> {
    let mut mode: Option<ExecutionMode> = None;
    let mut host: Option<String> = None;
    let mut root: Option<PathBuf> = None;
    let mut saw_option = false;
    let mut saw_separator = false;
    let mut index = 0;

    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--" => {
                saw_separator = true;
                index += 1;
                break;
            }
            "--local" => {
                if mode == Some(ExecutionMode::Remote) {
                    return Err("--local and --remote cannot be used together".to_owned());
                }
                mode = Some(ExecutionMode::Local);
                saw_option = true;
                index += 1;
            }
            "--remote" => {
                if mode == Some(ExecutionMode::Local) {
                    return Err("--local and --remote cannot be used together".to_owned());
                }
                mode = Some(ExecutionMode::Remote);
                saw_option = true;
                index += 1;
            }
            "--host" => {
                let value = args
                    .get(index + 1)
                    .filter(|next| *next != "--")
                    .ok_or_else(|| "--host requires a value".to_owned())?;
                host = Some(value.clone());
                saw_option = true;
                index += 2;
            }
            "--root" => {
                let value = args
                    .get(index + 1)
                    .filter(|next| *next != "--")
                    .ok_or_else(|| "--root requires a value".to_owned())?;
                root = Some(PathBuf::from(value));
                saw_option = true;
                index += 2;
            }
            "--help" | "-h" => return Ok(Action::Help(0)),
            "--version" | "-V" => return Ok(Action::Version),
            flag if flag.starts_with("--host=") => {
                let value = &flag["--host=".len()..];
                if value.is_empty() {
                    return Err("--host requires a nonempty value".to_owned());
                }
                host = Some(value.to_owned());
                saw_option = true;
                index += 1;
            }
            flag if flag.starts_with("--root=") => {
                let value = &flag["--root=".len()..];
                if value.is_empty() {
                    return Err("--root requires a nonempty value".to_owned());
                }
                root = Some(PathBuf::from(value));
                saw_option = true;
                index += 1;
            }
            flag if flag.starts_with('-') => {
                return Err(format!(
                    "unknown option {flag:?} (use '--' before a program name starting with '-')"
                ));
            }
            _ => break,
        }
    }

    let rest = &args[index..];
    if rest.is_empty() {
        if !saw_option {
            return Ok(Action::Help(2));
        }
        return Err("missing command".to_owned());
    }

    if !saw_separator {
        if saw_option {
            if rest[0] == "setup" || (rest.len() == 1 && rest[0] == "worker") {
                return Err(format!(
                    "client options cannot be placed before the '{}' subcommand (use 'rbuild {} ...' or '-- {}' to run a program named '{}')",
                    rest[0], rest[0], rest[0], rest[0]
                ));
            }
        } else {
            if rest.len() == 1 && rest[0] == "worker" {
                return Ok(Action::Worker);
            }
            if rest[0] == "setup" {
                return Ok(Action::Setup(rest[1..].to_vec()));
            }
        }
    }

    Ok(Action::Run {
        options: ClientOptions {
            mode: mode.unwrap_or(ExecutionMode::Auto),
            host,
            root,
        },
        argv: rest.to_vec(),
    })
}

fn print_help() {
    println!(
        "{}\n\nUsage:\n  rbuild [options] <program> [arguments...]\n  rbuild [options] -- <program> [arguments...]\n  rbuild setup [options]\n\nSync the project and configured environment, execute supported build commands\nremotely, then collect the tool-defined outputs after success. Unsupported\ncommands run locally with a notice unless --remote is passed.\n\nOptions:\n  --local         Run the command locally, ignoring rbuild.toml (or set RBUILD_LOCAL=1)\n  --remote        Force remote execution, overriding RBUILD_LOCAL, CI/self-host, and fallback\n  --host <HOST>   Override the remote SSH host (or set RBUILD_HOST)\n  --root <DIR>    Use DIR as the local project sync root without walking above it (or RBUILD_ROOT)\n  -h, --help      Print this help message\n  -V, --version   Print version information\n\nProject configuration: rbuild.toml (user defaults: ~/.config/rbuild/config.toml)\nInput exclusions: .rbuildignore (defaults: .git, target/, node_modules/, .DS_Store)\n\nSubcommands:\n  setup     Provision a remote Linux worker (and macOS cross-toolchain from macOS)\n  worker    Internal remote runner",
        env!("RBUILD_VERSION_STRING")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_subcommands_help_version_and_separator() {
        assert_eq!(parse_cli(&args(&[])), Ok(Action::Help(2)));
        assert_eq!(parse_cli(&args(&["--"])), Ok(Action::Help(2)));
        assert_eq!(parse_cli(&args(&["--help"])), Ok(Action::Help(0)));
        assert_eq!(parse_cli(&args(&["-h"])), Ok(Action::Help(0)));
        assert_eq!(parse_cli(&args(&["--version"])), Ok(Action::Version));
        assert_eq!(parse_cli(&args(&["-V"])), Ok(Action::Version));
        assert_eq!(parse_cli(&args(&["worker"])), Ok(Action::Worker));
        assert_eq!(
            parse_cli(&args(&["setup", "--check"])),
            Ok(Action::Setup(args(&["--check"])))
        );
        assert_eq!(
            parse_cli(&args(&["--", "setup", "--flag"])),
            Ok(Action::Run {
                options: ClientOptions::default(),
                argv: args(&["setup", "--flag"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--", "worker"])),
            Ok(Action::Run {
                options: ClientOptions::default(),
                argv: args(&["worker"]),
            })
        );
    }

    #[test]
    fn parses_execution_mode_host_and_root_flags_only_before_program() {
        assert_eq!(
            parse_cli(&args(&["--local", "cargo", "build"])),
            Ok(Action::Run {
                options: ClientOptions {
                    mode: ExecutionMode::Local,
                    ..ClientOptions::default()
                },
                argv: args(&["cargo", "build"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--remote", "git", "status"])),
            Ok(Action::Run {
                options: ClientOptions {
                    mode: ExecutionMode::Remote,
                    ..ClientOptions::default()
                },
                argv: args(&["git", "status"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&[
                "--host",
                "ubuntu-dev",
                "--root=.",
                "cargo",
                "build",
                "--host",
                "app-arg",
            ])),
            Ok(Action::Run {
                options: ClientOptions {
                    mode: ExecutionMode::Auto,
                    host: Some("ubuntu-dev".to_owned()),
                    root: Some(PathBuf::from(".")),
                },
                argv: args(&["cargo", "build", "--host", "app-arg"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--local", "--", "setup", "--flag"])),
            Ok(Action::Run {
                options: ClientOptions {
                    mode: ExecutionMode::Local,
                    ..ClientOptions::default()
                },
                argv: args(&["setup", "--flag"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--remote", "--", "-weird-cmd"])),
            Ok(Action::Run {
                options: ClientOptions {
                    mode: ExecutionMode::Remote,
                    ..ClientOptions::default()
                },
                argv: args(&["-weird-cmd"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["cargo", "build", "--local", "--remote"])),
            Ok(Action::Run {
                options: ClientOptions::default(),
                argv: args(&["cargo", "build", "--local", "--remote"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--", "--local", "foo"])),
            Ok(Action::Run {
                options: ClientOptions::default(),
                argv: args(&["--local", "foo"]),
            })
        );
    }

    #[test]
    fn rejects_conflicting_unknown_or_incomplete_flags() {
        assert!(parse_cli(&args(&["--local", "--remote", "cargo", "build"])).is_err());
        assert!(parse_cli(&args(&["--remote", "--local", "cargo", "build"])).is_err());
        assert!(parse_cli(&args(&["--local"])).is_err());
        assert!(parse_cli(&args(&["--local", "--"])).is_err());
        assert!(parse_cli(&args(&["--remote"])).is_err());
        assert!(parse_cli(&args(&["--host"])).is_err());
        assert!(parse_cli(&args(&["--host="])).is_err());
        assert!(parse_cli(&args(&["--host", "--", "cargo"])).is_err());
        assert!(parse_cli(&args(&["--root"])).is_err());
        assert!(parse_cli(&args(&["--root="])).is_err());
        assert!(parse_cli(&args(&["--local", "setup"])).is_err());
        assert!(parse_cli(&args(&["--host", "ubuntu-dev", "setup"])).is_err());
        assert!(parse_cli(&args(&["--remote", "worker"])).is_err());
        assert!(parse_cli(&args(&["--unknown", "cargo", "build"])).is_err());
    }
}
