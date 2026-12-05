r"""Freeze tapo_helper.py (PyInstaller, one folder) and zip it for the desktop build.

Output: vendor/helper/tapo-helper.zip, which desktop/build.rs packs into TapFeed.exe.
Run with the project's .venv:  .venv\Scripts\python.exe helper\build_helper.py
"""

import os
import shutil
import stat
import subprocess
import sys
import sysconfig
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORK = ROOT / "build" / "helper"
DIST = WORK / "dist" / "tapo-helper"
OUT = ROOT / "vendor" / "helper" / "tapo-helper.zip"


def up_to_date() -> bool:
    """Zip newer than the helper sources and site-packages (pip touches the folder)."""
    if not OUT.exists() or "--force" in sys.argv:
        return False
    inputs = [*(ROOT / "helper").glob("*.py"), Path(sysconfig.get_paths()["purelib"])]
    return all(p.stat().st_mtime < OUT.stat().st_mtime for p in inputs)


def main() -> None:
    if up_to_date():
        print(f"{OUT} is up to date (use --force to rebuild)")
        return
    shutil.rmtree(WORK, ignore_errors=True)
    subprocess.run(
        [
            sys.executable, "-m", "PyInstaller",
            "--noconfirm", "--clean", "--onedir", "--console",
            "--name", "tapo-helper",
            "--paths", str(ROOT / "helper"),
            "--hidden-import", "errors",
            "--exclude-module", "tkinter",
            "--exclude-module", "customtkinter",
            "--exclude-module", "PIL",
            "--exclude-module", "vlc",
            "--distpath", str(WORK / "dist"),
            "--workpath", str(WORK / "work"),
            "--specpath", str(WORK),
            str(ROOT / "helper" / "tapo_helper.py"),
        ],
        check=True,
    )
    OUT.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(OUT, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        if sys.platform == "win32":
            for f in sorted(DIST.rglob("*")):
                if f.is_file():
                    z.write(f, f.relative_to(DIST).as_posix())
        else:
            # Preserve Unix symlinks (e.g. macOS Python.framework/Versions/Current -> 3.13)
            # and executable mode bits instead of dropping symlinked directories.
            entries: list[Path] = []
            for root, dirs, files in os.walk(DIST, followlinks=False):
                rp = Path(root)
                for d in dirs:
                    dp = rp / d
                    if dp.is_symlink():
                        entries.append(dp)
                for fn in files:
                    entries.append(rp / fn)
            for f in sorted(entries):
                rel = f.relative_to(DIST).as_posix()
                if f.is_symlink():
                    zi = zipfile.ZipInfo(rel)
                    zi.create_system = 3  # Unix
                    zi.external_attr = (stat.S_IFLNK | 0o777) << 16
                    z.writestr(zi, os.readlink(f))
                elif f.is_file():
                    z.write(f, rel)
    print(f"wrote {OUT} ({OUT.stat().st_size / 1e6:.1f} MB)")


if __name__ == "__main__":
    main()
