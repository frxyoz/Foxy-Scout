"""Check the native bundle and stage named release assets for GitHub Actions."""
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
version = json.loads((ROOT / "package.json").read_text())["version"]
platform = os.environ["FSS_PLATFORM"]
bundle = ROOT / "src-tauri/target/release/bundle"
out = ROOT / "dist/release"
out.mkdir(parents=True, exist_ok=True)
prefix = f"Foxy-Scout-{version}-{platform}"
if sys.platform == "darwin":
    app = bundle / "macos/Foxy Scout.app"
    subprocess.run(["codesign", "--force", "--deep", "--sign", "-", str(app)], check=True)
    subprocess.run(["codesign", "--verify", "--deep", "--strict", str(app)], check=True)
    subprocess.run([str(app / "Contents/MacOS/foxy-reader"), "--version"], check=True)
    subprocess.run(["ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", str(app), str(out / f"{prefix}.zip")], check=True)
    env = os.environ.copy()
    env["COPYFILE_DISABLE"] = "1"
    subprocess.run(
        ["tar", "-czf", str(out / f"{prefix}.app.tar.gz"), "-C", str(bundle / "macos"), "Foxy Scout.app"],
        check=True,
        env=env,
    )
elif sys.platform == "win32":
    installers = list((bundle / "nsis").glob("*.exe"))
    if len(installers) != 1:
        raise SystemExit("Expected exactly one Windows installer")
    # Verify the reader placed beside the release executable before packaging.
    subprocess.run([str(ROOT / "src-tauri/target/release/foxy-reader.exe"), "--version"], check=True)
    shutil.copy2(installers[0], out / f"{prefix}-setup.exe")
else:
    for kind, extension in [("deb", ".deb"), ("appimage", ".AppImage")]:
        matches = list((bundle / kind).glob(f"*{extension}"))
        if len(matches) != 1:
            raise SystemExit(f"Expected exactly one {kind} bundle")
        shutil.copy2(matches[0], out / f"{prefix}{extension}")
    # Running the AppImage's reader catches missing Python shared libraries and
    # incorrect sidecar locations without requiring a graphical desktop session.
    image = out / f"{prefix}.AppImage"
    image.chmod(0o755)
    extract = ROOT / "build/appimage-check"
    extract.mkdir(parents=True, exist_ok=True)
    subprocess.run([str(image), "--appimage-extract"], cwd=extract, check=True, stdout=subprocess.DEVNULL)
    readers = list((extract / "squashfs-root").rglob("foxy-reader"))
    if len(readers) != 1:
        raise SystemExit("Expected exactly one bundled save reader")
    subprocess.run([str(readers[0]), "--version"], check=True)
