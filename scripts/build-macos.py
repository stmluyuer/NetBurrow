#!/usr/bin/env python3
"""Build a Mac test ZIP on Windows (cross) or on a Mac with Xcode command line tools.

No publishing, signing key or game required. See docs/macos.md for prerequisites.
"""
import argparse
import os
import re
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "scripts"
TOOLS = ROOT / ".local/tools"
TARGET = ROOT / ".local/target"
ARM = "aarch64-apple-darwin"
WIN = "i686-pc-windows-msvc"
PACK = runpy.run_path(str(SCRIPTS / "package-macos.py"))


def run(*args, env):
    subprocess.run(args, cwd=ROOT, check=True, env=env)


def rust_env():
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(TARGET)
    if os.name == "nt" and not shutil.which("cargo"):
        # A linked worktree can reuse the repository's existing local Rust installation.
        candidates = [ROOT]
        if (ROOT / ".git").is_file():
            git_dir = subprocess.check_output(
                ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
                cwd=ROOT, encoding="utf-8").strip()
            candidates.append(Path(git_dir).parent)
        for directory in candidates:
            rust = directory / ".local/rustup"
            settings = rust / "settings.toml"
            if not settings.is_file():
                continue
            toolchain = tomllib.loads(settings.read_text("utf-8"))["default_toolchain"]
            folder = rust / "toolchains" / toolchain / "bin"
            if (folder / "rustc.exe").is_file():
                # Windows resolves the executable on the parent's PATH before
                # CreateProcess applies the child's environment.
                os.environ["PATH"] = str(folder) + os.pathsep + env["PATH"]
                env.update(RUSTUP_HOME=str(rust), CARGO_HOME=str(directory / ".local/cargo"),
                           PATH=os.environ["PATH"])
                break
    return env


def remap(env, sysroot):
    paths = [(ROOT, "."), (Path(env.get("CARGO_HOME", Path.home() / ".cargo")), "deps"),
             (Path(env.get("RUSTUP_HOME", Path.home() / ".rustup")), "rust"),
             (sysroot, "toolchain"), (Path.home(), "home")]
    return [f"--remap-path-prefix={p}={name}" for p, name in reversed(paths)]


def cross_tools(env, sysroot, zig):
    # Clang and libSystem come from Zig. No Xcode SDK is downloaded or redistributed.
    if not (zig / "zig.exe").is_file():
        sys.exit("Missing Zig 0.14.1. See docs/macos.md or pass --zig-dir.")
    version = subprocess.check_output([zig / "zig.exe", "version"], text=True).strip()
    if version != "0.14.1":
        sys.exit("Use Zig 0.14.1 for the pinned cross build.")
    support = SCRIPTS / "mac-cross"
    sdk = TOOLS / "macos-sdk"
    runpy.run_path(str(support / "imports.py"))["prepare"](sdk, zig)
    lld = sysroot / "lib/rustlib/x86_64-pc-windows-msvc/bin/rust-lld.exe"
    linker = TOOLS / "mac-link.exe"
    if not lld.is_file():
        sys.exit("The cross build requires the x86_64-pc-windows-msvc Rust host.")
    src = support / "link.rs"
    if not linker.is_file() or src.stat().st_mtime_ns > linker.stat().st_mtime_ns:
        run("rustc", "--edition=2024", src, "-o", linker, env=env)
    env.update(NETBURROW_LLD=str(lld), SDKROOT=str(sdk), NETBURROW_ZIG=str(zig),
               CC_aarch64_apple_darwin=str(TOOLS / "zig-cc.cmd"),
               AR_aarch64_apple_darwin=str(TOOLS / "zig-ar.cmd"),
               CRATE_CC_NO_DEFAULTS="1",
               CFLAGS_aarch64_apple_darwin="-O3 -fPIC -ffunction-sections -fdata-sections -g0")
    commands = {
        "cc": ('clang --target=arm64-apple-macosx12.0 -isystem "%NETBURROW_ZIG%\\lib\\include" '
               '-isystem "%NETBURROW_ZIG%\\lib\\libc\\include\\any-macos-any"'),
        "ar": "ar",
    }
    for name, subcommand in commands.items():
        (TOOLS / f"zig-{name}.cmd").write_text(
            f'@"%NETBURROW_ZIG%\\zig.exe" {subcommand} %*\n', encoding="ascii")
    return ["-C", f"linker={linker}", "-C", "linker-flavor=ld64.lld",
            "-C", "link-arg=-adhoc_codesign", f"-Lnative={sdk / 'usr/lib'}",
            f"-Lframework={sdk / 'System/Library/Frameworks'}"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--windows-dir", type=Path, help="On macOS: matching Windows component directory")
    parser.add_argument("--components-only", action="store_true",
                        help="On Windows: build and check only the three i686 components")
    parser.add_argument("--zig-dir", type=Path, default=TOOLS / "ziglang")
    parser.add_argument("--rcodesign", type=Path, default=TOOLS / "rcodesign/bin/rcodesign.exe")
    parser.add_argument("--release-notes", type=Path, help="Also emit unsigned macOS release manifest")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--build-tag", help="Eight hex digits shared with package.ps1 -BuildTag; isolate this batch")
    args = parser.parse_args()
    if args.build_tag is not None and not re.fullmatch("[0-9a-f]{8}", args.build_tag):
        parser.error("--build-tag requires exactly eight lowercase hex digits")
    if args.components_only and (os.name != "nt" or args.release_notes):
        parser.error("--components-only requires Windows and does not create a manifest")
    env = rust_env()
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], env=env, encoding="utf-8").strip())
    flags = remap(env, sysroot)
    cargo = ["cargo", "build", "--locked", "--release"]
    if args.offline:
        cargo.append("--offline")
    packaging = [sys.executable, "-B", SCRIPTS / "package-macos.py"]
    if args.release_notes:
        packaging.extend(["--release-notes", args.release_notes.resolve()])
    if os.name == "nt":
        if not args.components_only and not args.rcodesign.is_file():
            sys.exit("Missing rcodesign. See docs/macos.md or pass --rcodesign.")
        if args.windows_dir:
            sys.exit("The Windows build always rebuilds its own components.")
        windows = TARGET / WIN / "release"
        win_flags = ["-C", "target-feature=+crt-static", "-C", "link-arg=/PDBALTPATH:%_PDB%"]
        run(*cargo, "--target", WIN, "-p", "netburrow-injector", "-p", "netburrow-hook",
            "-p", "netburrow-bridge", env=dict(env, CARGO_ENCODED_RUSTFLAGS="\x1f".join(win_flags + flags)))
        if args.components_only:
            for name in PACK["WINDOWS_FILES"]:
                PACK["check_windows"](windows / name)
            return
        flags.extend(cross_tools(env, sysroot, args.zig_dir.resolve()))
        packaging.extend(["--rcodesign", args.rcodesign.resolve()])
    elif sys.platform == "darwin" and args.windows_dir:
        windows = args.windows_dir.resolve()
    else:
        sys.exit("Use Windows x64, or macOS with --windows-dir pointing to same-source i686 release files.")
    # Distinguish multiple trial packages built on the same Git base, including local edits.
    base = "local"
    if (ROOT / ".git").exists() and shutil.which("git"):
        base = subprocess.check_output(["git", "rev-parse", "--short=8", "HEAD"],
                                       cwd=ROOT, encoding="ascii").strip()
    env["NETBURROW_BUILD_ID"] = f"{base}+{args.build_tag or os.urandom(4).hex()}"
    if args.build_tag:
        dist = ROOT / ".local/dist" / env["NETBURROW_BUILD_ID"]
        if any(dist.glob("NetBurrow-*-macos-arm64.*")):
            sys.exit("A Mac artifact already exists for this build tag.")
        packaging.extend(["--dist", dist])
    print("Build:", env["NETBURROW_BUILD_ID"], flush=True)
    env["MACOSX_DEPLOYMENT_TARGET"] = "12.0"
    env["NETBURROW_WINDOWS_SET"] = PACK["windows_stamp"](windows)
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    run(*cargo, "--target", ARM, "-p", "netburrow-app", "--bin", "NetBurrow", env=env)
    run(*packaging, "--windows-dir", windows, env=env)


if __name__ == "__main__":
    main()
