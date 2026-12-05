r"""Freeze tapo_helper.py (PyInstaller, one folder) and zip it for the desktop build.

Output: vendor/helper/tapo-helper.zip, which desktop/build.rs packs into TapFeed.exe.
Run with the project's .venv:  .venv\Scripts\python.exe helper\build_helper.py
"""

import json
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

    if sys.platform == "darwin":
        _fix_macos_openssl(DIST / "_internal")

    _smoke_test_frozen_helper(DIST / ("tapo-helper.exe" if sys.platform == "win32" else "tapo-helper"))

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


def _fix_macos_openssl(internal: Path) -> None:
    """Ensure _internal/libssl.3.dylib is modern enough for cryptography's _rust.abi3.so.

    On Intel macOS python.org frameworks, Python bundles OpenSSL 3.0.x while
    cryptography wheels link against OpenSSL 3.2+ (_SSL_get0_group_name).
    """
    ssl_dst = internal / "libssl.3.dylib"
    crypto_dst = internal / "libcrypto.3.dylib"
    if not ssl_dst.exists():
        return
    syms = subprocess.run(["nm", "-gU", str(ssl_dst)], capture_output=True, text=True)
    if "_SSL_get0_group_name" in syms.stdout:
        return

    candidates: list[Path] = []
    purelib = Path(sysconfig.get_paths()["purelib"])
    for base in [purelib, Path(sysconfig.get_paths()["platlib"])]:
        d = base / "cryptography" / ".dylibs"
        if (d / "libssl.3.dylib").exists() and (d / "libcrypto.3.dylib").exists():
            candidates.append(d)
    brew = subprocess.run(["brew", "--prefix", "openssl@3"], capture_output=True, text=True)
    if brew.returncode == 0 and brew.stdout.strip():
        d = Path(brew.stdout.strip()) / "lib"
        if (d / "libssl.3.dylib").exists() and (d / "libcrypto.3.dylib").exists():
            candidates.append(d)

    for src_dir in candidates:
        chk = subprocess.run(["nm", "-gU", str(src_dir / "libssl.3.dylib")], capture_output=True, text=True)
        if "_SSL_get0_group_name" not in chk.stdout:
            continue
        print(f"Upgrading bundled OpenSSL 3 dylibs from {src_dir}")
        shutil.copy2(src_dir / "libcrypto.3.dylib", crypto_dst)
        shutil.copy2(src_dir / "libssl.3.dylib", ssl_dst)
        os.chmod(crypto_dst, 0o755)
        os.chmod(ssl_dst, 0o755)
        subprocess.run(["install_name_tool", "-id", "@loader_path/libcrypto.3.dylib", str(crypto_dst)], check=True)
        subprocess.run(["install_name_tool", "-id", "@loader_path/libssl.3.dylib", str(ssl_dst)], check=True)
        otool = subprocess.run(["otool", "-L", str(ssl_dst)], capture_output=True, text=True, check=True).stdout
        for line in otool.splitlines()[1:]:
            dep = line.strip().split(" (", 1)[0].strip()
            if "libcrypto.3.dylib" in dep and dep != "@loader_path/libcrypto.3.dylib":
                subprocess.run(
                    ["install_name_tool", "-change", dep, "@loader_path/libcrypto.3.dylib", str(ssl_dst)],
                    check=True,
                )
        subprocess.run(["codesign", "--force", "--sign", "-", str(crypto_dst)], check=True)
        subprocess.run(["codesign", "--force", "--sign", "-", str(ssl_dst)], check=True)
        return


def _smoke_test_frozen_helper(exe: Path) -> None:
    proc = subprocess.run(
        [str(exe)],
        input='{"id":1,"cmd":"hello"}\n{"id":2,"cmd":"shutdown"}\n',
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"Frozen helper exited with {proc.returncode}:\n{proc.stderr}")
    first = next((ln for ln in proc.stdout.splitlines() if ln.strip()), "")
    msg = json.loads(first) if first else {}
    if not msg.get("ok"):
        raise RuntimeError(f"Frozen helper hello failed: stdout={proc.stdout!r} stderr={proc.stderr!r}")
    print(f"frozen helper self-test ok: {msg.get('result')}")


if __name__ == "__main__":
    main()
