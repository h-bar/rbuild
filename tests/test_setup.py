"""Setup orchestration tests; never install packages or alter a real toolchain."""

import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("setup_macos", ROOT / "scripts/setup-macos.py")
setup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(setup)


def sdk_fixture(root, version="27.2"):
    sdk = root / f"MacOSX{version}.sdk"
    (sdk / "usr/lib").mkdir(parents=True)
    (sdk / "usr/lib/libSystem.B.tbd").write_text("test library stub")
    (sdk / "usr/lib/libSystem.tbd").symlink_to("libSystem.B.tbd")
    (sdk / "SDKSettings.json").write_text(json.dumps({
        "Version": version,
        "SupportedTargets": {"macosx": {"MinimumDeploymentTarget": "12.0"}},
    }))
    return sdk


class SetupTests(unittest.TestCase):
    def test_sdk_packaging_preserves_symlinks_and_invalidates_cache(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            sdk = sdk_fixture(root)
            alias = root / "MacOSX.sdk"
            alias.symlink_to(sdk, target_is_directory=True)
            info = setup.sdk_info(alias)
            archive = setup.package_sdk(info, root / "cache")
            with tarfile.open(archive) as bundle:
                link = bundle.getmember("MacOSX27.2.sdk/usr/lib/libSystem.tbd")
                self.assertTrue(link.issym())
                self.assertEqual(link.linkname, "libSystem.B.tbd")
            self.assertEqual(archive, setup.package_sdk(info, root / "cache"))
            (sdk / "usr/lib/libSystem.B.tbd").write_text("changed stub")
            self.assertNotEqual(archive, setup.package_sdk(info, root / "cache"))

    def test_only_apple_macos_sdks_are_accepted(self):
        with tempfile.TemporaryDirectory() as temporary:
            sdk = sdk_fixture(Path(temporary))
            (sdk / "OpenSDK.json").write_text("{}")
            with self.assertRaisesRegex(ValueError, "Apple SDK"):
                setup.sdk_info(sdk)

    def test_clt_extraction_selects_latest_sdk_and_detaches_on_error(self):
        calls = []

        def fake_run(argv):
            calls.append(list(map(str, argv)))
            if argv[0:2] == ["hdiutil", "attach"]:
                (Path(argv[-2]) / "Command Line Tools.pkg").touch()
            if argv[0:2] == ["pkgutil", "--expand-full"]:
                sdk_fixture(Path(argv[-1]), "26.5")
                sdk_fixture(Path(argv[-1]), "27.2")

        with patch.object(setup, "run", side_effect=fake_run):
            with self.assertRaisesRegex(RuntimeError, "build failed"):
                with setup.sdk_from_clt(Path("Command Line Tools.dmg")) as info:
                    self.assertEqual(info[1], "27.2")
                    raise RuntimeError("build failed")
        self.assertEqual(calls[-1][:2], ["hdiutil", "detach"])
        self.assertFalse(Path(calls[-1][-1]).exists())

    def test_pkg_archive_needs_no_mount(self):
        calls = []

        def fake_run(argv):
            calls.append(argv)
            sdk_fixture(Path(argv[-1]))

        with patch.object(setup, "run", side_effect=fake_run):
            with setup.sdk_from_clt(Path("Command Line Tools.pkg")) as info:
                self.assertEqual(info[1], "27.2")
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:2], ["pkgutil", "--expand-full"])

    def test_check_does_not_package_expand_upload_or_install(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            archive = root / "CLT.dmg"
            archive.touch()
            config = root / "rbuild.toml"
            config.write_text("[remote]\nhost='test-host'\n")
            argv = ["setup", "--config", str(config), "--clt-archive", str(archive), "--skip-packages", "--check"]
            probe_out = "Welcome to Ubuntu!\nmotd warning\nRBUILD_PROBE\tLinux\t/home/test\ntrailing banner\n"
            with patch.object(sys, "argv", argv), \
                    patch.object(setup.platform, "system", return_value="Darwin"), \
                    patch.object(setup.platform, "machine", return_value="arm64"), \
                    patch.object(setup.shutil, "which", return_value="/tool"), \
                    patch.object(setup, "ssh", return_value=subprocess.CompletedProcess([], 0, probe_out)) as ssh, \
                    patch.object(setup, "configure") as configure, \
                    patch.object(setup, "sdk_from_clt") as extract, \
                    contextlib.redirect_stdout(io.StringIO()):
                setup.main()
                configure.assert_not_called()
                extract.assert_not_called()
                self.assertEqual(ssh.call_count, 2)
                check_cmd = ssh.call_args_list[1].args[1]
                self.assertIn("bash -s -- --check", check_cmd)
                self.assertIn("--target aarch64-apple-darwin", check_cmd)
                self.assertIn("--skip-packages", check_cmd)
            self.assertEqual(sorted(p.name for p in root.iterdir()), ["CLT.dmg", "rbuild.toml"])

    def test_macos_setup_rejects_linux_before_connecting(self):
        with patch.object(sys, "argv", ["setup"]), \
                patch.object(setup.platform, "system", return_value="Linux"), \
                patch.object(setup, "ssh") as ssh, \
                contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                setup.main()
            ssh.assert_not_called()

    def test_remote_upload_quotes_paths_and_reuses_matching_content(self):
        with tempfile.TemporaryDirectory() as temporary:
            archive = Path(temporary) / "sdk.tar.gz"
            archive.write_bytes(b"sdk bytes")
            remote = "/remote/odd ' path/$(literal)/sdk.tar.gz"
            with patch.object(setup, "ssh", return_value=subprocess.CompletedProcess([], 0, "")) as ssh:
                setup.upload("test-host", archive, remote)
                self.assertIn(shlex.quote(remote), ssh.call_args_list[-1].args[1])
                self.assertIn(shlex.quote(remote + ".part"), ssh.call_args_list[-1].args[1])
            with patch.object(setup, "ssh", return_value=subprocess.CompletedProcess([], 0, setup.digest(archive))) as ssh:
                setup.upload("test-host", archive, remote)
                self.assertEqual(ssh.call_count, 1)

    def test_generated_environment_preserves_explicit_and_empty_values(self):
        command = '''source "$1"
            eval "$(default_env SDKROOT '/sdk/a space')"
            test "$SDKROOT" = '/sdk/a space'
            SDKROOT=''
            eval "$(default_env SDKROOT '/replacement')"
            test -z "$SDKROOT"
            SDKROOT='explicit'
            eval "$(default_env SDKROOT '/replacement')"
            test "$SDKROOT" = explicit
        '''
        environment = dict(os.environ)
        environment.pop("SDKROOT", None)
        subprocess.run(["bash", "-c", command, "test", ROOT / "scripts/setup-linux.sh"],
                       env=environment, check=True)

    def test_find_macos_compiler_ignores_cmake_clang_wrappers(self):
        with tempfile.TemporaryDirectory() as temporary:
            prefix = Path(temporary) / "setup"
            cross = prefix / "osxcross/target"
            bin_dir = cross / "bin"
            bin_dir.mkdir(parents=True)
            for name in (
                "arm64-apple-darwin27.2-clang",
                "arm64-apple-darwin27.2-cmake-clang",
                "x86_64-apple-darwin27.2-clang",
                "x86_64-apple-darwin27.2-cmake-clang",
            ):
                tool = bin_dir / name
                tool.write_text("#!/bin/sh\n")
                tool.chmod(0o755)
            command = '''source "$1"
                prefix="$2"
                toolchain=stable
                sdk=/fake/MacOSX27.2.sdk.tar.gz
                sdk_version=27.2
                deployment_target=12.0
                cross="$3"
                write_environment "$prefix/env.sh.new"
                source "$prefix/macos-env.sh.new"
                test "$CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER" = "$3/bin/arm64-apple-darwin27.2-clang"
                test "$CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER" = "$3/bin/x86_64-apple-darwin27.2-clang"
                case ":$PATH:" in *":$3/bin:"*) ;; *) exit 1 ;; esac
            '''
            subprocess.run(["bash", "-c", command, "test", ROOT / "scripts/setup-linux.sh", prefix, cross],
                           check=True)

    def test_invalid_deployment_target_fails_before_upload(self):
        args = type("Args", (), {"deployment_target": "10.15"})()
        with patch.object(setup, "upload") as upload:
            with self.assertRaisesRegex(ValueError, "supported version"):
                setup.configure(args, "host", "/prefix", "/runner", "aarch64-apple-darwin",
                                (Path("/SDK"), "27.2", "12.0"), Path("/cache"))
            upload.assert_not_called()

    def test_fallback_toml_loader_supports_system_python_39(self):
        sample = """
        # Comment before table
        [remote]
        host = "ubuntu-dev" # inline comment
        runner = '~/.local/bin/rbuild # literal'

        [env.set]
        CARGO_TARGET_DIR = "target/ubuntu-dev"
        """
        with patch.object(setup, "tomllib", None):
            parsed = setup.load_remote_config(sample)
        self.assertEqual(parsed["host"], "ubuntu-dev")
        self.assertEqual(parsed["runner"], "~/.local/bin/rbuild # literal")

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux bootstrap integration")
    def test_native_bootstrap_uses_no_sdk_and_only_activates_after_success(self):
        for fail in (False, True):
            with self.subTest(fail=fail), tempfile.TemporaryDirectory() as temporary:
                prefix = Path(temporary) / "setup"
                tools = prefix / "cargo/bin"
                tools.mkdir(parents=True)
                runner = Path(temporary) / "bin/rbuild"
                runner.parent.mkdir()
                runner.write_text("existing worker")
                macos_env = prefix / "macos-env.sh"
                macos_env.write_text("export EXISTING_MAC_SDK=preserved\n")
                audit = Path(temporary) / "audit"
                stub = tools / "stub"
                stub.write_text(f"#!{sys.executable}\n" + '''
import os, sys
from pathlib import Path
name = Path(sys.argv[0]).name
args = sys.argv[1:]
with open(os.environ['RBUILD_SETUP_TEST_AUDIT'], 'a') as out:
    out.write(name + ' ' + ' '.join(args) + '\\n')
if name == 'rustup' and '-vV' in args:
    print('host: x86_64-unknown-linux-gnu')
if name == 'cargo':
    if os.environ.get('RBUILD_SETUP_TEST_FAIL'): sys.exit(37)
    target = args[args.index('--target') + 1]
    root = Path(args[args.index('--target-dir') + 1])
    binary = root / target / 'release/rbuild'
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_text('#!/bin/sh\\necho rbuild-test\\n')
    binary.chmod(0o755)
''')
                stub.chmod(0o755)
                for name in ("rustup", "cargo", "cc", "c++", "make", "curl", "rsync", "ssh", "file", "flock", "sha256sum"):
                    (tools / name).symlink_to(stub)
                env = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"],
                           RBUILD_SETUP_TEST_AUDIT=str(audit))
                if fail:
                    env["RBUILD_SETUP_TEST_FAIL"] = "1"
                result = subprocess.run(["bash", ROOT / "scripts/setup-linux.sh", "--skip-packages",
                                         "--prefix", prefix, "--runner", runner], env=env,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                self.assertEqual(result.returncode, 37 if fail else 0, result.stdout + result.stderr)
                events = audit.read_text()
                self.assertNotIn("curl ", events)
                self.assertNotIn("target add", events)
                self.assertFalse((prefix / "macos-env.sh.new").exists())
                self.assertEqual(macos_env.read_text(), "export EXISTING_MAC_SDK=preserved\n")
                if fail:
                    self.assertEqual(runner.read_text(), "existing worker")
                else:
                    output = subprocess.check_output(["bash", "-c", 'source "$1"; echo "$EXISTING_MAC_SDK"',
                                                      "test", prefix / "env.sh"], text=True)
                    self.assertEqual(output.strip(), "preserved")


if __name__ == "__main__":
    unittest.main()
