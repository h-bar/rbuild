use std::io::{self, Write};

use rbuild::client::ExecutionMode;

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Worker,
    Setup(Vec<String>),
    Run {
        mode: ExecutionMode,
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
        Ok(Action::Run { mode, argv }) => exit_code(rbuild::client::run(argv, mode)),
        Ok(Action::Help(code)) => {
            print_help();
            code
        }
        Ok(Action::Version) => {
            println!("rbuild {}", env!("CARGO_PKG_VERSION"));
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
                index += 1;
            }
            "--remote" => {
                if mode == Some(ExecutionMode::Local) {
                    return Err("--local and --remote cannot be used together".to_owned());
                }
                mode = Some(ExecutionMode::Remote);
                index += 1;
            }
            "--help" | "-h" => return Ok(Action::Help(0)),
            "--version" | "-V" => return Ok(Action::Version),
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
        if mode.is_none() {
            return Ok(Action::Help(2));
        }
        return Err("missing command".to_owned());
    }

    if !saw_separator {
        if let Some(selected) = mode {
            let flag = match selected {
                ExecutionMode::Local => "--local",
                ExecutionMode::Remote => "--remote",
                ExecutionMode::Auto => unreachable!(),
            };
            if rest[0] == "setup" || (rest.len() == 1 && rest[0] == "worker") {
                return Err(format!(
                    "{flag} cannot be used with the '{}' subcommand (use '-- {}' to run a program named '{}')",
                    rest[0], rest[0], rest[0]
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
        mode: mode.unwrap_or(ExecutionMode::Auto),
        argv: rest.to_vec(),
    })
}

fn print_help() {
    println!(
        "rbuild {}\n\nUsage:\n  rbuild [options] <program> [arguments...]\n  rbuild [options] -- <program> [arguments...]\n  rbuild setup [options]\n\nSync the project and configured environment, execute supported build commands\nremotely, then collect the tool-defined outputs after success. Unsupported\ncommands run locally with a notice unless --remote is passed.\n\nOptions:\n  --local       Run the command locally, ignoring rbuild.toml (or set RBUILD_LOCAL=1)\n  --remote      Force remote execution, overriding RBUILD_LOCAL and local fallback\n  -h, --help    Print this help message\n  -V, --version Print version information\n\nProject configuration: rbuild.toml\nInput exclusions: .rbuildignore\n\nSubcommands:\n  setup     Provision a remote Linux worker (and macOS cross-toolchain from macOS)\n  worker    Internal remote runner",
        env!("CARGO_PKG_VERSION")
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
                mode: ExecutionMode::Auto,
                argv: args(&["setup", "--flag"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--", "worker"])),
            Ok(Action::Run {
                mode: ExecutionMode::Auto,
                argv: args(&["worker"]),
            })
        );
    }

    #[test]
    fn parses_execution_mode_flags_only_before_program() {
        assert_eq!(
            parse_cli(&args(&["--local", "cargo", "build"])),
            Ok(Action::Run {
                mode: ExecutionMode::Local,
                argv: args(&["cargo", "build"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--remote", "git", "status"])),
            Ok(Action::Run {
                mode: ExecutionMode::Remote,
                argv: args(&["git", "status"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--local", "--", "setup", "--flag"])),
            Ok(Action::Run {
                mode: ExecutionMode::Local,
                argv: args(&["setup", "--flag"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--remote", "--", "-weird-cmd"])),
            Ok(Action::Run {
                mode: ExecutionMode::Remote,
                argv: args(&["-weird-cmd"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["cargo", "build", "--local", "--remote"])),
            Ok(Action::Run {
                mode: ExecutionMode::Auto,
                argv: args(&["cargo", "build", "--local", "--remote"]),
            })
        );
        assert_eq!(
            parse_cli(&args(&["--", "--local", "foo"])),
            Ok(Action::Run {
                mode: ExecutionMode::Auto,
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
        assert!(parse_cli(&args(&["--local", "setup"])).is_err());
        assert!(parse_cli(&args(&["--remote", "worker"])).is_err());
        assert!(parse_cli(&args(&["--unknown", "cargo", "build"])).is_err());
    }
}
