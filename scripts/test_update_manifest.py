"""Black-box tests for the release update manifest CLI using temporary fixtures."""
import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "update_manifest.py"

PLATFORM_ASSETS = {
    "darwin-aarch64": "macOS-Apple-Silicon.app.tar.gz",
    "darwin-x86_64": "macOS-Intel.app.tar.gz",
    "windows-x86_64": "Windows-x64-setup.exe",
    "linux-x86_64": "Linux-x64.AppImage",
}

SIGNER_SHIM = r'''#!{python}
import base64
import json
import os
import pathlib
import sys

args = sys.argv[1:]
log = os.environ.get("FAKE_SIGNER_LOG")
if log:
    with open(log, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(args) + "\n")
if args[:2] != ["signer", "sign"] or len(args) != 3:
    sys.exit(64)
path = pathlib.Path(args[2])
if not path.is_file():
    sys.exit(65)
if any("secret-test-value" in arg for arg in args):
    sys.exit(66)
if not os.environ.get("TAURI_SIGNING_PRIVATE_KEY"):
    sys.exit(67)
if os.environ.get("TAURI_SIGNING_PRIVATE_KEY_PASSWORD") != os.environ.get("EXPECTED_SIGNER_PASSWORD"):
    sys.exit(68)
fail_on = os.environ.get("FAKE_SIGNER_FAIL_ON")
if fail_on == "*" or fail_on == path.name:
    print("simulated signer failure", file=sys.stderr)
    sys.exit(1)
if os.environ.get("FAKE_SIGNER_NO_SIG") == path.name:
    sys.exit(0)
signature = base64.b64encode(("signature:" + path.name).encode("utf-8")).decode("ascii")
path.with_name(path.name + ".sig").write_text(signature, encoding="utf-8")
'''


def fake_signature(filename):
    return base64.b64encode(("signature:" + filename).encode("utf-8")).decode("ascii")


class UpdateManifestTests(unittest.TestCase):
    def setUp(self):
        if not SCRIPT.exists():
            self.fail("scripts/update_manifest.py is missing")
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.assets = self.root / "dist" / "release"
        self.assets.mkdir(parents=True)
        (self.root / "scripts").mkdir()
        self.script = self.root / "scripts" / "update_manifest.py"
        shutil.copy2(SCRIPT, self.script)
        self.log = self.root / "fake-signer.log"
        self.write_versions()
        signer = self.root / "node_modules" / ".bin" / "tauri"
        signer.parent.mkdir(parents=True)
        signer.write_text(SIGNER_SHIM.format(python=sys.executable), encoding="utf-8")
        signer.chmod(0o755)

    def write_versions(self, package="2.3.0", cargo="2.3.0", tauri="2.3.0"):
        (self.root / "package.json").write_text(
            json.dumps({"name": "foxy-scout", "version": package}), encoding="utf-8"
        )
        (self.root / "src-tauri").mkdir(exist_ok=True)
        (self.root / "src-tauri" / "Cargo.toml").write_text(
            '[package]\nname = "foxy-scout"\nversion = "{}"\nedition = "2021"\n\n'
            '[dependencies]\nserde_json = "1"\nversion = "9.9.9"\n'.format(cargo),
            encoding="utf-8",
        )
        (self.root / "src-tauri" / "tauri.conf.json").write_text(
            json.dumps({"productName": "Foxy Scout", "version": tauri}), encoding="utf-8"
        )

    def write_assets(self, version="2.3.0"):
        for suffix in PLATFORM_ASSETS.values():
            (self.assets / "Foxy-Scout-{}-{}".format(version, suffix)).write_bytes(
                ("fixture " + suffix).encode("utf-8")
            )

    def run_cli(self, tag="v2.3.0", repo="frxyoz/Foxy-Scout", key="secret-test-value",
                password=None, env=None, omit=()):
        full_env = os.environ.copy()
        for name in (
            "GITHUB_REF_NAME",
            "GITHUB_REPOSITORY",
            "TAURI_SIGNING_PRIVATE_KEY",
            "TAURI_SIGNING_PRIVATE_KEY_PASSWORD",
            "FAKE_SIGNER_FAIL_ON",
            "FAKE_SIGNER_NO_SIG",
            "EXPECTED_SIGNER_PASSWORD",
        ):
            full_env.pop(name, None)
        values = {
            "GITHUB_REF_NAME": tag,
            "GITHUB_REPOSITORY": repo,
            "TAURI_SIGNING_PRIVATE_KEY": key,
        }
        if password is not None:
            values["TAURI_SIGNING_PRIVATE_KEY_PASSWORD"] = password
        for name, value in values.items():
            if name not in omit and value is not None:
                full_env[name] = value
        full_env["FAKE_SIGNER_LOG"] = str(self.log)
        if env:
            full_env.update(env)
        return subprocess.run(
            [sys.executable, str(self.script)],
            cwd=str(self.root),
            env=full_env,
            capture_output=True,
            text=True,
        )

    def signer_calls(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text(encoding="utf-8").splitlines()]

    def test_writes_four_exact_platform_urls_and_signatures(self):
        self.write_assets()
        (self.assets / "Foxy-Scout-2.3.0-macOS-Apple-Silicon.zip").write_bytes(b"zip")
        (self.assets / "Foxy-Scout-2.3.0-Linux-x64.deb").write_bytes(b"deb")
        result = self.run_cli(
            password="test-password",
            env={"EXPECTED_SIGNER_PASSWORD": "test-password"},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        manifest = json.loads((self.assets / "latest.json").read_text(encoding="utf-8"))
        expected = {
            "version": "2.3.0",
            "platforms": {},
        }
        for platform, suffix in PLATFORM_ASSETS.items():
            filename = "Foxy-Scout-2.3.0-" + suffix
            expected["platforms"][platform] = {
                "signature": fake_signature(filename),
                "url": "https://github.com/frxyoz/Foxy-Scout/releases/download/v2.3.0/"
                       + filename,
            }
        self.assertEqual(manifest, expected)
        self.assertNotIn("deb", json.dumps(manifest))
        self.assertNotIn("zip", json.dumps(manifest))
        expected_files = {
            (self.assets / ("Foxy-Scout-2.3.0-" + suffix)).resolve()
            for suffix in PLATFORM_ASSETS.values()
        }
        calls = self.signer_calls()
        self.assertEqual(len(calls), 4)
        self.assertEqual({Path(call[2]).resolve() for call in calls}, expected_files)
        for call in calls:
            self.assertEqual(call[:2], ["signer", "sign"])
        self.assertNotIn("secret-test-value", result.stdout + result.stderr)

    def test_missing_asset_fails_without_manifest(self):
        for suffix in PLATFORM_ASSETS.values():
            with self.subTest(suffix=suffix):
                self.write_assets()
                target = self.assets / ("Foxy-Scout-2.3.0-" + suffix)
                target.unlink()
                result = self.run_cli()
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse((self.assets / "latest.json").exists())
                self.assertEqual(self.signer_calls(), [])
                self.assertNotIn("secret-test-value", result.stdout + result.stderr)

    def test_wrong_tag_or_inconsistent_versions_fail_without_manifest(self):
        self.write_assets()
        cases = [
            ("wrong tag", {"tag": "v2.3.1"}, {}),
            ("package mismatch", {}, {"package": "2.3.1"}),
            ("cargo mismatch", {}, {"cargo": "2.3.1"}),
            ("tauri config mismatch", {}, {"tauri": "2.3.1"}),
        ]
        for label, run_options, versions in cases:
            with self.subTest(label=label):
                self.write_versions(**versions)
                result = self.run_cli(**run_options)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse((self.assets / "latest.json").exists())
                self.assertEqual(self.signer_calls(), [])
                self.assertNotIn("secret-test-value", result.stdout + result.stderr)

    def test_missing_environment_inputs_fail_without_signing(self):
        self.write_assets()
        for name in (
            "GITHUB_REF_NAME",
            "GITHUB_REPOSITORY",
            "TAURI_SIGNING_PRIVATE_KEY",
        ):
            with self.subTest(name=name):
                result = self.run_cli(omit=(name,))
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse((self.assets / "latest.json").exists())
                self.assertEqual(self.signer_calls(), [])
                self.assertNotIn("secret-test-value", result.stdout + result.stderr)

    def test_signing_failure_leaves_no_usable_manifest(self):
        cases = [
            ("signer exits nonzero", {"FAKE_SIGNER_FAIL_ON": "Foxy-Scout-2.3.0-Windows-x64-setup.exe"}),
            ("signer writes no signature", {"FAKE_SIGNER_NO_SIG": "Foxy-Scout-2.3.0-Windows-x64-setup.exe"}),
        ]
        for label, env in cases:
            with self.subTest(label=label):
                self.write_assets()
                (self.assets / "latest.json").write_text(
                    '{"version":"9.9.9","platforms":{}}\n', encoding="utf-8"
                )
                result = self.run_cli(env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse((self.assets / "latest.json").exists())
                self.assertGreaterEqual(len(self.signer_calls()), 1)
                self.assertNotIn("secret-test-value", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
