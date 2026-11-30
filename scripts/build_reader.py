"""Freeze the save reader for the current native target. Run with Python 3.12+."""
import hashlib
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
if sys.version_info < (3, 12):
    raise SystemExit("Building the save reader requires Python 3.12 or newer.")
version = subprocess.check_output(["rustc", "-vV"], text=True)
host = next(line.split(": ", 1)[1] for line in version.splitlines() if line.startswith("host: "))
target = os.environ.get("TAURI_ENV_TARGET_TRIPLE", host)
if target != host:
    raise SystemExit(f"The reader must be built natively ({host}), not cross-compiled for {target}.")
suffix = ".exe" if sys.platform == "win32" else ""
output = ROOT / "src-tauri" / "binaries" / f"foxy-reader-{target}{suffix}"
# Content stamp avoids freezing again during repeated local frontend builds.
inputs = [ROOT / "reader/main.py", ROOT / "reader/requirements.txt", Path(__file__)]
stamp = hashlib.sha256(b"".join(p.read_bytes() for p in inputs) + sys.version.encode()).hexdigest()
stamp_path = output.with_suffix(output.suffix + ".stamp")
if output.exists() and stamp_path.exists() and stamp_path.read_text() == stamp:
    print(f"Save reader is current: {target}")
    raise SystemExit(0)
subprocess.run([sys.executable, "-m", "pip", "install", "-r", str(ROOT / "reader/requirements.txt")], check=True)
build = ROOT / "build" / "reader"
subprocess.run([
    sys.executable, "-m", "PyInstaller", "--noconfirm", "--clean", "--onefile",
    "--name", "foxy-reader", "--collect-submodules", "fmsave", "--copy-metadata", "fmsave",
    "--distpath", str(build / "dist"), "--workpath", str(build / "work"),
    "--specpath", str(build), str(ROOT / "reader/main.py"),
], cwd=ROOT, check=True)
output.parent.mkdir(parents=True, exist_ok=True)
staged = output.with_suffix(output.suffix + ".tmp")
shutil.copy2(build / "dist" / f"foxy-reader{suffix}", staged)
os.replace(staged, output)
subprocess.run([str(output), "--version"], check=True)
stamp_path.write_text(stamp)
