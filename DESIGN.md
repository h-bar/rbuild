# rbuild design

**Draft for review**

`rbuild` runs a command on a remote Linux machine using files from a local Mac project, then copies configured files back. Its job is to sync inputs and the necessary environment, execute the supplied command once, stream its output, and collect the configured results. Rbuild owns the shared command definitions: collection patterns, path-valued options, and default environment forwarding and values. Projects configure the remote connection and can add environment settings.

## Core flow

1. Read the project configuration, select the tool-owned command definition, and allocate a fresh remote workspace.
2. Sync project files except those excluded by `.rbuildignore`, and prepare the configured environment values and tool-owned compilation target fallback for the remote process.
3. Execute the exact supplied program and arguments once, applying only explicitly declared path translations. Use the corresponding remote working directory.
4. Forward stdin, stdout, stderr, terminal events, and the command’s exit status.
5. After a successful exit, copy the configured files back to their corresponding local paths, then remove the invocation workspace.

For example:

```sh
rbuild cargo build
# Executes cargo build.

rbuild cargo build --release
# Executes cargo build --release.
```

Command definitions ship with rbuild and apply across projects. They select collection rules, declare path-valued options, and supply environment defaults. They never insert flags, change profiles, substitute another command, or schedule an additional command. By default, commands matching a tool-owned definition run remotely, while commands without a definition print a notice to stderr and execute directly on the local machine (ignoring `rbuild.toml`). Pass `--local` (or set `RBUILD_LOCAL=1`) to run any command directly on the local machine without consulting `rbuild.toml`. Pass `--remote` to force remote execution for any command, overriding both `RBUILD_LOCAL` and local fallback; an unsupported command forced onto the remote host runs with the project environment settings and no automatic collection or command-specific path translation. CLI flags (`--local` / `--remote`) always take precedence over `RBUILD_LOCAL`.

## Compilation target

Supported Cargo commands (`cargo build`/`b` and `cargo run`/`r`) compile
for the client's platform unless the user explicitly selects a target. Carry the
client executable's build target triple in the run request; use Cargo's build-time
`TARGET`, not `HOST`, so cross-compiling rbuild preserves the intended client
platform. No local compiler probe is required. An emulated client uses its
executable's architecture and ABI.

Resolve the fallback on the worker after source sync. Preserve `--target`, inline
or file-based `--config build.target`, the effective `CARGO_BUILD_TARGET`, and
ordinary Cargo configuration (including remote Cargo home and ancestor files).
Explicit empty selections are preserved. Forward local `CARGO_BUILD_TARGET`,
`CARGO_NET_GIT_FETCH_WITH_CLI`, and `CARGO_NET_OFFLINE` by default. Only when all
explicit target selections are absent, supply the client triple through
`CARGO_BUILD_TARGET`, and after Cargo exits 0 move `<target_dir>/<client-target>/<profile>`
into `<target_dir>/<profile>` inside the disposable remote workspace before
collection (and rewrite `cargo run`'s `RunArtifact` paths to match) so default
remote builds match local Cargo's `target/<profile>/` layout. Explicit target
selections retain `target/<triple>/<profile>/`. Cache overrides must not disable
the fallback. Resolve native defaults once and use the same effective environment
for command execution and output collection.

The remote host owns its toolchains, SDKs, linkers, and target dependencies.
Missing cross-compilation support fails through the native command without
retrying for a different platform. `cargo run` (`r`) compiles remotely for the
client's platform (rejecting foreign targets before compiling), collects the
built artifacts, and executes the resulting binary locally with the user's
application arguments, stdin, TTY, and local `CARGO_MANIFEST_DIR`. Because
compile-time `env!("CARGO_MANIFEST_DIR")` macros bake the remote workspace path
into remote-built binaries, `rbuild` scans synced non-test Rust sources and
emits a warning on `stderr` for `cargo build` and `cargo run`. Non-build Cargo
commands (`check`, `test`, etc.) do not produce retrievable build artifacts and
run locally by default. pnpm build scripts and unknown commands (when run
remotely with `--remote`) receive no inferred target.

## Setup

Setup is an explicit bootstrap operation, separate from normal command execution.
Run `rbuild setup` on the client (use `rbuild -- setup ...` to execute a
command literally named `setup`, or `rbuild --remote -- setup ...` to run it remotely). On macOS it reads the configured Linux host
from `rbuild.toml` (or `--host`), packages the selected Apple SDK (installed
locally or extracted from a downloaded Command Line Tools `.dmg`/`.pkg`), and
provisions a native Linux worker plus the cross-toolchain for that Mac's
architecture. It accepts Apple SDKs only and verifies the cross-linker produces
a Mach-O executable before activating the worker. On Linux the same subcommand
provisions native worker support on the current machine without adding a macOS
toolchain.

The worker launcher loads managed Rust and target-specific SDK/linker defaults
for non-interactive SSH. Setup does not rewrite shell startup files, global Cargo
configuration, or project target selection. Existing target environment values
remain explicit overrides. SDK archives and matching toolchain builds are reused;
native Linux setup preserves a previously installed macOS environment. Package
installation is limited to explicit setup runs; read-only `--check` performs no
installation, upload, archive mounting, or build. During normal remote runs, the
worker reports its `rbuild` version string (including the Git short commit hash
on clean builds or a timestamp on dirty builds) in the `Prepare` handshake; when
it differs from the client and `RBUILD_AUTO_UPDATE` is not disabled, the client
automatically updates the remote `rbuild` binary atomically under a lock
(preserving the launcher, `env.sh`, and cross-toolchain) and reconnects once.

## Project and input sync

The directory containing `rbuild.toml` is the project root. Find it by searching from the invocation directory upward (or anchor it directly via `--root` / `RBUILD_ROOT` without walking upward). User-wide defaults may live in `${XDG_CONFIG_HOME:-~/.config}/rbuild/config.toml`, and `--host` / `RBUILD_HOST` can override or supply `remote.host` without a per-project `rbuild.toml`. If an ancestor `rbuild.toml`'s `.rbuildignore` excludes the invocation directory (such as a nested checkout under `target/`), detach from that ancestor and resolve the nested checkout root (`.git`, workspace manifest, or `cwd`). When `CI`/`GITHUB_ACTIONS` is set or `remote.host` matches this machine's hostname or `[local] hosts` in user config, run locally with a notice unless `--remote` or `RBUILD_LOCAL=0` is set; SSH failures never fall back silently. The configured remote root is a container. Atomically create a new empty workspace beneath `<remote.root>/.rbuild/invocations/run-*/` for every invocation, and map the local project root to that directory. An invocation from a subdirectory runs in the same relative subdirectory remotely.

Only `remote.host` is required. The default runner is `~/.local/bin/rbuild`, with `~` expanded using the remote shell's `HOME`. The worker resolves an omitted root to `$XDG_STATE_HOME/rbuild/projects/<project-id>` and a cache directory to `$XDG_CACHE_HOME/rbuild/projects/<project-id>`, falling back to `~/.local/state` and `~/.cache` for unset, empty, or relative XDG settings. The project ID combines the canonical local checkout's basename with a stable path hash. Explicit roots, including `~/` paths, retain `<remote.root>/.rbuild` as their cache directory. Cargo retains its native `CARGO_HOME` or `~/.cargo`; no cache migration or privileged setup occurs automatically.

Concurrent invocations have independent source trees and output directories. There is no build lock or workspace pool. Allocation occurs on the remote machine, so aliases and different clients cannot cause workspace reuse. Existing files at the configured remote root are not copied into an invocation. Remove a workspace only after successful execution and collection; retain recent failed or interrupted workspaces without reusing them, automatically pruning older inactive failures while leaving locked live workspaces untouched.

Use compressed rsync over SSH to sync files, directory structure, and executable permissions. Source uploads omit client modification times so fresh workspace files receive nanosecond timestamps from the remote worker's clock, preventing cross-host clock skew and sub-second `openrsync` truncation from suppressing rebuilds against shared native caches. Sync all included files regardless of Git tracking status or `.gitignore`. Each fresh workspace reflects current source names and excludes files deleted locally. Paths excluded by `.rbuildignore` are not uploaded.

Read only the project-root `.rbuildignore`, using Git ignore pattern syntax for all files, including tracked files. When `.rbuildignore` is absent, apply safe default exclusions (`.git`, `target/`, `node_modules/`, `.DS_Store`, or `[sync] default_ignore` from user config). Projects can also explicitly exclude local Git data, dependencies, and generated output in `.rbuildignore`:

```gitignore
.git
node_modules/
target/
dist/
```

Files such as `.env.local` and `Cargo.lock` are included unless excluded here. The native command loads its environment files in the usual way. Excluded project files are absent from each fresh workspace. Dependencies must be available through included inputs or the native build system.

## Native cache reuse

Each supported build tool owns its cache policy alongside its environment, path, and collection rules. Select the policy explicitly in bundled command definitions (`cache = "cargo"` or `cache = "pnpm"`). Its job is to enable reuse of compatible compiled artifacts across fresh workspaces using the tool's supported native mechanism. Downloaded dependency reuse is useful but does not by itself demonstrate compiled-artifact reuse.

The transport carries a tool-independent persistent cache root. A cache policy selects its own directory beneath that root and supplies environment defaults to the worker. Native config parsing and output-layout resolution belong to the corresponding tool implementation. The worker applies the returned defaults without knowing a tool's cache variable names.

A tool that already has a persistent native cache need not receive new defaults.
pnpm keeps its native content-addressed store, side-effects cache, and configured
global virtual store or remote cache. Preserve all native store paths, cache
opt-outs, dependency build approvals, and lockfile settings without translating
between pnpm versions' configuration formats. Installed project dependencies
remain private to each invocation; do not retain or copy `node_modules` between
invocations. The side-effects cache reuses compiled dependency install hooks;
application build caches remain the responsibility of the invoked build tool.
Never schedule an automatic install before a pnpm command. A user-supplied script
or native pnpm setting may itself install dependencies.

Preserve explicit native cache settings and let each build system manage cache keys, invalidation, and concurrency. Rbuild does not copy previous outputs into new workspaces, share final target directories, or implement a generic artifact cache. An unrecognized command forced remotely with `--remote` gets no automatic cache defaults. A newly supported tool without a safe native sharing mechanism retains its normal cache behavior.

Cargo retains the remote `CARGO_HOME` registry/Git dependency cache and configured compiler wrappers. Default `CARGO_BUILD_BUILD_DIR` to the resolved persistent cache directory's `cargo-build` child only when neither the effective native environment nor Cargo configuration selects a build directory. On versions supporting this setting, Cargo manages fingerprinting, reuse, and locking of those intermediate artifacts. Older versions ignore the setting and use the private target directory. Final target directories stay private on every version. Explicit native cache settings, including a relative build directory to opt out, take precedence. Configured compiler caches such as sccache remain available. Reuse and cache contention follow the native facility's rules. Shared cache directories should use absolute paths outside invocation workspaces. No cache tool is installed automatically, and command arguments/compiler flags are not changed to manufacture cache hits.

Known Cargo commands validate effective final target directories before execution. Those directories must resolve within the invocation workspace, including existing symlink components. Native intermediate cache settings such as Cargo's separate build directory are preserved. Relative output settings and declared absolute local project paths are supported. Config include overlays that cannot be checked are rejected. Unknown build systems receive a fresh working directory and retain their native cache configuration; their output-path semantics remain the command's responsibility.

## Environment and execution

Use a Mac client and a small Linux runner. SSH carries the connection and rsync transfers files. The runner receives the argument array, mapped working directory, environment entries, and terminal state as structured data, then launches the supplied program directly. User arguments and environment values are not evaluated as shell command text. The runner needs no persistent daemon.

Each tool-owned command definition has `env.forward` and `env.set` defaults. The project may extend the forwarding list and provide its own `env.set` values. Combine the tool and project forwarding lists, removing duplicates. Construct the process environment in this order, with later values taking precedence:

1. The runner’s remote environment.
2. The command definition’s `env.set` defaults.
3. Local exported variables selected by the combined `env.forward` list.
4. Explicit project `env.set` values.

A missing local variable leaves the lower-precedence value intact; an empty value stays empty. Environment values are passed literally. Set `PWD` to the actual remote working directory. The remote `PATH`, home directory, and toolchain remain in use unless explicitly overridden by these settings.

Environment forwarding carries the values needed by the command. Environment files are transferred as ordinary project files. The user prepares remote tools and dependencies; rbuild does not install packages or reproduce the Mac’s toolchain.

Stream stdout and stderr unchanged. Preserve argument boundaries, stdin and EOF, terminal-versus-pipe behavior, and interactive signals. Tool-selected output formats, colors, diagnostics, and URLs remain the tool’s own output. Any rbuild error goes to stderr with an `rbuild:` prefix.

## Path mapping

Map the local project root to the allocated invocation workspace for working directories, explicitly declared path values, and collection. Relative argument paths keep their native meaning in the matching remote directory.

The tool-owned command definition’s `path_args` lists options whose values are paths, supporting `--option value` and `--option=value`. For those options, translate absolute paths under the local project root to the remote root. Stop interpreting options at `--`. pnpm additionally stops at a script or executable argument boundary, supports attached `-C` values, and maps directory filters and local package operands. It leaves shared store options in remote coordinates. The definition’s `env.paths` identifies forwarded environment variables containing one path and applies the same translation; a project can add names for its extra forwarded variables. Other values pass through unchanged. Values supplied through `env.set` are intended for the remote machine.

For example, if `/Users/dev/shop` maps to `/home/ubuntu/work/shop/.rbuild/invocations/run-abc`, a declared `--manifest-path /Users/dev/shop/Cargo.toml` becomes `--manifest-path /home/ubuntu/work/shop/.rbuild/invocations/run-abc/Cargo.toml`. This changes only the filesystem location, preserving the selected file.

The native command reads its own configuration on the remote machine. Rbuild does not rewrite builder configuration or arbitrary strings inside arguments. Use relative or remote paths for values not declared for translation. External local dependencies and collection outside the project root are outside the initial scope.

## Tool-owned command definitions

Collection rules belong to rbuild, not individual projects. A definition identifies a command and any relevant flag conditions. Match the supplied flags regardless of their order before `--`, without changing the argument array. For example, the release rule applies to both `cargo build --release --bin api` and `cargo build --bin api --release`.

For Cargo’s standard output layout, the shared rules are:

| Command | Collect |
| --- | --- |
| `cargo build` | `target/debug/*`, `Cargo.lock` |
| `cargo build --release` or `cargo build -r` | `target/release/*`, `Cargo.lock` |
| `cargo build --target <triple>` (explicit target) | `target/<triple>/debug/*`, `Cargo.lock` |

Patterns cover all matching outputs, not just a named binary. Collecting some extra files is acceptable. A matching directory is copied recursively, so broad patterns can include dependencies or other build files. The tool does not need to identify the exact artifacts generated by the current invocation.

Collection bases and output-location rules also belong to the shared command definition. For Cargo, resolve paths against its workspace and effective target directory; an explicit target or profile selects the corresponding output subdirectory. The patterns above describe the default debug and release locations. Projects do not maintain their own collection lists when native output locations change.

Example environment and path settings in rbuild’s internal Cargo build definition:

```toml
[commands."cargo build"]
path_args = ["-C", "--manifest-path", "--target-dir"]

[commands."cargo build".env]
forward = ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_TARGET", "CARGO_NET_GIT_FETCH_WITH_CLI", "CARGO_NET_OFFLINE", "RUST_BACKTRACE", "RUST_LOG", "CARGO_TERM_COLOR"]
paths = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
set = {}
```

Both debug and release variants use these environment defaults. Other commands have their own tool-owned definitions. Adding or changing a command's cache policy, collection behavior, or environment defaults is a change to rbuild, not a project setup step. Supporting another build tool includes native cache configuration and tests for both reuse and invalidation under relevant source, flag, profile, and toolchain changes.

## Project configuration

Example `rbuild.toml`:

```toml
[remote]
host = "ubuntu-dev"

[env]
forward = ["BUILD_LABEL"] # Adds to the selected command's forwarding defaults.

[env.set]
RUST_BACKTRACE = "1" # Explicit project values take precedence.
```

For `rbuild cargo build`, this project adds local `BUILD_LABEL` to the tool’s Cargo environment forwarding and sets `RUST_BACKTRACE=1`. It automatically uses the tool’s debug collection rule. `rbuild cargo build --release` uses the release rule with the same environment settings. The project has no `[commands]` or `collect` configuration.

## Collection

Collection entries are files, directory trees, or glob patterns relative to the base declared by the command definition. Expand them on the remote filesystem after success without shell evaluation. `*` and `?` match within a path component; `**` can span directories. Each configured entry must exist or match at least one path.

pnpm's definition supplies optional conventional output directories, augmented
by native package metadata (`files`, entrypoints, types, bins, and exports).
Resolve ordinary `pnpm-workspace.yaml` package globs and exclusions, including
the workspace root. Collect matching outputs across these packages, manifests,
workspace settings, and pnpm lockfiles. No optional pattern is required to match.
Collect explicit pack/deploy destinations as well. Ordinary package collection
omits `node_modules`, `.git`, `.rbuild`, and `.pnpm-store`; deploy intentionally
includes its portable dependencies. Reject collected paths escaping the project,
including symlinks. Script-specific output flags and framework configuration
remain opaque; this is not a general changed-file collector. Known pnpm CLI
working/output paths are checked before execution. Arbitrary scripts and native
configuration must also keep final outputs inside their invocation workspace.

Copy the selected files with compressed rsync (`--checksum`) to the same relative paths in the local project, preserving executable permissions, modification times, and directory structure. Validate all matched files, directory trees, and nested relative symlinks on the worker before download so neither absolute remote symlinks nor relative symlinks escaping the workspace can be collected. Existing cached files are eligible: a successful command need not rewrite an output for it to be collected. Copy only the configured paths and do not delete other local files. Serialize collection into the same local checkout to avoid interleaved downloads, without serializing remote execution.

The command’s output is not used to determine what to collect. There is no parsing of stdout or stderr and no additional build invocation. The tool-owned definition supplies the collection patterns. A collected `Cargo.lock` is simply another configured file and remains eligible for subsequent input sync.

## Completion and scope

If source sync fails, do not start the command. If the command fails, return its exit status and skip collection. A missing configured result or failed collection produces a nonzero exit status. A successful invocation is removed only after collection finishes. If the client or SSH session disconnects while a command is running, the worker terminates the remote command's process group rather than leaving orphaned processes behind. Recent failed or interrupted workspaces remain for inspection, while older inactive failures are pruned automatically during workspace preparation. No retry or rollback is performed.

A long-running command remains in the foreground until it exits or the user interrupts it. Inputs are synced before execution; collection happens after a successful exit. Live source watching, automatic artifact discovery, dependency installation, port forwarding, and network setup are outside this tool’s scope. The user provides a reachable remote machine with the tools and configuration needed to run the command.

## Acceptance checks

| Scenario | Expected result |
| --- | --- |
| Exact execution | A recording executable receives the supplied argument array once. No flags or extra commands are added. |
| Client compilation target | `cargo build` (`b`) and `cargo run` (`r`) default to the client executable's platform, including across different worker platforms. Explicit flags, environment values, and Cargo configuration override the default (`cargo run` rejects foreign targets that cannot execute on the client). Execution and collection use the same resolved target; missing toolchains never trigger a remote-platform fallback. |
| Input and environment sync | A file ignored by Git but not excluded by `.rbuildignore` reaches the remote machine. Tool-owned environment defaults apply without project duplication. Project forwarding adds variables, project-set values override defaults and forwarded values, and empty values are preserved. Excluded paths are not uploaded; files at the configured remote container root stay untouched. |
| Native I/O | Output bytes, stream placement, stdin, EOF, terminal behavior, and exit status match direct execution with the same remote environment. |
| Working directory and paths | A nested invocation runs in the corresponding remote subdirectory. Declared absolute project paths map correctly; other arguments remain literal. |
| Shared command definitions | Two projects with different binary names use the same Cargo definitions without project collection settings. Plain builds collect `target/debug/*` and `Cargo.lock`; release builds collect `target/release/*` and `Cargo.lock`. Explicit targets preserve `target/<triple>/<profile>/*`. Release flag order does not change rule selection or execution. |
| Configured collection | All files and directory trees matched by the tool-owned patterns return to their corresponding local paths, including extra matching build files. A native shared cache can supply outputs to a fresh invocation; no earlier workspace is reused. |
| Concurrent builds | Two invocations through aliases of one remote root start before either finishes, use distinct source and target directories, and collect their own artifacts. |
| Native cache reuse | Two fresh Cargo invocations use configured native caches; the second builds offline with the dependency origin unavailable and reuses compiled dependency intermediates from a separate build directory. Changed source produces updated outputs. Changed compiler flags rebuild the affected dependency and change the executable's behavior; repeating those flags reuses the compiled dependency again. Compiler wrappers remain in use. |
| pnpm support | Built-in remote support covers `pnpm pack`, `pnpm deploy`, and build-named scripts (`build`, `build:*`, `*:build`, `compile`, `compile:*`, `bundle`, `bundle:*`). The supplied pnpm command runs once, with no automatic install. Workspace filters, recursive scripts, path options, and script argument boundaries retain native behavior. Collect conventional and package-declared outputs, manifests, lockfiles, and tarballs. Non-build pnpm commands fall back to local execution. |
| pnpm cache reuse | A fixture registry serves a dependency whose install hook compiles a C executable. A fresh offline invocation with the registry stopped reuses that executable. Changed application source changes the collected result; a changed dependency version recompiles; an explicit side-effects cache opt-out recompiles. Each invocation has a distinct workspace and private dependency links. |
| Local execution and fallback | `--local` and `RBUILD_LOCAL=1` run commands directly in the local working directory while ignoring `rbuild.toml`. CLI flags (`--local` / `--remote`) override `RBUILD_LOCAL`. Unsupported commands run locally by default with a notice on `stderr`, and run remotely when `--remote` is passed. |
| Simple failure | A command failure skips collection. Missing configured files and transfer failures report errors without retrying or performing remote cleanup. |
