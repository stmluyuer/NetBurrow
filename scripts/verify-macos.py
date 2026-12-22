#!/usr/bin/env python3
"""Exercise a packaged ARM64 app in a disposable macOS account directory, without a game or Relay."""
import hashlib
import json
import os
from pathlib import Path
import platform
import struct
import subprocess
import sys
import tempfile
import time


# Images come from the running app's own frame buffer, not a desktop recording.
# Explicit fixtures exercise the UI only; they never initiate network connections.
PAGES = {
    "01-home-zh": [],
    "02-home-en": ["language=en"],
    "03-game-network": ["page=game"],
    "04-general": ["page=general"],
    "05-about": ["page=about"],
    "06-lan": ["page=lan"],
    "07-diagnostics": ["page=checks"],
    "08-compact": ["compact"],
    "09-paper": ["theme=paper"],
    "10-pixel": ["theme=pixel"],
    "11-cartoon": ["theme=cartoon"],
    "12-sample-waiting": ["phase=waiting", "members"],
    "13-sample-attaching": ["phase=attaching", "members"],
    "14-sample-ready": ["phase=ready", "members"],
    "15-sample-failed": ["phase=failed", "members"],
}


def normal_launch(exe, home, env, attempt):
    # The normal launch path includes configuration, discovery, logs and the single-instance lock.
    config = home / "Library/Application Support/NetBurrow"
    if attempt == 1:
        config.mkdir(parents=True)
        settings = dict(server="", group="", game_path="", transport="tcp", auto_check_updates=False)
        (config / "settings.json").write_text(json.dumps(settings), encoding="utf-8")
    log = home / "Library/Logs/NetBurrow/client.log"
    lock = config / "desktop.lock"
    with subprocess.Popen([exe], cwd=home, env=env) as app:
        try:
            for _ in range(300):
                if app.poll() is not None:
                    raise RuntimeError(f"Normal launch exited early: {app.returncode}")
                if log.exists() and log.read_text("utf-8").count("placement initialization complete") == attempt:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError("Normal launch did not reach the first window update")
            subprocess.run([exe], cwd=home, env=env, timeout=10, check=True)
            for _ in range(100):
                if lock.stat().st_size == 0:
                    break
                time.sleep(0.1)
            time.sleep(1)
            if app.poll() is not None or lock.stat().st_size or log.read_text("utf-8").count("started version=") != attempt:
                raise RuntimeError("Single instance did not consume the reactivation request")
            print(f"Startup {attempt}: client log, first window update, second launch and reactivation OK")
        finally:
            if app.poll() is None:
                app.terminate()
                try:
                    app.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    app.kill()


def launch_bundle(app, home):
    # Use LaunchServices as well as the direct executable. A zero exit from open alone
    # cannot prove that the launched process actually produced a window and a frame.
    frame = home / "bundle-launch.bmp"
    subprocess.run(["/usr/bin/open", "-n", "-W", app, "--args", "--smoke-test",
                    "--mac-desktop-check", f"--preview-out={frame}"], timeout=40, check=True)
    if not frame.exists() or frame.stat().st_size < 500 * 500 * 3:
        raise RuntimeError("The bundle did not produce a frame via LaunchServices")
    print("LaunchServices: opened .app, rendered and closed")


def capture(exe, home, env, out, name, options):
    bmp = home / (name + ".bmp")
    target = out / (name + ".png")
    args = [exe, "--smoke-test", "--mac-desktop-check", f"--preview-out={bmp}"]
    args.extend("--preview-" + option for option in options)
    result = subprocess.run(args, cwd=home, env=env, timeout=35, text=True, stdout=subprocess.PIPE)
    print(result.stdout.strip())
    result.check_returncode()
    raw = bmp.read_bytes()
    w, h = struct.unpack_from("<ii", raw, 18)
    if raw[:2] != b"BM" or w < 500 or h < 500 or len(set(raw[54:])) < 48:
        raise RuntimeError(f"{name}: empty or incomplete rendered frame ({w}x{h})")
    subprocess.run(["/usr/bin/sips", "-s", "format", "png", bmp, "--out", target],
                   check=True, stdout=subprocess.DEVNULL)
    if target.read_bytes()[:8] != b"\x89PNG\r\n\x1a\n":
        raise RuntimeError(f"{name}: invalid PNG")
    print(f"{name}: {w}x{h}")
    return hashlib.sha256(raw).digest(), result.stdout


def main():
    if sys.platform != "darwin" or platform.machine() != "arm64" or len(sys.argv) != 3:
        sys.exit("Usage on Apple Silicon: verify-macos.py <NetBurrow.app> <screenshot directory>")
    app, out = (Path(arg).resolve() for arg in sys.argv[1:])
    exe = app / "Contents/MacOS/NetBurrow"
    out.mkdir(parents=True, exist_ok=True)
    failures = []
    with tempfile.TemporaryDirectory(prefix="NetBurrow ") as folder:
        home = Path(folder)
        env = dict(os.environ, HOME=folder)
        frames = {}
        for name, options in PAGES.items():
            digest, output = capture(exe, home, env, out, name, options)
            if "NetBurrow renderer: Metal" not in output or "AppKit window:" not in output:
                failures.append(f"{name}: missing Metal or AppKit evidence")
            if digest in frames:
                failures.append(f"{name}: identical to {frames[digest]}")
            frames[digest] = name
        # SIGTERM is intentional: the next normal instance must reclaim the stale lock file.
        normal_launch(exe, home, env, 1)
        normal_launch(exe, home, env, 2)
        launch_bundle(app, home)
    if failures:
        sys.exit("\n".join(failures))
    print(f"{len(frames)} distinct rendered frames; AppKit and Metal checks passed.")


if __name__ == "__main__":
    main()
