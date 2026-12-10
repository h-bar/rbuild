# rbuild

**Remote build offloading that collects only built artifacts back to your local
project — not a general-purpose remote command execution system.**

`rbuild` syncs a local project and the environment a supported build needs to a
remote machine, executes the supplied build command once in an isolated
workspace, and copies only the tool-defined build artifacts back after success.

```sh
rbuild cargo build
rbuild cargo build --release
rbuild cargo run -- --help
rbuild pnpm build
rbuild pnpm --filter web run build
rbuild --local cargo build
```

The command's arguments, stdout, and stderr remain its own. Collection patterns
and default environment forwarding ship with rbuild; projects do not define
commands or collection lists. Arbitrary file edits or side effects outside
tool-defined build outputs are not synced back — each remote workspace is
discarded after collection.

Because `rbuild` is focused on remote builds rather than arbitrary remote
execution, only resource-intensive build and packaging commands with retrievable
artifacts run remotely by default (`cargo build`/`b`, `cargo run`/`r` which
compiles remotely and executes the collected binary locally, `pnpm pack`,
`pnpm deploy`, and `pnpm` build scripts such as `build`, `build:*`, `*:build`,
`compile`, `compile:*`, `bundle`, `bundle:*`). Commands without a built-in
definition (for example `cargo check`, `cargo test`, `cargo fmt`,
`pnpm install`, `pnpm dev`, or `git status`) run **locally** by default with a
notice on `stderr`. Pass `--local` (or set `RBUILD_LOCAL=1`) to run any command
locally, bypassing `rbuild.toml` completely. Pass `--remote` to explicitly force
remote execution (overriding `RBUILD_LOCAL` and local fallback; unsupported
commands still have no automatic artifact collection).

See [USAGE.md](USAGE.md) for a practical usage guide, examples, and
troubleshooting.

## Build and install

Download a prebuilt archive (`aarch64-apple-darwin`, `x86_64-apple-darwin`,
`x86_64-unknown-linux-gnu`, or `aarch64-unknown-linux-musl`) from
[GitHub Releases](https://github.com/h-bar/rbuild/releases), or install via Cargo:

```sh
cargo install --locked --git https://github.com/h-bar/rbuild.git
# Or from a local checkout:
cargo install --locked --path .
# Or with cargo-binstall (once published/tagged):
cargo binstall rbuild
```

Then provision your remote Linux build host from your **Mac**:

```sh
rbuild setup --check
rbuild setup
# Or specify the host explicitly (without rbuild.toml):
rbuild setup --host ubuntu-dev
```

Mac setup requires SSH access to the Linux host and an Apple macOS SDK. It uses
the SDK selected by `xcrun` by default. To use downloaded Apple Command Line
Tools instead, supply the installer archive:

```sh
rbuild setup --clt-archive ~/Downloads/Command_Line_Tools.dmg
# A .pkg installer or an installed SDK directory is also supported:
rbuild setup --clt-archive ~/Downloads/Command_Line_Tools.pkg
rbuild setup --sdk /path/to/MacOSX.sdk
```

The archive is expanded on the Mac without installing Command Line Tools or
changing `xcode-select`. Setup selects its newest macOS SDK. It uses **Apple SDKs
only**, requires SDK version 11 or newer, and never downloads an alternative SDK.
Obtain CLT installers from [Apple Developer Downloads](https://developer.apple.com/download/all/).

`rbuild setup` on macOS:

1. Packages and caches the Apple SDK, then transfers it over SSH.
2. Installs Linux build packages, a private Rust toolchain, and a pinned OSXCross revision.
3. Builds the native Linux worker (from the current checkout / `--source`, or by fetching `--repo`).
4. Verifies the macOS cross-linker produces a Mach-O executable for your Mac's architecture.
5. Installs the remote worker launcher with its Rust, SDK, and linker environment.

Debian/Ubuntu package installation uses `apt-get` and may prompt for the remote
user's sudo password. Run setup in a terminal. `--skip-packages` uses preinstalled
dependencies and never invokes sudo. `--check` only inspects prerequisites; it
does not mount archives, upload files, install packages, or build anything.
Neither mode installs an SSH server or configures SSH authentication.

Defaults are `~/.local/share/rbuild/setup` on Linux and
`~/Library/Caches/rbuild/setup` for SDK archives on the Mac. Repeat runs reuse
matching SDK/toolchain caches. The worker launcher loads its environment for
non-interactive SSH, without editing shell startup files or global Cargo config.
Remote `CARGO_HOME` remains available to normal worker commands; the bootstrap's
private Cargo download/build caches are used only during setup.

Use `--host` to override `remote.host`, `--remote-prefix` to choose a remote
installation directory, or `--runner` to override the remote worker launcher path
(must be an absolute path or start with `~/`). `--toolchain` selects a Rust
version and `--deployment-target` sets the minimum supported macOS version within
the SDK's supported range. See `rbuild setup --help` for all options.

On a **Linux** machine, `rbuild setup` installs native Linux worker support on
that machine. It does not install macOS targets, an SDK, or OSXCross. macOS
cross-compilation setup belongs to the Mac client that needs it.

To execute a command literally named `setup` or `worker`, separate it with `--`
(add `--remote` to run it on the remote host instead of falling back locally):

```sh
rbuild --remote -- setup --flag
```

For manual installation, build the client on the Mac and the runner on Linux:

```sh
cargo build --release --locked
```

Install each machine's `target/release/rbuild` in its per-user binary directory:

```sh
mkdir -p ~/.local/bin
install -m 755 target/release/rbuild ~/.local/bin/rbuild
```

Add `~/.local/bin` to the local shell's `PATH` to invoke `rbuild` directly. The
client finds the default remote runner without requiring it on the remote `PATH`.
Both executables are named `rbuild`. The client starts the Linux executable in its
internal `worker` mode over SSH. On remote runs, `rbuild` compares its version
(including the Git short commit hash on clean builds, or a timestamp on dirty
builds) against the remote worker and automatically updates the remote `rbuild`
binary in place when they differ (preserving the remote launcher, `env.sh`, Rust
toolchain, and OSXCross SDK). Set `RBUILD_AUTO_UPDATE=0` to disable automatic
remote updates. Build for each machine's operating system and architecture; the
Mac executable will not run on Linux.

Both machines need SSH and rsync. The remote machine also needs the tools and
dependencies for the command being run. Normal rbuild invocations do not install
them; the setup script provisions Rust and the selected cross-toolchain. Configure
the SSH connection normally, including host keys and authentication.

To build this project remotely using its `rbuild.toml` configuration:

```sh
just build
```

This builds and runs the current local client, then executes `cargo build --locked`
on the configured remote machine, targeting the local client's platform by default.
The remote host must have the corresponding cross-compilation toolchain installed.
With this project's `CARGO_TARGET_DIR`, an Apple Silicon client collects its binary
at `target/ubuntu-dev/debug/rbuild`.

## Local and remote execution

`rbuild` accepts client options before `<program>` (or `--`):

- `--local`: execute `<program> [arguments...]` directly on the local machine.
  `rbuild.toml` and user config are ignored completely (`[env.set]` is not
  applied); the command inherits the local working directory, environment,
  terminal, and signals directly.
- `--remote`: execute `<program> [arguments...]` on the remote host even when
  `RBUILD_LOCAL`, CI detection, self-host detection, or unsupported-command
  fallback would otherwise run locally (unsupported commands run remotely
  without automatic artifact collection).
- `--host <HOST>` (or `RBUILD_HOST`): override the remote SSH host.
- `--root <DIR>` (or `RBUILD_ROOT`): use `<DIR>` as the local project sync root
  without walking upward past it (ideal for nested checkouts such as cloned
  dependencies under `target/`).
- `RBUILD_LOCAL`: set to `1`, `true`, `yes`, or `on` to default to local mode,
  or `0`, `false`, `no`, `off` to override CI and self-host auto-local behavior.
  CLI flags (`--local` / `--remote`) always take precedence over `RBUILD_LOCAL`.
- Without `--local`, `--remote`, or `RBUILD_LOCAL`:
  - Unsupported commands print a notice on `stderr` and run locally.
  - CI environments (`CI=true` / `GITHUB_ACTIONS=true`) print a notice on
    `stderr` and run locally.
  - When the resolved `remote.host` matches this machine's hostname or
    `[local] hosts` in `~/.config/rbuild/config.toml`, `rbuild` prints a notice
    on `stderr` and runs locally instead of SSHing to itself.
  - Otherwise, supported build commands run remotely (and SSH failures always
    fail loudly without falling back).

Flags after `<program>` or `--` are passed straight to the target command.

## Project and user setup

You can configure a project with `rbuild.toml` at the project root, set user-wide
defaults in `${XDG_CONFIG_HOME:-~/.config}/rbuild/config.toml`, or pass
`--host` / `RBUILD_HOST` for ad-hoc checkouts without any `rbuild.toml`:

```toml
# Project rbuild.toml (or ~/.config/rbuild/config.toml for user-wide defaults)
[remote]
host = "ubuntu-dev"

[env]
forward = ["BUILD_LABEL"]

[env.set]
RUST_BACKTRACE = "1"
```

User config (`~/.config/rbuild/config.toml`) also supports:

```toml
[sync]
# Default exclusions used when a project root has no .rbuildignore:
default_ignore = [".git", "target/", "node_modules/", ".DS_Store"]

[local]
# SSH host aliases that refer to this machine (runs locally with a notice):
hosts = ["ubuntu-dev"]
```

When running in a nested checkout inside an ancestor project's `.rbuildignore`d
directory (for example `target/daemon-src/foo`), `rbuild` automatically detaches
from the ancestor's `rbuild.toml` and selects the nested checkout root (or pass
`--root .` explicitly).

Only `remote.host` is required; it uses your OpenSSH configuration. Defaults are
persistent directories owned by the remote user, requiring no sudo:

| Location | Remote default |
| --- | --- |
| Runner | `~/.local/bin/rbuild` |
| Project root | `${XDG_STATE_HOME:-~/.local/state}/rbuild/projects/<project-id>` |
| Cargo compiled cache | `${XDG_CACHE_HOME:-~/.cache}/rbuild/projects/<project-id>/cargo-build` |
| Cargo home | Existing `CARGO_HOME`, otherwise `~/.cargo` |

Here `~` means the remote user's home. The worker reads the remote `HOME` and XDG
environment; empty or relative XDG values use the home-based fallback. The project
ID combines the local checkout's name with a stable hash of its canonical path,
so separate checkouts with the same name have separate project caches. Moving a
checkout changes its ID.

You can override `remote.runner` and `remote.root` with absolute remote paths or
paths starting with `~/`. A runner name such as `rbuild` can also use the remote
`PATH`. An explicit root preserves the existing cache location,
`<remote.root>/.rbuild/cargo-build`; rbuild does not migrate existing directories.
Native Cargo cache settings take precedence over rbuild's defaults. See the
[XDG directory specification](https://specifications.freedesktop.org/basedir/latest/)
and [Cargo home documentation](https://doc.rust-lang.org/cargo/guide/cargo-home.html).

The resolved remote root is a container for invocation workspaces.
Each invocation gets a new, empty directory beneath
`<remote.root>/.rbuild/invocations/run-*/`. Concurrent invocations use separate
source trees and target directories, including when clients use aliases for the
same remote root. Run rbuild from the project root or a subdirectory; the command
runs at the corresponding location inside its allocated workspace.

Successful workspaces are removed after their outputs have been collected.
Recent failed or interrupted workspaces remain for inspection and are never
reused; older inactive failures are pruned automatically while active concurrent
workspaces remain locked. Existing files directly under `remote.root` are left
in place; they are not used as inputs for new invocations.

Use `.rbuildignore` at the project root to exclude files from source sync:

```gitignore
.git
target/
node_modules/
dist/
```

Only `.rbuildignore` controls project-specific exclusion. Git tracking status
and `.gitignore` do not affect uploads. When no `.rbuildignore` exists at the
project root, `rbuild` applies safe default ignores (`.git`, `target/`,
`node_modules/`, `.DS_Store`, customizable via `[sync] default_ignore` in
`~/.config/rbuild/config.toml`). Excluded files are absent from the fresh
workspace, so exclude local build outputs and install any required dependencies
through the native build system. Files removed locally are absent from the next
invocation automatically.

## Environment

Environment settings are applied in this order, with later values taking precedence:

1. The runner's remote environment.
2. Tool-owned defaults for the command.
3. Local exported values selected by the command's and project's combined
   `env.forward` lists.
4. The project's explicit `env.set` values.

An empty value stays empty. A missing forwarded variable leaves the earlier
value in place. The runner uses the actual remote working directory for `PWD`.
Remote `PATH` and home settings remain in effect unless explicitly overridden.
Included `.env` files are synced as files and loaded by the native command.

The Cargo definitions forward `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`,
`CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR`, `CARGO_BUILD_TARGET`,
`CARGO_NET_GIT_FETCH_WITH_CLI`, `CARGO_NET_OFFLINE`, `RUST_BACKTRACE`,
`RUST_LOG`, and `CARGO_TERM_COLOR`. (`rbuild setup` also
sets `CARGO_NET_GIT_FETCH_WITH_CLI=true` by default on remote hosts that have a
Git credential helper configured.) Thus this runs the remote build with the
supplied flags:

```sh
RUSTFLAGS="-D warnings" rbuild cargo build
```

Known command path options and declared forwarded path variables translate local
absolute project paths to their remote counterparts. Relative paths remain
relative. For extra project environment variables containing a single path, list
their names in `env.paths` as well as `env.forward`.

## Compilation target

`cargo build` (`b`) and `cargo run` (`r`) default to the local client's
platform. An Apple Silicon Mac therefore requests
`aarch64-apple-darwin`, even when the worker runs on Linux. The platform is the
target triple of the client executable, including its architecture and ABI;
detecting it does not require a local Rust installation. A client running under
architecture emulation uses its executable's target architecture.

The worker sets `CARGO_BUILD_TARGET` only when no target is already selected by
`--target`, `--config build.target`, the effective `CARGO_BUILD_TARGET` environment,
or Cargo configuration files. Both synced project configuration and remote Cargo
home configuration count as explicit settings. Explicit empty values are also
preserved for Cargo to interpret. Arguments remain unchanged.

To request a Linux binary explicitly, for example:

```sh
rbuild cargo build --release --target x86_64-unknown-linux-gnu
# Or select the target through Cargo's environment:
CARGO_BUILD_TARGET=x86_64-unknown-linux-gnu rbuild cargo build --release
```

The remote host needs the Rust target, linker, SDK, and any target dependencies.
For macOS on Linux this typically means a toolchain such as
[OSXCross](https://github.com/tpoechtrager/osxcross) with a macOS SDK; adding the
Rust target alone is insufficient. Configure remote SDK and linker paths in Cargo
configuration, the worker's environment, or `[env.set]`. See
[Rust's macOS target documentation](https://doc.rust-lang.org/rustc/platform-support/apple-darwin.html).
Normal rbuild invocations do not install toolchains or fall back to the remote platform when a
cross-compilation fails; the build tool reports its error normally.

`cargo run` (`r`) compiles the target remotely for your client's platform,
collects the built artifacts back, and executes the resulting binary **locally**
with your program arguments, stdin, TTY, and local `CARGO_MANIFEST_DIR`. Foreign
targets that cannot execute on the client platform are rejected before compiling
(use `rbuild cargo build --target ...` instead). `cargo check` and `cargo test`
do not produce retrievable build artifacts and run locally by default (with a
notice on `stderr`). pnpm build scripts and unrecognized commands forced onto
the remote host with `--remote` retain their tool's target behavior; rbuild
cannot infer a compilation target for arbitrary scripts.

Because remote Cargo builds compile inside a disposable remote workspace,
compile-time `env!("CARGO_MANIFEST_DIR")` / `option_env!("CARGO_MANIFEST_DIR")`
macros bake the remote workspace path into the binary. `rbuild` scans synced
`.rs` files (ignoring `build.rs`, `#[cfg(test)]`, `tests/`, and compile-time
`include_str!`/`include_bytes!`/`include!`) and prints a warning on `stderr`
when it finds them; prefer `std::env::var("CARGO_MANIFEST_DIR")` at runtime or
run with `--local`.

## Cache reuse

Cache reuse is part of rbuild's support for each build tool. Bundled command
definitions select a native cache policy that enables reuse of compatible
compiled artifacts across fresh workspaces. The native tool decides when cached
artifacts are valid and handles concurrent access. Rbuild does not copy old target
directories or maintain idle workspaces.

Cargo and pnpm have bundled support. `cargo build` (`b`) and `cargo run` (`r`)
use the Cargo cache policy. Other programs forced to run remotely with
`--remote` keep their existing remote cache settings and receive no automatic
cache setup.
The runner keeps its remote `HOME`, `CARGO_HOME`, compiler wrapper settings, and
other native cache configuration unless your environment settings override them.
Use absolute remote paths for shared caches so they survive workspace cleanup.

For Cargo, the global cache in `CARGO_HOME` reuses downloaded registry and Git
dependencies across invocations. Rbuild also defaults `CARGO_BUILD_BUILD_DIR` to
the compiled cache directory described above, keeping Cargo's native intermediate
cache outside disposable workspaces. Cargo versions supporting that setting reuse
compatible compiled dependencies there; older versions ignore it and rebuild in
the private target directory. Explicit Cargo configuration and environment values
take precedence over this default. You can choose another shared remote cache:

```toml
[env.set]
CARGO_BUILD_BUILD_DIR = "/home/ubuntu/.cache/rbuild/shop-cargo"
```

Cargo manages that cache's fingerprints and locking; it may wait for its own cache
lock during concurrent compilations. Final target directories remain private to
each invocation. A configured compiler cache such as `sccache` is also preserved.
Cache hits and supported inputs are governed by the native facility; rbuild does
not change compiler flags or install cache tools. To opt out of sharing Cargo
intermediates, set `CARGO_BUILD_BUILD_DIR = "target"`; that relative directory
belongs to the invocation.
See [Cargo's cache documentation](https://doc.rust-lang.org/cargo/reference/build-cache.html)
and [sccache's Rust support](https://github.com/mozilla/sccache/blob/main/docs/Rust.md).

`cargo build` and `cargo run` validate final target directories before execution. Use
workspace-relative paths, or local absolute project paths in declared
options/forwarded variables. External final target directories and symlinks
escaping the workspace are rejected; native intermediate cache settings such as
`build.build-dir` remain under Cargo's control. Ordinary Cargo configurations
selecting a relative target directory continue to work.

## Collection

The bundled Cargo build rules collect broad output patterns:

| Invocation | Standard collection paths |
| --- | --- |
| `cargo build` | `target/debug/*`, `Cargo.lock` |
| `cargo build --release` or `cargo build -r` | `target/release/*`, `Cargo.lock` |
| `cargo build --target <triple>` (or explicit `CARGO_BUILD_TARGET` / `.cargo/config.toml`) | `target/<triple>/debug/*`, `Cargo.lock` |

When `rbuild` injects the default client target automatically, it flattens the
remote output directory from `target/<client-target>/<profile>` into
`target/<profile>` inside the disposable remote workspace before collection, so
outputs land at the exact same local paths (`target/debug/*`,
`target/release/*`) as local Cargo. Explicit targets and target directories
preserve Cargo's `target/<triple>/<profile>` layout.

Matching directories are copied recursively, so extra matching build files may
return to the Mac. Collection also works when the build reuses cached files.
Selected paths return to the same relative locations in the local project.
Unrelated local files are not deleted. Collection into the same local checkout
is serialized so simultaneous downloads cannot interleave; remote builds run
independently.

Definitions are maintained in [definitions/commands.toml](definitions/commands.toml)
and compiled into rbuild. Programs without a matching definition run locally by
default with a notice on `stderr`; when forced remotely with `--remote`, they
execute using the project's environment settings with no automatic collection.
Collection never parses command output or invokes Cargo again.

The native short forms `cargo b` and `cargo r` are also recognized. Cargo build
and run collection resolves nested workspaces, explicit target directories,
target triples, profiles, and ordinary Cargo configuration files.

## Failures and limits

If source sync fails, the command is not started. A command failure returns its
exit status and skips collection. A collection or transport failure returns a
nonzero status. If the SSH session drops while the command is running, the
worker terminates the remote process group so builds or servers are not
orphaned. Successful workspaces are removed after collection. There are no
retries or rollback; older inactive failed workspaces are pruned automatically.
For rapid back-to-back invocations, configuring OpenSSH `ControlMaster auto` and
`ControlPersist` in `~/.ssh/config` avoids repeated SSH handshakes across worker
and rsync connections.

Linux and macOS are the supported platforms. Command arguments, configuration,
environment values, and collected paths use UTF-8; output and stdin are arbitrary
bytes. Local dependencies and collected outputs outside the project root are
outside the initial scope. Long-running commands remain in the foreground;
inputs are synced before execution and collection follows a successful exit.
There is no live source watching, dependency installation, port forwarding, or
network configuration.

Cargo's `host-tuple` shorthand is currently unsupported for collection.
Configuration `include` overlays are also unsupported when validating output
isolation; use an explicit target triple and ordinary workspace-relative target
settings. Interactive Ctrl-C and terminal resizing are
supported. Ctrl-Z typed in the raw terminal reaches the remote terminal but does
not suspend the local client job; full shell job control is not implemented.

## pnpm

Rbuild supports `pnpm` build and packaging commands: `pnpm pack`, `pnpm deploy`,
and build-named scripts (`build`, `build:*`, `*:build`, `compile`, `compile:*`,
`bundle`, `bundle:*` — both shorthand and via `run`/`run-script`, with workspace
filters and recursive flags). Non-build `pnpm` commands (`install`, `add`,
`remove`, `update`, `dev`, `start`, `test`, `lint`, `format`, `exec`, `dlx`,
`ls`, etc.) run locally by default with a notice on `stderr`.

Rbuild executes the supplied pnpm command exactly once. It does **not** insert
`pnpm install`, `--offline`, or `--frozen-lockfile`. Install Node.js and the
required pnpm version on the remote machine; rbuild does not select a different
package manager version.

Each invocation has a fresh source tree and its own `node_modules`. A remote
`rbuild pnpm build` needs dependencies supplied by uploaded inputs or installed
by the build script/native pnpm settings you chose (for example, a build script
that runs `pnpm install --frozen-lockfile` before building). Rbuild performs no
implicit dependency preparation and never copies `node_modules` back to your
local checkout (except for `pnpm deploy`, which intentionally packages portable
dependencies).

pnpm already places its content-addressed package store outside the project by
default. Rbuild preserves that store, the native side-effects cache for compiled
dependency install hooks, and any configured global virtual store or remote cache.
It does not override `storeDir`, cache settings, build approvals, or lockfile
policy. Use an absolute remote store path if configuring one in
`pnpm-workspace.yaml`, for example:

```yaml
storeDir: /home/ubuntu/.cache/pnpm/store
```

Keep local dependency directories excluded from uploads when targeting a different
OS or architecture. pnpm decides whether dependency artifacts can be reused and
handles concurrent store access. Its side-effects cache covers dependency builds;
application build caches belong to tools invoked by the scripts, such as the
project's bundler or task runner, and retain their native configuration.
See pnpm's [store settings](https://pnpm.io/settings/store) and
[dependency build cache settings](https://pnpm.io/settings/build#sideeffectscache).

The pnpm definition forwards `CI`, `NODE_ENV`, `NODE_OPTIONS`, `FORCE_COLOR`, and
`NO_COLOR`. Remote home, pnpm configuration, registry authentication, and cache
environment remain in effect; add project-specific variables to `env.forward` or
`env.set` as needed. pnpm reads synced `.npmrc` and `pnpm-workspace.yaml` itself.

Declared project path options include `--dir`/`-C`, `--modules-dir`,
`--virtual-store-dir`, `--lockfile-dir`, `--pack-destination`, `--out`, and
`--env-file`. Absolute project paths in directory filters and local package
operands also map to the remote workspace. Script/executable arguments remain
literal after the script name or executable, including their own `--dir` options.
Shared store paths such as `--store-dir` retain their remote meaning.

After success, pnpm collection includes:

- Package manifests and pnpm workspace/lockfiles, including dependency changes.
- Existing `dist`, `build`, `lib`, `out`, `.next`, `.nuxt`, `.output`, `coverage`,
  and package tarballs in the package and its workspace members.
- Existing paths declared by `package.json` `files`, `main`, `module`, `types`,
  `typings`, `bin`, and `exports` fields.
- Explicit `pack` destinations and `deploy` directories. Deploy outputs include
  their portable dependencies; ordinary collection excludes `node_modules`.

Workspace members come from `pnpm-workspace.yaml`. Collection covers matching
outputs across the workspace, so it can return additional existing files beyond
the packages selected by `--filter`. Missing optional outputs are fine. Declared
output patterns support `*`, `**`, `?`, character classes, brace alternatives,
and `!` exclusions; extglobs such as `!(test)` are rejected during collection.
Outputs must stay inside the project. Script-specific output
flags and arbitrary framework configuration are not interpreted; use a standard
directory or declare custom artifacts in the package's native metadata. Rbuild
does not discover arbitrary files changed by scripts or copy application cache
directories into subsequent workspaces.

## Development

```sh
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

End-to-end tests require rsync, Python 3, Git, Cargo, Node.js, pnpm (10.26+ or 12),
`tar`, and a C compiler (`cc`). CI exercises pnpm 10 and 12 on Linux and macOS.
They use a local SSH substitute to exercise the complete client/runner flow
with real rsync, without requiring a
configured SSH server. See [DESIGN.md](DESIGN.md) for the behavior contract.

Setup tests are included in `cargo test --locked`. They test orchestration with
temporary SDK fixtures and mocked installers; they do not provision a real
cross-toolchain.

### Releasing

Pushing a version tag matching `Cargo.toml` triggers `.github/workflows/release.yml`
on the `[self-hosted, linux, x64, ubuntu-dev]` runner, which runs tests and lint
checks, builds Linux (`x86_64`, `aarch64` static musl) and macOS (`aarch64`,
`x86_64`, via OSXCross) release archives, generates `SHA256SUMS.txt`, and
publishes the GitHub Release:

```sh
git tag v0.0.1
git push origin v0.0.1
```

Adding support for another build tool includes choosing its native cache policy
in `definitions/commands.toml` and implementing that policy alongside the tool's
output rules. Cache policies supply environment defaults, respect explicit native
settings, and keep final output directories private. Validate reuse of compiled
artifacts and invalidation when source or compiler settings change with the real
tool. A tool without a supported shared cache keeps its native behavior.
