use std::io::{self, Write};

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

    let result = match args.as_slice() {
        [arg] if arg == "worker" => rbuild::worker::run().map(|()| 0),
        [first, rest @ ..] if first == "setup" => rbuild::setup::run(rest),
        [arg] if arg == "--version" || arg == "-V" => {
            println!("rbuild {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        [] | [_] if args.first().is_none_or(|arg| arg == "--") => {
            print_help();
            Ok(2)
        }
        [arg] if arg == "--help" || arg == "-h" => {
            print_help();
            Ok(0)
        }
        [first, rest @ ..] if first == "--" => rbuild::client::run(rest.to_vec()),
        _ => rbuild::client::run(args),
    };

    let code = match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("rbuild: {error:#}");
            1
        }
    };
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    std::process::exit(code);
}

fn print_help() {
    println!(
        "rbuild {}\n\nUsage:\n  rbuild <program> [arguments...]\n  rbuild -- <program> [arguments...]\n  rbuild setup [options]\n\nSync the project and configured environment, execute the supplied command\nonce remotely, then collect the tool-defined outputs after success.\n\nProject configuration: rbuild.toml\nInput exclusions: .rbuildignore\n\nSubcommands:\n  setup     Provision a remote Linux worker (and macOS cross-toolchain from macOS)\n  worker    Internal remote runner",
        env!("CARGO_PKG_VERSION")
    );
}
