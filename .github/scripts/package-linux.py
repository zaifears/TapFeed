#!/usr/bin/env python3
"""Package TapFeed for Linux:
  1. dist/TapFeed-<version>-linux-<arch>.deb   (Debian / Ubuntu / Mint)
  2. dist/TapFeed-<version>-linux-<arch>.tar.gz (portable binary for any distro)
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

DESKTOP_ENTRY = """[Desktop Entry]
Type=Application
Name=TapFeed
Comment=Watch your Tapo camera live and browse SD card recordings
Exec=tapfeed
Icon=tapfeed
Terminal=false
Categories=AudioVideo;Video;Network;
StartupWMClass=tapfeed
"""

PORTABLE_README = """TapFeed for Linux (portable build)
==================================

1. Install runtime libraries from your distro package manager:
   - Debian / Ubuntu:
     sudo apt install libwebkit2gtk-4.1-0 libgtk-3-0 libmpv2 libsecret-1-0
   - Fedora:
     sudo dnf install webkit2gtk4.1 gtk3 mpv-libs libsecret
   - Arch Linux:
     sudo pacman -S webkit2gtk-4.1 gtk3 mpv libsecret

2. Run:
   ./tapfeed
"""


def deb_arch(arch: str) -> str:
    return {"x86_64": "amd64", "aarch64": "arm64", "arm64": "arm64"}.get(arch, arch)


def deb_version(version: str) -> str:
    # In Debian version sorting, 2.4.0~rc.1 sorts before 2.4.0 final.
    return version.replace("-", "~", 1)


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("Usage: package-linux.py <version> <arch>")
    version = sys.argv[1].lstrip("v")
    arch = sys.argv[2]

    exe_src = ROOT / "desktop" / "target" / "release" / "tapfeed"
    if not exe_src.exists():
        raise FileNotFoundError(f"Missing compiled binary: {exe_src}")

    dist_dir = ROOT / "dist"
    dist_dir.mkdir(parents=True, exist_ok=True)

    work = ROOT / "build" / f"linux-{arch}"
    shutil.rmtree(work, ignore_errors=True)

    # ------------------------------------------------------------------ 1. .deb
    pkg_root = work / "deb"
    bin_dir = pkg_root / "usr" / "bin"
    apps_dir = pkg_root / "usr" / "share" / "applications"
    icon_512 = pkg_root / "usr" / "share" / "icons" / "hicolor" / "512x512" / "apps"
    icon_128 = pkg_root / "usr" / "share" / "icons" / "hicolor" / "128x128" / "apps"
    debian_dir = pkg_root / "DEBIAN"
    for d in (bin_dir, apps_dir, icon_512, icon_128, debian_dir):
        d.mkdir(parents=True, exist_ok=True)

    shutil.copy2(exe_src, bin_dir / "tapfeed")
    os.chmod(bin_dir / "tapfeed", 0o755)

    (apps_dir / "tapfeed.desktop").write_text(DESKTOP_ENTRY, encoding="utf-8")
    shutil.copy2(ROOT / "assets" / "tapfeed-512.png", icon_512 / "tapfeed.png")
    shutil.copy2(ROOT / "desktop" / "ui" / "img" / "logo-128.png", icon_128 / "tapfeed.png")

    installed_kb = max(1, sum(f.stat().st_size for f in pkg_root.rglob("*") if f.is_file()) // 1024)
    control = (
        f"Package: tapfeed\n"
        f"Version: {deb_version(version)}\n"
        f"Section: video\n"
        f"Priority: optional\n"
        f"Architecture: {deb_arch(arch)}\n"
        f"Installed-Size: {installed_kb}\n"
        f"Depends: libwebkit2gtk-4.1-0, libgtk-3-0, libmpv2 | libmpv1, libsecret-1-0, libx11-6, xdg-utils\n"
        f"Recommends: gnome-keyring | kwalletmanager\n"
        f"Maintainer: zaifears <alshahoriar.hossain@gmail.com>\n"
        f"Homepage: https://github.com/zaifears/TapFeed\n"
        f"Description: Watch a Tapo camera live and browse its SD card recordings\n"
        f" TapFeed connects locally to TP-Link Tapo cameras for low-latency RTSP live\n"
        f" view, two-way audio, PTZ controls, and SD card recording playback.\n"
    )
    (debian_dir / "control").write_text(control, encoding="utf-8")
    os.chmod(debian_dir, 0o755)
    os.chmod(debian_dir / "control", 0o644)

    deb_out = dist_dir / f"TapFeed-{version}-linux-{arch}.deb"
    subprocess.run(["dpkg-deb", "-Zxz", "--build", "--root-owner-group", str(pkg_root), str(deb_out)], check=True)
    print(f"Created {deb_out} ({deb_out.stat().st_size / 1e6:.1f} MB)")

    # --------------------------------------------------------------- 2. .tar.gz
    tar_folder = f"TapFeed-{version}-linux-{arch}"
    tar_stage = work / tar_folder
    tar_stage.mkdir(parents=True, exist_ok=True)
    shutil.copy2(exe_src, tar_stage / "tapfeed")
    os.chmod(tar_stage / "tapfeed", 0o755)
    (tar_stage / "tapfeed.desktop").write_text(DESKTOP_ENTRY, encoding="utf-8")
    shutil.copy2(ROOT / "assets" / "tapfeed-512.png", tar_stage / "tapfeed.png")
    (tar_stage / "README.txt").write_text(PORTABLE_README, encoding="utf-8")

    def normalize_owner(ti: tarfile.TarInfo) -> tarfile.TarInfo:
        ti.uid = 0
        ti.gid = 0
        ti.uname = "root"
        ti.gname = "root"
        return ti

    tar_out = dist_dir / f"{tar_folder}.tar.gz"
    with tarfile.open(tar_out, "w:gz") as tf:
        tf.add(tar_stage, arcname=tar_folder, filter=normalize_owner)
    print(f"Created {tar_out} ({tar_out.stat().st_size / 1e6:.1f} MB)")


if __name__ == "__main__":
    main()
