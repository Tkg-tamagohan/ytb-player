#!/usr/bin/env python3
"""FFmpeg 9.1 系 LGPL shared ビルドを固定 URL と SHA-256 で取得して検査する。"""

from __future__ import annotations

import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TAG = "autobuild-2026-12-02-15-56"
BASE = f"https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/{TAG}"
ASSETS = {
    "windows": {
        "name": "ffmpeg-n9.1-7-gb19b76de55-win64-lgpl-shared-9.1.zip",
        "sha256": "22d3dc1b72e6c9c4f84034450dd98fb9c138583739d4dc5dd4c8aff19054bd52",
    },
    "linux": {
        "name": "ffmpeg-n9.1-7-gb19b76de55-linux64-lgpl-shared-9.1.tar.xz",
        "sha256": "73aedeaaa68e6e745ce9e1b1425166a7f4c8c8a9be48c5fb81a23e2306340c3a",
    },
}


def host_key() -> str:
    system = platform.system().lower()
    if system.startswith("windows"):
        return "windows"
    if system == "linux":
        return "linux"
    raise SystemExit(f"unsupported host: {platform.system()}")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def download(url: str, target: Path) -> None:
    with urllib.request.urlopen(url, timeout=120) as response, target.open("wb") as file:
        shutil.copyfileobj(response, file)


def extract_archive(archive: Path, destination: Path) -> None:
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as zf:
            for member in zf.infolist():
                member_path = destination / member.filename
                if not member_path.resolve().is_relative_to(destination.resolve()):
                    raise RuntimeError(f"unsafe zip member: {member.filename}")
            zf.extractall(destination)
        return
    with tarfile.open(archive) as tf:
        tf.extractall(destination, filter="data")


def find_install_root(extract_dir: Path) -> Path:
    exe_name = "ffmpeg.exe" if host_key() == "windows" else "ffmpeg"
    for child in extract_dir.iterdir():
        if child.is_dir() and (child / "bin" / exe_name).exists():
            return child
    raise RuntimeError("extracted FFmpeg install root was not found")


def inspect_ffmpeg(install_root: Path) -> dict[str, object]:
    exe_name = "ffmpeg.exe" if host_key() == "windows" else "ffmpeg"
    binary = install_root / "bin" / exe_name
    env = os.environ.copy()
    if host_key() == "windows":
        env["PATH"] = str(install_root / "bin") + os.pathsep + env.get("PATH", "")
    else:
        env["LD_LIBRARY_PATH"] = str(install_root / "lib") + os.pathsep + env.get("LD_LIBRARY_PATH", "")
    result = subprocess.run(
        [str(binary), "-hide_banner", "-version"],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
    )
    output = result.stdout + result.stderr
    configuration = next((line for line in output.splitlines() if line.startswith("configuration:")), "")
    if not configuration:
        raise RuntimeError("ffmpeg -version did not include a configuration line")
    if "--enable-gpl" in configuration:
        raise RuntimeError("GPL-enabled FFmpeg build is not allowed")
    if "--enable-nonfree" in configuration:
        raise RuntimeError("nonfree FFmpeg build is not allowed")
    if "--enable-shared" not in configuration:
        raise RuntimeError("FFmpeg build is not a shared-library build")
    if host_key() == "windows":
        dlls = sorted((install_root / "bin").glob("av*.dll")) + sorted((install_root / "bin").glob("sw*.dll"))
        if not dlls:
            raise RuntimeError("shared FFmpeg DLLs were not found")
    else:
        shared_libs = sorted((install_root / "lib").glob("libav*.so*")) + sorted((install_root / "lib").glob("libsw*.so*"))
        if not shared_libs:
            raise RuntimeError("shared FFmpeg libraries were not found")
    return {
        "configuration": configuration.removeprefix("configuration:").strip(),
        "version_line": output.splitlines()[0] if output.splitlines() else "",
    }


def main() -> int:
    key = host_key()
    asset = ASSETS[key]
    url = f"{BASE}/{asset['name']}"
    target = ROOT / ".ffmpeg-cache" / key / "ffmpeg"
    marker = target / ".ytb-ffmpeg-sha256"
    if marker.exists() and marker.read_text(encoding="utf-8").strip() == asset["sha256"]:
        inspection = inspect_ffmpeg(target)
    else:
        with tempfile.TemporaryDirectory(prefix="ytb-ffmpeg-") as temp:
            temp_dir = Path(temp)
            archive = temp_dir / asset["name"]
            print(f"[INFO] downloading {url}")
            download(url, archive)
            actual = sha256_file(archive)
            if actual != asset["sha256"]:
                raise RuntimeError(f"SHA-256 mismatch: expected {asset['sha256']}, got {actual}")
            extract_dir = temp_dir / "extract"
            extract_dir.mkdir()
            extract_archive(archive, extract_dir)
            install_root = find_install_root(extract_dir)
            inspection = inspect_ffmpeg(install_root)
            if target.exists():
                shutil.rmtree(target)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(str(install_root), target)
            marker.write_text(asset["sha256"] + "\n", encoding="utf-8")
    manifest = {
        "ffmpeg_series": "9.1",
        "release_tag": TAG,
        "asset_url": url,
        "sha256": asset["sha256"],
        "install_root": str(target),
        **inspection,
    }
    manifest_path = target / "ytb-ffmpeg-manifest.json"
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"[OK] FFmpeg LGPL shared verified: {target}")
    print(f"[OK] sha256: {asset['sha256']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
