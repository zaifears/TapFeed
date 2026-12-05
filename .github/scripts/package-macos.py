#!/usr/bin/env python3
"""Package TapFeed.app and TapFeed-<version>-macos-<arch>.dmg on macOS.

Bundles libmpv.2.dylib and all transitive Homebrew dylibs into
TapFeed.app/Contents/Frameworks, rewrites Mach-O load commands to @loader_path,
verifies zero external Homebrew paths remain, ad-hoc signs the bundle, and
creates a compressed drag-to-Applications .dmg.
"""

from __future__ import annotations

import os
import plistlib
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def run(cmd: list[str], **kwargs) -> str:
    res = subprocess.run(cmd, check=True, text=True, capture_output=True, **kwargs)
    return res.stdout.strip()


def make_icns(png_1024: Path, out_icns: Path, work: Path) -> None:
    iconset = work / "TapFeed.iconset"
    iconset.mkdir(parents=True, exist_ok=True)
    sizes = [16, 32, 128, 256, 512]
    for s in sizes:
        run(["sips", "-z", str(s), str(s), str(png_1024), "--out", str(iconset / f"icon_{s}x{s}.png")])
        s2 = s * 2
        run(["sips", "-z", str(s2), str(s2), str(png_1024), "--out", str(iconset / f"icon_{s}x{s}@2x.png")])
    run(["iconutil", "-c", "icns", str(iconset), "-o", str(out_icns)])


def is_system_dep(dep: str) -> bool:
    return dep.startswith(("/System/Library/", "/usr/lib/"))


def otool_deps(binary: Path) -> list[str]:
    out = run(["otool", "-L", str(binary)])
    deps: list[str] = []
    for line in out.splitlines()[1:]:
        line = line.strip()
        if not line:
            continue
        path = line.split(" (", 1)[0].strip()
        deps.append(path)
    return deps


def resolve_dep(dep: str, parent: Path, search_dirs: list[Path]) -> Path:
    if dep.startswith("@loader_path/"):
        cand = parent.parent / dep.removeprefix("@loader_path/")
        if cand.exists():
            return cand.resolve()
    if dep.startswith("@rpath/"):
        sub = dep.removeprefix("@rpath/")
        for d in [parent.parent, *search_dirs]:
            cand = d / sub
            if cand.exists():
                return cand.resolve()
    p = Path(dep)
    if p.exists():
        return p.resolve()
    for d in search_dirs:
        cand = d / p.name
        if cand.exists():
            return cand.resolve()
    raise FileNotFoundError(f"Could not resolve dylib dependency {dep} (needed by {parent})")


def bundle_libmpv(root_mpv: Path, frameworks_dir: Path, search_dirs: list[Path], arch: str) -> str:
    frameworks_dir.mkdir(parents=True, exist_ok=True)
    # Map resolved source path -> destination filename inside Frameworks
    copied: dict[Path, str] = {}
    used_names: dict[str, Path] = {}
    queue: list[tuple[Path, str]] = [(root_mpv.resolve(), "libmpv.2.dylib")]

    while queue:
        src, dst_name = queue.pop(0)
        if src in copied:
            continue
        if dst_name in used_names and used_names[dst_name] != src:
            raise RuntimeError(f"Dylib basename collision: {dst_name} ({used_names[dst_name]} vs {src})")
        used_names[dst_name] = src
        copied[src] = dst_name
        dst = frameworks_dir / dst_name
        shutil.copy2(src, dst)
        os.chmod(dst, 0o755)

        for dep in otool_deps(src):
            if is_system_dep(dep):
                continue
            dep_real = resolve_dep(dep, src, search_dirs)
            if dep_real == src:
                continue
            dep_name = dep_real.name
            if dep_real not in copied:
                queue.append((dep_real, dep_name))

    # Rewrite install names and dependency paths to @loader_path/<name>
    for src, dst_name in copied.items():
        dst = frameworks_dir / dst_name
        run(["install_name_tool", "-id", f"@loader_path/{dst_name}", str(dst)])
        for dep in otool_deps(dst):
            if is_system_dep(dep) or dep == f"@loader_path/{dst_name}":
                continue
            dep_real = resolve_dep(dep, src, search_dirs)
            if dep_real == src:
                continue
            target_name = copied[dep_real]
            run(["install_name_tool", "-change", dep, f"@loader_path/{target_name}", str(dst)])

    # Strict audit: zero external paths, matching arch, and detect highest minos
    max_minos = (11, 0)
    for dst in sorted(frameworks_dir.glob("*.dylib")):
        archs = run(["lipo", "-archs", str(dst)]).split()
        if arch not in archs:
            raise RuntimeError(f"Architecture mismatch in {dst.name}: expected {arch}, got {archs}")
        for dep in otool_deps(dst):
            if dep.startswith(("/opt/homebrew", "/usr/local", "@rpath")):
                raise RuntimeError(f"Unrewritten external dependency in {dst.name}: {dep}")
        vtool = subprocess.run(["vtool", "-show-build", str(dst)], capture_output=True, text=True)
        for line in vtool.stdout.splitlines():
            s = line.strip()
            if s.startswith("minos "):
                parts = s.split()[1].split(".")
                ver = (int(parts[0]), int(parts[1]) if len(parts) > 1 else 0)
                if ver > max_minos:
                    max_minos = ver
    minos_str = f"{max_minos[0]}.{max_minos[1]}"
    print(f"Bundled {len(copied)} {arch} dylibs into {frameworks_dir} (minos={minos_str})")
    return minos_str


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("Usage: package-macos.py <version> <arch>")
    version = sys.argv[1].lstrip("v")
    arch = sys.argv[2]

    exe_src = ROOT / "desktop" / "target" / "release" / "tapfeed"
    if not exe_src.exists():
        raise FileNotFoundError(f"Missing compiled binary: {exe_src}")

    work = ROOT / "build" / f"macos-{arch}"
    shutil.rmtree(work, ignore_errors=True)
    app_dir = work / "dmg-root" / "TapFeed.app"
    contents = app_dir / "Contents"
    macos_dir = contents / "MacOS"
    res_dir = contents / "Resources"
    fw_dir = contents / "Frameworks"
    macos_dir.mkdir(parents=True, exist_ok=True)
    res_dir.mkdir(parents=True, exist_ok=True)

    # 1. Executable
    exe_dst = macos_dir / "TapFeed"
    shutil.copy2(exe_src, exe_dst)
    os.chmod(exe_dst, 0o755)
    exe_archs = run(["lipo", "-archs", str(exe_dst)]).split()
    if arch not in exe_archs:
        raise RuntimeError(f"Architecture mismatch in TapFeed binary: expected {arch}, got {exe_archs}")

    # 2. Icon (.icns)
    make_icns(ROOT / "assets" / "tapfeed-1024.png", res_dir / "TapFeed.icns", work)

    # 3. Bundle libmpv.2.dylib + transitive Homebrew dylibs (determines actual minos)
    brew_prefix = Path(run(["brew", "--prefix"]))
    mpv_prefix = Path(run(["brew", "--prefix", "mpv"]))
    mpv_dylib = mpv_prefix / "lib" / "libmpv.2.dylib"
    if not mpv_dylib.exists():
        mpv_dylib = brew_prefix / "lib" / "libmpv.2.dylib"
    if not mpv_dylib.exists():
        raise FileNotFoundError(f"Could not find libmpv.2.dylib under {mpv_prefix} or {brew_prefix}")

    search_dirs = [mpv_prefix / "lib", brew_prefix / "lib"]
    for opt_lib in (brew_prefix / "opt").glob("*/lib"):
        search_dirs.append(opt_lib)
    minos = bundle_libmpv(mpv_dylib, fw_dir, search_dirs, arch)

    # 4. Info.plist (includes Microphone + Local Network descriptions for macOS TCC)
    short_ver = version.split("-", 1)[0]
    info = {
        "CFBundleName": "TapFeed",
        "CFBundleDisplayName": "TapFeed",
        "CFBundleIdentifier": "com.zaifears.tapfeed",
        "CFBundleVersion": short_ver,
        "CFBundleShortVersionString": version,
        "CFBundlePackageType": "APPL",
        "CFBundleSignature": "????",
        "CFBundleExecutable": "TapFeed",
        "CFBundleIconFile": "TapFeed.icns",
        "LSMinimumSystemVersion": minos,
        "NSHighResolutionCapable": True,
        "NSSupportsAutomaticGraphicsSwitching": True,
        "NSMicrophoneUsageDescription": "TapFeed uses the microphone for two-way Talk audio with cameras that have a speaker.",
        "NSLocalNetworkUsageDescription": "TapFeed connects to your Tapo camera on your local network.",
    }
    with open(contents / "Info.plist", "wb") as f:
        plistlib.dump(info, f)

    # 5. Ad-hoc sign every dylib, executable, and the .app bundle (mandatory on Apple Silicon)
    for dylib in sorted(fw_dir.glob("*.dylib")):
        run(["codesign", "--force", "--sign", "-", str(dylib)])
    run(["codesign", "--force", "--sign", "-", str(exe_dst)])
    run(["codesign", "--force", "--deep", "--sign", "-", str(app_dir)])
    run(["codesign", "--verify", "--deep", "--strict", str(app_dir)])

    # Audit main executable too: must only link macOS system frameworks/libs
    for dep in otool_deps(exe_dst):
        if dep.startswith(("/opt/homebrew", "/usr/local", "@rpath")):
            raise RuntimeError(f"Main binary links external path {dep}")

    # Clean-room load test (no Homebrew in env): prove bundled libmpv loads standalone
    subprocess.run(
        [
            sys.executable,
            "-c",
            (
                "import ctypes, sys; "
                "lib = ctypes.CDLL(sys.argv[1]); "
                "lib.mpv_client_api_version.restype = ctypes.c_ulong; "
                "v = lib.mpv_client_api_version(); "
                "assert v > 0, 'bad mpv api version'; "
                "print(f'clean-room libmpv load ok (api={v:#x})')"
            ),
            str(fw_dir / "libmpv.2.dylib"),
        ],
        env={"PATH": "/usr/bin:/bin"},
        check=True,
    )

    # 6. Build drag-to-Applications .dmg
    os.symlink("/Applications", work / "dmg-root" / "Applications")
    dist_dir = ROOT / "dist"
    dist_dir.mkdir(parents=True, exist_ok=True)
    dmg_path = dist_dir / f"TapFeed-{version}-macos-{arch}.dmg"
    if dmg_path.exists():
        dmg_path.unlink()
    run([
        "hdiutil", "create",
        "-volname", "TapFeed",
        "-srcfolder", str(work / "dmg-root"),
        "-ov",
        "-format", "UDZO",
        str(dmg_path),
    ])
    print(f"Created {dmg_path} ({dmg_path.stat().st_size / 1e6:.1f} MB)")


if __name__ == "__main__":
    main()
