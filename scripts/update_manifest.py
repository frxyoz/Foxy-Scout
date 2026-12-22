"""Sign final release platform assets and write the updater latest.json manifest."""
import json
import os
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RELEASE_DIR = ROOT / "dist" / "release"
SIGNER = ROOT / "node_modules" / ".bin" / "tauri"

PLATFORM_ASSETS = (
    ("darwin-aarch64", "macOS-Apple-Silicon.app.tar.gz"),
    ("darwin-x86_64", "macOS-Intel.app.tar.gz"),
    ("windows-x86_64", "Windows-x64-setup.exe"),
    ("linux-x86_64", "Linux-x64.AppImage"),
)


def read_package_version():
    path = ROOT / "package.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    version = data.get("version")
    if not isinstance(version, str) or not version:
        raise SystemExit("package.json is missing a version")
    return version


def read_cargo_version():
    path = ROOT / "src-tauri" / "Cargo.toml"
    in_package = False
    for line in path.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if stripped.startswith("["):
            in_package = stripped == "[package]"
            continue
        if in_package:
            match = re.match(r'^version\s*=\s*"([^"]+)"\s*(?:#.*)?$', stripped)
            if match:
                return match.group(1)
    raise SystemExit("Cargo.toml is missing [package] version")


def read_tauri_version():
    path = ROOT / "src-tauri" / "tauri.conf.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    version = data.get("version")
    if not isinstance(version, str) or not version:
        raise SystemExit("tauri.conf.json is missing a version")
    return version


def main():
    manifest_path = RELEASE_DIR / "latest.json"
    temp_path = RELEASE_DIR / "latest.json.tmp"
    if manifest_path.exists():
        manifest_path.unlink()
    if temp_path.exists():
        temp_path.unlink()

    tag = os.environ.get("GITHUB_REF_NAME", "")
    repository = os.environ.get("GITHUB_REPOSITORY", "")
    private_key = os.environ.get("TAURI_SIGNING_PRIVATE_KEY", "")
    missing = [
        name
        for name, value in (
            ("GITHUB_REF_NAME", tag),
            ("GITHUB_REPOSITORY", repository),
            ("TAURI_SIGNING_PRIVATE_KEY", private_key),
        )
        if not value
    ]
    if missing:
        raise SystemExit("Missing required environment variable(s): " + ", ".join(missing))
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository):
        raise SystemExit("GITHUB_REPOSITORY must be in owner/repo form")

    versions = {
        "package.json": read_package_version(),
        "src-tauri/Cargo.toml": read_cargo_version(),
        "src-tauri/tauri.conf.json": read_tauri_version(),
    }
    if len(set(versions.values())) != 1:
        details = ", ".join(f"{name}={value}" for name, value in versions.items())
        raise SystemExit("Version mismatch across release files: " + details)
    version = next(iter(versions.values()))
    expected_tag = "v" + version
    if tag != expected_tag:
        raise SystemExit(f"Tag {tag} does not match expected {expected_tag}")

    if not SIGNER.is_file():
        raise SystemExit("Tauri signer CLI is missing; run npm ci first")

    assets = {}
    missing_assets = []
    for platform, suffix in PLATFORM_ASSETS:
        filename = f"Foxy-Scout-{version}-{suffix}"
        path = RELEASE_DIR / filename
        if not path.is_file():
            missing_assets.append(filename)
        assets[platform] = path
    if missing_assets:
        raise SystemExit("Missing release asset(s): " + ", ".join(missing_assets))

    signer_env = os.environ.copy()
    platforms = {}
    for platform, _suffix in PLATFORM_ASSETS:
        asset = assets[platform]
        signature_path = asset.with_name(asset.name + ".sig")
        if signature_path.exists():
            signature_path.unlink()
        try:
            result = subprocess.run(
                [str(SIGNER), "signer", "sign", str(asset)],
                cwd=str(ROOT),
                env=signer_env,
                capture_output=True,
                text=True,
            )
        except OSError as error:
            raise SystemExit(f"Could not run Tauri signer for {asset.name}: {error}")
        if result.returncode != 0:
            raise SystemExit(
                f"Failed to sign {asset.name} with Tauri signer (exit {result.returncode})"
            )
        if not signature_path.is_file():
            raise SystemExit(f"Tauri signer did not write a signature for {asset.name}")
        signature = signature_path.read_text(encoding="utf-8").strip()
        if not signature:
            raise SystemExit(f"Tauri signer wrote an empty signature for {asset.name}")
        platforms[platform] = {
            "signature": signature,
            "url": f"https://github.com/{repository}/releases/download/{tag}/{asset.name}",
        }

    manifest = {"version": version, "platforms": platforms}
    try:
        temp_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        os.replace(str(temp_path), str(manifest_path))
    finally:
        if temp_path.exists():
            temp_path.unlink()


if __name__ == "__main__":
    main()
