# rbuild

Sync a local project and the environment a command needs to a remote machine,
execute the supplied command once, and collect tool-defined outputs after success.

```sh
rbuild cargo build
rbuild cargo build --release
rbuild pnpm build
rbuild pnpm --filter web run build
```

The command's arguments, stdout, and stderr remain its own. Collection patterns
and default environment forwarding ship with rbuild; projects do not define
commands or collection lists.

## Build and install

Build the client on the Mac and the runner on the Linux machine:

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
internal `worker` mode over SSH. Install the same rbuild version on both machines.
Build for each machine's operating system and
architecture; the Mac executable will not run on Linux.

Both machines need SSH and rsync. The remote machine also needs the tools and
dependencies for the command being run. Rbuild does not install them. Configure
the SSH connection normally, including host keys and authentication.

To build this project remotely using its `rbuild.toml` configuration:

```sh
just build
```

This builds and runs the current local client, then executes `cargo build --locked`
on the configured remote machine.

## Project setup

Put `rbuild.toml` at the root of the local project:

```toml
[remote]
host = "ubuntu-dev"

[env]
forward = ["BUILD_LABEL"]

[env.set]
RUST_BACKTRACE = "1"
```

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
Failed or interrupted workspaces remain for inspection and are never reused.
Existing files directly under `remote.root` are left in place; they are not used
as inputs for new invocations.

Use `.rbuildignore` at the project root to exclude files from source sync:

```gitignore
.git
target/
node_modules/
dist/
```

Only `.rbuildignore` controls exclusion. Git tracking status and `.gitignore` do
not affect uploads. Without `.rbuildignore`, every project file is eligible for
sync. Excluded files are absent from the fresh workspace, so exclude local build
outputs and install any required dependencies through the native build system.
Files removed locally are absent from the next invocation automatically.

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

The Cargo build definition forwards `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, and
`CARGO_TARGET_DIR`. Thus this runs the remote build with the supplied flags:

```sh
RUSTFLAGS="-D warnings" rbuild cargo build
```

Known command path options and declared forwarded path variables translate local
absolute project paths to their remote counterparts. Relative paths remain
relative. For extra project environment variables containing a single path, list
their names in `env.paths` as well as `env.forward`.

## Cache reuse

Cache reuse is part of rbuild's support for each build tool. Bundled command
definitions select a native cache policy that enables reuse of compatible
compiled artifacts across fresh workspaces. The native tool decides when cached
artifacts are valid and handles concurrent access. Rbuild does not copy old target
directories or maintain idle workspaces.

Cargo and pnpm have bundled support. Cargo `build`, `check`, `test`, and `run`
(and their short aliases) use the same Cargo cache policy. Other programs run
with their existing remote cache settings and receive no automatic cache setup.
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

Cargo `build`, `check`, `test`, and `run` validate final target directories before
execution. Use workspace-relative paths, or local absolute
project paths in declared options/forwarded variables. External final target
directories and symlinks escaping the workspace are rejected; native intermediate
cache settings such as `build.build-dir` remain under Cargo's control. Ordinary Cargo
configurations selecting a relative target directory continue to work.

## Collection

The bundled Cargo build rules collect broad output patterns:

| Invocation | Standard collection paths |
| --- | --- |
| `cargo build` | `target/debug/*`, `Cargo.lock` |
| `cargo build --release` or `cargo build -r` | `target/release/*`, `Cargo.lock` |

Matching directories are copied recursively, so extra matching build files may
return to the Mac. Collection also works when the build reuses cached files.
Selected paths return to the same relative locations in the local project.
Unrelated local files are not deleted. Collection into the same local checkout
is serialized so simultaneous downloads cannot interleave; remote builds run
independently.

Definitions are maintained in [definitions/commands.toml](definitions/commands.toml)
and compiled into rbuild. Programs without a matching definition still execute
normally, using the project's environment settings, with no automatic collection.
Collection never parses command output or invokes Cargo again.

Cargo `check`, `test`, and `run` share the Cargo environment and path defaults but
do not collect files. The native short forms `b`, `c`, `t`, and `r` are also
recognized. Cargo build collection resolves nested workspaces, explicit target
directories, target triples, profiles, and ordinary Cargo configuration files.

## Failures and limits

If source sync fails, the command is not started. A command failure returns its
exit status and skips collection. A collection or transport failure returns a
nonzero status. Successful workspaces are removed after collection. There are no
retries, rollback, or cleanup after failure; remove retained invocation directories
manually once their processes have stopped.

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

Rbuild executes the supplied pnpm command exactly once. It does **not** insert
`pnpm install`, `--offline`, or `--frozen-lockfile`. Install commands, scripts and
their shorthand forms, `exec`, `dlx`, workspace filters, and recursive commands
keep their native behavior. Install Node.js and the required pnpm version on the
remote machine; rbuild does not select a different package manager version.

Each invocation has a fresh source tree and its own `node_modules`. An earlier
`rbuild pnpm install` warms the shared store and returns lockfiles, but its
`node_modules` is removed with that invocation. A subsequent `rbuild pnpm build`
needs dependencies supplied by uploaded inputs or by the script/native pnpm
settings you chose. Rbuild performs no implicit dependency preparation.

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

Adding support for another build tool includes choosing its native cache policy
in `definitions/commands.toml` and implementing that policy alongside the tool's
output rules. Cache policies supply environment defaults, respect explicit native
settings, and keep final output directories private. Validate reuse of compiled
artifacts and invalidation when source or compiler settings change with the real
tool. A tool without a supported shared cache keeps its native behavior.
