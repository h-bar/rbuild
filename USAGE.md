# Using rbuild

`rbuild` is a **remote build offloading tool** that runs supported builds on a
remote machine and copies only the built artifacts back to your local project.
It is **not** a general-purpose remote command execution system: each remote run
uses a disposable workspace that is deleted after artifact collection, and
arbitrary file changes outside collected build outputs are not synced back.

---

## 1. Install and set up

### Install the client

Download a prebuilt binary from [GitHub Releases](https://github.com/h-bar/rbuild/releases),
or install with Cargo:

```sh
cargo install --locked --git https://github.com/h-bar/rbuild.git
# Or from a local checkout:
cargo install --locked --path .
# Or with cargo-binstall:
cargo binstall rbuild
```

Both your local machine and the remote host need `ssh` and `rsync`, with SSH
keys and host keys already configured.

### Provision the remote Linux build host (from macOS)

Check prerequisites first (read-only — makes no changes):

```sh
rbuild setup --check --host ubuntu-dev
```

Run provisioning to transfer your Apple macOS SDK, install the remote Rust
toolchain + OSXCross cross-linker, and build/install the Linux worker:

```sh
rbuild setup --host ubuntu-dev
```

If you do not have Command Line Tools installed via `xcode-select`, supply an
Apple CLT installer archive or an existing Apple SDK directory instead:

```sh
rbuild setup --host ubuntu-dev --clt-archive ~/Downloads/Command_Line_Tools.dmg
rbuild setup --host ubuntu-dev --clt-archive ~/Downloads/Command_Line_Tools.pkg
rbuild setup --host ubuntu-dev --sdk /path/to/MacOSX.sdk
```

Common `rbuild setup` options:

| Option | Purpose |
| --- | --- |
| `--check` | Verify local and remote prerequisites without modifying anything |
| `--host HOST` | Target SSH host (overrides `remote.host` from `rbuild.toml`) |
| `--clt-archive PATH` | Extract the macOS SDK from an Apple CLT `.dmg` or `.pkg` |
| `--sdk PATH` | Use an already-extracted Apple `MacOSX*.sdk` directory |
| `--toolchain VER` | Rust toolchain version to install on the remote host |
| `--deployment-target VER` | Minimum macOS version supported by the cross-linker |
| `--skip-packages` | Skip `apt-get` (never invokes `sudo`; uses preinstalled packages) |
| `--remote-prefix PATH` | Remote install directory (default: `~/.local/share/rbuild/setup`) |
| `--runner PATH` | Remote worker launcher path (default: `~/.local/bin/rbuild`) |

On a **Linux** machine, running `rbuild setup` locally installs native Linux
worker support on that machine (without macOS SDK/OSXCross).

---

## 2. Configure a project

Create `rbuild.toml` at your project root. Only `remote.host` is required:

```toml
[remote]
host = "ubuntu-dev"
# Optional overrides:
# runner = "~/.local/bin/rbuild"
# root = "~/builds/my-project"

[env]
# Extra local environment variables to forward (in addition to tool defaults):
forward = ["BUILD_LABEL", "EXTRA_CONFIG_PATH"]
# Forwarded variables whose local absolute project paths should map to remote paths:
paths = ["EXTRA_CONFIG_PATH"]

[env.set]
# Explicit values for the remote build process (highest precedence):
RUST_BACKTRACE = "1"
# Optional: keep remote Cargo outputs separate from local target/:
# CARGO_TARGET_DIR = "target/ubuntu-dev"
```

Create `.rbuildignore` at your project root (Git ignore syntax) to avoid
uploading local VCS metadata, dependencies, and build outputs:

```gitignore
.git
target/
node_modules/
dist/
```

> **Important:** `.gitignore` and Git tracking status do **not** affect uploads.
> Only `.rbuildignore` controls what is excluded. Without `.rbuildignore`, every
> file under the project root is uploaded on each build.

---

## 3. Supported commands

Only resource-intensive build/packaging commands whose final artifacts can be
retrieved run remotely by default:

| Command | Aliases / forms | Collected artifacts |
| --- | --- | --- |
| `cargo build` | `cargo b`, `+toolchain`, `-C`, `--release` / `-r`, `--profile`, `--target`, `--target-dir`, `-m` / `--manifest-path` | `target/<target>/<profile>/*`, `Cargo.lock` |
| `cargo run` | `cargo r`, `--bin`, `--example`, `-p` / `--package`, `--release` / `-r`, `--profile`, `[-- args...]` | Compiles remotely for the local client platform, collects `target/<target>/<profile>/*` and `Cargo.lock`, then executes the built binary **locally** |
| `pnpm` build scripts | `pnpm <script>`, `pnpm run <script>`, `pnpm run-script <script>` (with `-r`, `-C`/`--dir`, `--filter`/`-F`) where `<script>` is `build`, `build:*`, `*:build`, `compile`, `compile:*`, `bundle`, or `bundle:*` | Conventional outputs (`dist`, `build`, `lib`, `out`, `.next`, `.nuxt`, `.output`, `coverage`, `*.tgz`), `package.json` declared outputs (`files`, `main`, `module`, `types`, `typings`, `bin`, `exports`), package manifests, workspace & lockfiles |
| `pnpm pack` | Supports `--pack-destination` and `--out` | Produced `*.tgz` archive(s) and package manifests/lockfiles |
| `pnpm deploy` | `pnpm deploy <dir>` | Full deploy directory (including portable `node_modules`) and manifests/lockfiles |

### What happens with unsupported commands?

Commands without a built-in definition — including `cargo check`, `cargo test`,
`cargo fmt`, `cargo clippy`, `pnpm install`, `pnpm add`, `pnpm dev`,
`pnpm test`, `pnpm lint`, `pnpm exec`, `pnpm dlx`, `git`, etc. — automatically
run **locally** with a notice on `stderr`:

```sh
$ rbuild cargo fmt --check
rbuild: unsupported command "cargo fmt"; running locally (pass --remote to run remotely)
```

Because local execution ignores `rbuild.toml` and passes straight through to the
local command, it is safe to wrap tool commands with `rbuild` without risking
discarded edits (such as `cargo fmt` or `pnpm add` mutating a disposable remote
workspace) or broken cross-OS execution (`cargo run` / `cargo test`).

---

## 4. Command-line options and execution modes

```text
rbuild [options] <program> [arguments...]
rbuild [options] -- <program> [arguments...]
rbuild setup [options]
```

Options are parsed **only before `<program>` or `--`**; all flags after
`<program>` belong to the target command.

| Flag / env var | Behavior |
| --- | --- |
| `--local` | Run `<program>` directly on the local machine. Ignores `rbuild.toml` completely (not required, `[env.set]` not applied), produces no fallback notice, and preserves native terminal, signals, and exit status. |
| `--remote` | Force remote execution even if `RBUILD_LOCAL` is set or the command has no built-in definition. Unsupported commands run remotely with project `[env]` settings and **no automatic artifact collection**. |
| `RBUILD_LOCAL` | Set to `1`, `true`, `yes`, or `on` to default to local mode (`0`, `false`, `no`, `off`, empty, or unset keeps default behavior). |
| `RBUILD_AUTO_UPDATE` | Enabled by default (`1`). On remote runs, if the remote worker's `rbuild --version` (version + Git short hash, or dirty timestamp) differs from the local client, `rbuild` automatically updates the remote `rbuild` binary atomically (preserving `env.sh`, Rust, and OSXCross) and reconnects. Set to `0` / `false` to skip automatic updates. |
| `--` | End `rbuild` option parsing. Required if `<program>` starts with `-` or is literally named `setup` or `worker`. |

### Precedence

1. Explicit CLI flag (`--local` or `--remote`) — always wins over `RBUILD_LOCAL`
   and built-in command matching.
2. `RBUILD_LOCAL` environment variable.
3. Built-in command support (supported → remote; unsupported → local with
   `stderr` notice).

Examples:

```sh
# Offline or debugging locally (ignores rbuild.toml)
rbuild --local cargo build

# Toggle local mode for a whole shell session or script
RBUILD_LOCAL=1 cargo-wrapper-script.sh

# Force remote even when RBUILD_LOCAL=1 is exported
RBUILD_LOCAL=1 rbuild --remote cargo build

# Force an unsupported command onto the remote host (no artifact collection)
rbuild --remote uname -a

# Run a command literally named `setup`
rbuild -- setup --flag
rbuild --remote -- setup --flag
```

---

## 5. Common workflows

### Rust / Cargo

```sh
# Debug build for your Mac's architecture (e.g. aarch64-apple-darwin)
rbuild cargo build

# Release build
rbuild cargo build --release
rbuild cargo b -r

# Build with extra compiler flags (RUSTFLAGS is forwarded automatically)
RUSTFLAGS="-D warnings" rbuild cargo build

# Build explicitly for Linux instead of your Mac's architecture
rbuild cargo build --release --target x86_64-unknown-linux-gnu
# Or via Cargo's environment variable:
CARGO_BUILD_TARGET=x86_64-unknown-linux-gnu rbuild cargo build --release

# Build remotely and run the collected binary locally
rbuild cargo run -- --port 8080
rbuild cargo r --release --bin my-cli -- subcommand
rbuild cargo run --example demo -- arg1

# Build a specific crate or from a subdirectory
cd crates/api && rbuild cargo build
rbuild cargo -C crates/api build
```

- **Target default:** `rbuild cargo build` and `rbuild cargo run` automatically
  target your local client's platform (e.g. `aarch64-apple-darwin` on Apple
  Silicon) unless you specify `--target`, `--config build.target=...`,
  `CARGO_BUILD_TARGET`, or a Cargo config file. (`cargo run` rejects foreign
  targets that cannot execute on your local machine.)
- **Caching:** Remote `CARGO_HOME` and a per-project `CARGO_BUILD_BUILD_DIR`
  cache compiled dependencies across invocations while keeping each build's
  final `target/` directory isolated.
- **`cargo run` local execution:** Compilation happens on the remote host; after
  collecting artifacts, `rbuild` directly `exec`s the built binary locally with
  your stdin, terminal, signals, local `CARGO_MANIFEST_DIR`, and dynamic library
  search path (`DYLD_FALLBACK_LIBRARY_PATH` / `LD_LIBRARY_PATH`).
- **Compile-time `env!("CARGO_MANIFEST_DIR")` warning:** Because remote Cargo
  builds compile inside a disposable remote workspace, compile-time
  `env!("CARGO_MANIFEST_DIR")` / `option_env!("CARGO_MANIFEST_DIR")` macros bake
  the remote path into the binary. `rbuild` warns on `stderr` when synced Rust
  sources use these macros outside `build.rs`, `#[cfg(test)]`, `tests/`, and
  compile-time `include*!` calls; prefer `std::env::var("CARGO_MANIFEST_DIR")`
  at runtime or run with `--local`.

### Node / pnpm

```sh
# Build the current package or a whole workspace
rbuild pnpm build
rbuild pnpm -r build

# Build a specific workspace package or custom build script
rbuild pnpm --filter web build
rbuild pnpm --filter web run build:prod
rbuild pnpm compile:ts

# Package a tarball or standalone deploy bundle
rbuild pnpm -C packages/api pack --pack-destination archives
rbuild pnpm --filter web deploy out/web
```

- **Dependencies in fresh workspaces:** Each remote invocation starts with a
  clean workspace and does **not** run `pnpm install` automatically. If you
  exclude `node_modules/` in `.rbuildignore` (recommended when building on Linux
  from macOS), have your build script install dependencies as part of the build
  (for example `"build": "pnpm install --frozen-lockfile && vite build"`).
  pnpm's native remote store and side-effects cache will reuse downloaded
  packages and compiled native hooks across builds without copying
  `node_modules/` back to your Mac.
- **Script argument boundary:** Options after the script name belong to the
  script and are never rewritten by `rbuild`:
  ```sh
  rbuild pnpm --filter web run build -- --mode production
  ```

### Faster back-to-back builds with OpenSSH multiplexing

Add `ControlMaster` to `~/.ssh/config` for your build host so `rbuild`'s worker
session and `rsync` transfers reuse one SSH connection instead of handshaking
each time:

```sshconfig
Host ubuntu-dev
  ControlMaster auto
  ControlPath ~/.ssh/cm-%r@%h:%p
  ControlPersist 10m
```

---

## 6. Environment precedence (remote runs)

When running remotely, the build process environment is built in this order
(later entries override earlier ones):

1. Remote worker's own environment (including Rust/OSXCross paths configured by
   `rbuild setup`).
2. Tool-owned defaults from `definitions/commands.toml`.
3. Local variables listed in the tool's and project's `env.forward` lists.
4. Explicit values in `rbuild.toml` under `[env.set]`.

Variables listed in `env.paths` (and known CLI path flags like `--manifest-path`,
`--target-dir`, `-C`, `--dir`, `--pack-destination`) automatically translate
absolute paths under your local project root to the corresponding remote
workspace path.

---

## 7. Troubleshooting

- **`rbuild: rbuild.toml not found from ...`**
  Add `rbuild.toml` at your project root with `[remote] host = "<ssh-host>"`, or
  pass `--local` to run locally without a config file.
- **Inspecting failed remote builds**
  Successful remote workspaces are deleted immediately after collection. Failed
  or interrupted workspaces are retained under
  `~/.local/state/rbuild/projects/<project-id>/.rbuild/invocations/` (or
  `<remote.root>/.rbuild/invocations/` if `remote.root` is set) so you can SSH
  in and inspect them; older failed workspaces are pruned automatically.
- **`Cargo target directory must be inside this invocation's workspace`**
  Use a workspace-relative `target-dir` (or local project path) so concurrent
  builds don't collide. Intermediate caching is handled separately via
  `CARGO_BUILD_BUILD_DIR`.
- **Cross-compilation linker or SDK errors on macOS targets**
  Re-run `rbuild setup --check` to verify the remote Linux host's OSXCross
  toolchain and Apple SDK, or pass `--target x86_64-unknown-linux-gnu` if you
  intended a Linux binary.
- **Outputs missing after a `pnpm` build**
  `rbuild` collects conventional directories (`dist`, `build`, `lib`, `out`,
  `.next`, `.nuxt`, `.output`, `coverage`, `*.tgz`) plus paths declared in
  `package.json` (`files`, `main`, `module`, `types`, `typings`, `bin`,
  `exports`). If your tool writes to a custom folder, list it in `package.json`
  `files`.
