#!/usr/bin/env python3
"""Configure a Linux worker from a Mac, using an Apple SDK supplied by that Mac."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile

try:
    import tomllib
except ImportError:
    tomllib = None

ROOT = Path(__file__).resolve().parent.parent


def load_remote_config(text):
    if tomllib is not None:
        return tomllib.loads(text).get("remote", {})
    remote = {}
    section = ""
    for line_no, raw in enumerate(text.splitlines(), 1):
        line = strip_toml_comment(raw).strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
            continue
        if "=" not in line:
            raise ValueError(f"invalid TOML at line {line_no}")
        key, value = (part.strip() for part in line.split("=", 1))
        target_key = None
        if section == "remote" and key in ("host", "runner", "root"):
            target_key = key
        elif not section and key in ("remote.host", "remote.runner", "remote.root"):
            target_key = key.split(".", 1)[1]
        if target_key is not None:
            remote[target_key] = parse_toml_string(value, line_no)
    return remote


def strip_toml_comment(line):
    quote = None
    escaped = False
    for index, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if quote == '"' and ch == "\\":
            escaped = True
            continue
        if ch in ('"', "'"):
            if quote is None:
                quote = ch
            elif quote == ch:
                quote = None
            continue
        if ch == "#" and quote is None:
            return line[:index]
    return line


def parse_toml_string(value, line_no):
    if len(value) >= 2 and value[0] == "'" and value[-1] == "'":
        return value[1:-1]
    if len(value) >= 2 and value[0] == '"' and value[-1] == '"':
        return json.loads(value)
    raise ValueError(f"expected quoted string in rbuild.toml at line {line_no}")


def run(args, **kwargs):
    print("+ " + shlex.join(map(str, args)), flush=True)
    return subprocess.run(list(map(str, args)), check=True, **kwargs)


def capture(args):
    return run(args, stdout=subprocess.PIPE, text=True).stdout.strip()


def digest(path):
    hasher = hashlib.sha256()
    with path.open("rb") as stream:
        while True:
            chunk = stream.read(1024 * 1024)
            if not chunk:
                break
            hasher.update(chunk)
    return hasher.hexdigest()


def version_tuple(value):
    if not re.fullmatch(r"\d+(?:\.\d+){0,2}", value):
        raise ValueError(f"invalid SDK/deployment version: {value!r}")
    parts = tuple(map(int, value.split(".")))
    return parts + (0,) * (3 - len(parts))


def sdk_info(path):
    path = path.resolve()
    settings = json.loads((path / "SDKSettings.json").read_text())
    version = settings["Version"]
    version_tuple(version)
    if version_tuple(version) < (11, 0, 0):
        raise ValueError("setup requires a macOS 11 or newer Apple SDK")
    target = settings.get("SupportedTargets", {}).get("macosx")
    if target is None or not (path / "usr/lib/libSystem.tbd").exists():
        raise ValueError(f"not an Apple macOS SDK: {path}")
    if (path / "OpenSDK.json").exists():
        raise ValueError("setup requires an Apple SDK, not the OSXCross Open SDK")
    minimum = target.get("MinimumDeploymentTarget", "11.0")
    version_tuple(minimum)
    return path, version, minimum


@contextmanager
def sdk_from_clt(archive):
    """Expand Apple's installer without installing it or switching xcode-select."""
    with tempfile.TemporaryDirectory(prefix="rbuild-clt-") as temporary:
        work = Path(temporary)
        mounted = False
        try:
            if archive.suffix.lower() == ".dmg":
                mount = work / "mount"
                mount.mkdir()
                run(["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", mount, archive])
                mounted = True
                packages = list(mount.glob("*.pkg"))
                if len(packages) != 1:
                    raise ValueError("CLT disk image must contain one top-level .pkg installer")
                package = packages[0]
            elif archive.suffix.lower() == ".pkg":
                package = archive
            else:
                raise ValueError("--clt-archive must be an Apple .dmg or .pkg")
            expanded = work / "expanded"
            run(["pkgutil", "--expand-full", package, expanded])
            candidates = {}
            for settings in expanded.rglob("SDKSettings.json"):
                try:
                    info = sdk_info(settings.parent)
                except (ValueError, KeyError):
                    continue
                candidates[info[0]] = info
            if not candidates:
                raise ValueError("no macOS SDK found in the Command Line Tools installer")
            yield max(candidates.values(), key=lambda info: version_tuple(info[1]))
        finally:
            if mounted:
                run(["hdiutil", "detach", work / "mount"])


def package_sdk(info, cache):
    sdk, version, _ = info
    # Include file metadata and symlink destinations so an in-place SDK update
    # invalidates the cache without reading every header on each setup run.
    fingerprint = hashlib.sha256()
    for path in sorted([sdk, *sdk.rglob("*")]):
        stat = path.lstat()
        fingerprint.update(str((str(path.relative_to(sdk)), stat.st_size, stat.st_mtime_ns,
                                os.readlink(path) if path.is_symlink() else "")).encode())
    directory = cache / fingerprint.hexdigest()
    archive = directory / f"MacOSX{version}.sdk.tar.gz"
    if not archive.exists():
        directory.mkdir(parents=True, exist_ok=True)
        with tarfile.open(archive.with_suffix(".part"), "w:gz", compresslevel=1) as bundle:
            bundle.add(sdk, arcname=f"MacOSX{version}.sdk")
        archive.with_suffix(".part").replace(archive)
    return archive


def expand_remote(path, home):
    if path.startswith("~/"):
        path = home + path[1:]
    if not path.startswith("/") or path == "/" or "\0" in path or "\n" in path:
        raise ValueError(f"remote path must be absolute or start with ~/: {path!r}")
    return path


def ssh(host, command, *, tty=False, **kwargs):
    return run(["ssh", "-t" if tty else "-T", "--", host, command], **kwargs)


def probe_remote(host):
    response = ssh(
        host,
        'printf "\\nRBUILD_PROBE\\t%s\\t%s\\n" "$(uname -s)" "$HOME"',
        stdout=subprocess.PIPE,
        text=True,
    )
    for line in reversed(response.stdout.splitlines()):
        if line.startswith("RBUILD_PROBE\t"):
            parts = line.split("\t", 2)
            if len(parts) == 3 and parts[1] and parts[2]:
                return parts[1], parts[2]
    raise ValueError("could not determine remote OS and HOME over SSH")


def upload(host, local, remote):
    checksum = digest(local)
    existing = ssh(host, f"test ! -f {shlex.quote(remote)} || sha256sum {shlex.quote(remote)}",
                   stdout=subprocess.PIPE, text=True).stdout.split()
    if not existing or existing[0] != checksum:
        parent = str(Path(remote).parent)
        command = (f"mkdir -p {shlex.quote(parent)} && cat > {shlex.quote(remote + '.part')}"
                   f" && mv {shlex.quote(remote + '.part')} {shlex.quote(remote)}")
        with local.open("rb") as stream:
            ssh(host, command, stdin=stream)
    return checksum


def configure(args, host, prefix, runner, target, info, cache):
    minimum = args.deployment_target or max("11.0", info[2], key=version_tuple)
    version_tuple(minimum)
    if not version_tuple(info[2]) <= version_tuple(minimum) <= version_tuple(info[1]):
        raise ValueError("deployment target must be within the SDK's supported version range")
    archive = package_sdk(info, cache)
    remote_sdk = f"{prefix}/sdks/{digest(archive)}/{archive.name}"
    checksum = upload(host, archive, remote_sdk)
    with tempfile.TemporaryDirectory(prefix="rbuild-source-") as temporary:
        source = Path(temporary) / "source.tar"
        with tarfile.open(source, "w") as bundle:
            # Only inputs needed to build rbuild; never upload local credentials,
            # unrelated project files, .git, target, or cached SDK archives.
            for name in ["Cargo.toml", "Cargo.lock", "build.rs", "src", "definitions", "scripts"]:
                bundle.add(ROOT / name, arcname=name,
                           filter=lambda member: None if "__pycache__" in member.name.split("/") else member)
        source_root = f"{prefix}/sources/{digest(source)}"
        remote_tar = f"{source_root}/source.tar"
        upload(host, source, remote_tar)
        ssh(host, f"tar -xf {shlex.quote(remote_tar)} -C {shlex.quote(source_root)}")
    command = ["bash", f"{source_root}/scripts/setup-linux.sh", "--prefix", prefix,
               "--runner", runner, "--sdk", remote_sdk, "--sdk-sha256", checksum,
               "--target", target, "--toolchain", args.toolchain,
               "--deployment-target", minimum]
    if args.skip_packages:
        command.append("--skip-packages")
    if args.jobs:
        command += ["--jobs", str(args.jobs)]
    # A terminal permits sudo's own password prompt. No password is collected
    # by this script and no shell startup-file edits are needed by the worker.
    ssh(host, shlex.join(command), tty=not args.skip_packages)
    destination = args.bin_dir.expanduser().resolve() / "rbuild"
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".rbuild-", dir=destination.parent) as temporary:
        binary = Path(temporary) / "rbuild"
        with binary.open("wb") as stream:
            ssh(host, shlex.join(["cat", f"{prefix}/dist/{target}/rbuild"]), stdout=stream)
        binary.chmod(0o755)
        description = capture(["file", "-b", binary])
        architecture = "arm64" if target.startswith("aarch64-") else "x86_64"
        if "Mach-O" not in description or architecture not in description:
            raise ValueError(f"unexpected client binary: {description}")
        # This catches loader, architecture and signature failures before replacing
        # the user's existing client. It does not certify older macOS versions.
        run([binary, "--version"])
        os.replace(binary, destination)
    print(f"Ready. Client: {destination}\nWorker: {host}:{runner}")
    print(f"Cargo builds now default to {target}. Add {destination.parent} to PATH if needed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=ROOT / "rbuild.toml")
    parser.add_argument("--host", help="SSH host (default: remote.host in rbuild.toml)")
    sdk = parser.add_mutually_exclusive_group()
    sdk.add_argument("--sdk", type=Path, help="installed Apple .sdk directory (default: xcrun SDK)")
    sdk.add_argument("--clt-archive", type=Path, help="downloaded Apple Command Line Tools .dmg or .pkg")
    parser.add_argument("--remote-prefix", default="~/.local/share/rbuild/setup")
    parser.add_argument("--bin-dir", type=Path, default=Path.home() / ".local/bin")
    parser.add_argument("--cache-dir", type=Path, default=Path.home() / "Library/Caches/rbuild/setup")
    parser.add_argument("--toolchain", default="stable")
    parser.add_argument("--deployment-target")
    parser.add_argument("--jobs", type=int)
    parser.add_argument("--skip-packages", action="store_true", help="use preinstalled remote dependencies; no sudo")
    parser.add_argument("--check", action="store_true", help="read-only local/remote prerequisite check")
    args = parser.parse_args()
    if platform.system() != "Darwin":
        parser.error("macOS cross-compilation setup must be run from a Mac")
    machine = platform.machine()
    if machine not in ("arm64", "x86_64"):
        parser.error(f"unsupported Mac architecture: {machine}")
    target = "aarch64-apple-darwin" if machine == "arm64" else "x86_64-apple-darwin"
    if args.jobs is not None and args.jobs < 1:
        parser.error("--jobs must be positive")
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]*", args.toolchain):
        parser.error("invalid --toolchain")
    sdk_tools = ["hdiutil", "pkgutil"] if args.clt_archive else ([] if args.sdk else ["xcrun"])
    for tool in ["ssh", "rsync", "file"] + sdk_tools:
        if not shutil.which(tool):
            parser.error(f"missing {tool}; install Apple's Command Line Tools or Xcode")
    remote = load_remote_config(args.config.read_text()) if args.config.exists() else {}
    host = args.host or remote.get("host")
    if not host or host.startswith("-") or any(c.isspace() or c == "\0" for c in host):
        parser.error("provide --host or a valid remote.host in rbuild.toml")
    operating_system, home = probe_remote(host)
    if operating_system != "Linux":
        parser.error("the setup worker must run Linux")
    prefix = expand_remote(args.remote_prefix, home)
    if any(c.isspace() for c in prefix):
        parser.error("remote prefix must not contain whitespace (OSXCross requirement)")
    runner = expand_remote(remote.get("runner", "~/.local/bin/rbuild"), home)
    print(f"Client target: {target}\nRemote: {host}\nPrefix: {prefix}\nWorker: {runner}")
    info = None
    if args.clt_archive:
        args.clt_archive = args.clt_archive.expanduser().resolve()
        if not args.clt_archive.is_file() or args.clt_archive.suffix.lower() not in (".dmg", ".pkg"):
            parser.error("--clt-archive must name an existing .dmg or .pkg file")
        print(f"Apple CLT archive: {args.clt_archive}")
    else:
        path = args.sdk or Path(capture(["xcrun", "--sdk", "macosx", "--show-sdk-path"]))
        info = sdk_info(path)
        print(f"Apple SDK: {info[0]} (macOS {info[1]})")
    if args.check:
        check_command = [
            "bash", "-s", "--", "--check",
            "--prefix", prefix,
            "--runner", runner,
            "--target", target,
            "--toolchain", args.toolchain,
        ]
        if args.deployment_target:
            check_command += ["--deployment-target", args.deployment_target]
        if args.skip_packages:
            check_command.append("--skip-packages")
        with (ROOT / "scripts/setup-linux.sh").open("rb") as script:
            ssh(host, shlex.join(check_command), stdin=script)
        print("No files, packages, or settings were changed. CLT archives are expanded only during setup.")
        return
    if info is not None:
        configure(args, host, prefix, runner, target, info, args.cache_dir.expanduser())
    else:
        with sdk_from_clt(args.clt_archive) as info:
            configure(args, host, prefix, runner, target, info, args.cache_dir.expanduser())


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        sys.exit(f"setup: {error}")
