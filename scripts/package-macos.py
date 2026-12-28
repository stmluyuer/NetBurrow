#!/usr/bin/env python3
"""Pack same-build ARM64 + x86 artifacts. Python 3.11+, no SDK needed to pack.

On macOS the whole app is ad-hoc signed and verified. Other hosts can pass
--rcodesign PATH to seal the bundle or keep the existing linker signature.
Neither ad-hoc route provides a Developer ID signature or notarization.
"""
import argparse
import hashlib
import json
import os
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib
import zipfile
from pathlib import Path
from struct import pack, unpack_from


ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / ".local/target"
WORKSPACE = tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))["workspace"]
VERSION = WORKSPACE["package"]["version"]
MINIMUM = 12
BUNDLE_ID = "com.stmluyuer.NetBurrow"
WINDOWS_FILES = ("netburrow-bridge.exe", "netburrow-injector.exe", "netburrow_hook.dll")
PRIVACY = {
    "en": {
        "NSLocalNetworkUsageDescription": "Join local rooms on your selected adapter, connect directly to permitted peers, and forward game traffic.",
        "NSRemovableVolumesUsageDescription": "Find your Steam game in the library on your external drive.",
    },
    "zh-Hans": {
        "NSLocalNetworkUsageDescription": "通过你选择的网卡加入本地房间，与获准的成员直连，或在你做房主时转发游戏数据。",
        "NSRemovableVolumesUsageDescription": "在外置硬盘的 Steam 游戏库中查找你已安装的游戏。",
    },
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def make_icon():
    # generate-icons.ps1 生成的 ICO 里已包含多个尺寸的 PNG，无须再次缩放。
    ico = (ROOT / "crates/netburrow-app/assets/netburrow.ico").read_bytes()
    images = {}
    for i in range(unpack_from("<H", ico, 4)[0]):
        size, offset = unpack_from("<II", ico, 6 + 16*i + 8)
        png = ico[offset:offset+size]
        require(png.startswith(b"\x89PNG\r\n\x1a\n"), "Expected PNG icon source")
        w, h = unpack_from(">II", png, 16)
        require(w == h and len(png) == size, "Invalid icon dimensions")
        images[w] = png

    def block(tag, payload):
        return tag + pack(">I", len(payload)+8) + payload

    sizes = {b"icp4": 16, b"icp5": 32, b"icp6": 64, b"ic07": 128, b"ic08": 256,
             b"ic11": 32, b"ic12": 64, b"ic13": 256}
    return block(b"icns", b"".join(block(tag, images[w]) for tag, w in sizes.items()))


def check_paths(data, name):
    for folder in (ROOT, Path.home()):
        for path in (str(folder), folder.as_posix()):
            require(path.encode() not in data and path.encode("utf-16-le") not in data,
                    f"{name} contains a build/user path; rebuild with --remap-path-prefix")


def check_windows(path):
    data = path.read_bytes()
    pe = unpack_from("<I", data, 60)[0]
    signature, cpu, sections, flags, magic = unpack_from("<4sHH14xHH", data, pe)
    require(data[:2] == b"MZ" and signature == b"PE\0\0" and cpu == 0x14C and sections
            and magic == 0x10B and flags & 2 and bool(flags & 0x2000) == (path.suffix == ".dll"),
            f"Expected x86 PE32 {path.name}")
    check_paths(data, path.name)


def check_signature(data, start, size, contents):
    # Check page hashes, not just LC_CODE_SIGNATURE presence. No trust assertion.
    sig = data[start:start+size]
    magic, length, count = unpack_from(">III", sig)
    require(magic == 0xFADE0CC0 and length <= len(sig) and start+size == len(data)
            and 12+count*8 <= length, "Invalid Mach-O signature bounds")
    indices = dict(unpack_from(">II", sig, 12+8*i) for i in range(count))
    require(0 in indices, "No primary CodeDirectory")
    cd = sig[indices[0]:length]
    magic, length, _, flags, offset, _, special, pages, limit = unpack_from(">9I", cd)
    hsize, algo, _, shift = unpack_from(">4B", cd, 36)
    require(magic == 0xFADE0C02 and flags & 2 and algo == 2 and hsize == 32
            and shift in (12, 14) and limit == start and offset+pages*hsize <= length <= len(cd),
            "Expected a valid ad-hoc SHA-256 CodeDirectory")
    page_size = 1 << shift
    require(pages == (limit+page_size-1)//page_size, "Incomplete Mach-O page coverage")

    def verify(slot, blob):
        pos = offset + slot*hsize
        require(hashlib.sha256(blob).digest() == cd[pos:pos+hsize],
                f"Invalid CodeDirectory digest: slot {slot}")

    for i in range(pages):
        verify(i, data[i*page_size:min(limit, (i+1)*page_size)])
    seal = contents / "_CodeSignature/CodeResources"
    if seal.exists():
        require(special >= 3, "No bundle resource slots")
        verify(-1, (contents / "Info.plist").read_bytes())
        verify(-3, seal.read_bytes())
        hashes = plistlib.loads(seal.read_bytes())["files2"]
        for path in (contents / "Resources").rglob("*"):
            if path.is_file():
                name = path.relative_to(contents).as_posix()
                require(hashlib.sha256(path.read_bytes()).digest() == hashes[name]["hash2"],
                        f"Invalid resource digest: {name}")


def windows_stamp(directory):
    digest = hashlib.sha256()
    for name in WINDOWS_FILES:
        data = (directory / name).read_bytes()
        digest.update(pack("<Q", len(data)))
        digest.update(data)
    return f"NetBurrow:{VERSION}:{digest.hexdigest()}"


def check_macos(contents):
    data = (contents / "MacOS/NetBurrow").read_bytes()
    magic, cpu, _, kind, count, size = unpack_from("<6I", data)
    require((magic, cpu, kind) == (0xFEEDFACF, 0x0100000C, 2), "Expected arm64 Mach-O executable")
    check_paths(data, "NetBurrow")
    require(windows_stamp(contents / "Resources/Windows").encode("ascii") in data,
            "Mac binary was not built for this Windows component set. Run build-macos.py.")
    pos, signature, minos, entry = 32, None, None, False
    for _ in range(count):
        command, length = unpack_from("<II", data, pos)
        require(length >= 8 and pos+length <= 32+size, "Bad Mach-O load command")
        if command == 0x32:  # LC_BUILD_VERSION
            platform, minos = unpack_from("<II", data, pos+8)
            require(platform == 1, "Not built for macOS")
        elif command == 0x1D:
            signature = unpack_from("<II", data, pos+8)
        elif command == 0x80000028:
            entry = True
        elif command in (0xC, 0x80000018, 0x8000001F):  # dylib, weak dylib, re-export
            name = unpack_from("<I", data, pos+8)[0]
            dependency = data[pos+name:pos+length].split(b"\0", 1)[0]
            require(dependency.startswith((b"/System/Library/", b"/usr/lib/")),
                    f"Non-system dylib: {dependency.rsplit(b'/', 1)[-1]!r}")
        pos += length
    require(pos == 32+size and entry and minos and minos <= MINIMUM << 16,
            f"Expected a main entry point compatible with macOS {MINIMUM}")
    require(signature, "Missing Mach-O signature. Use --rcodesign or package on macOS.")
    check_signature(data, *signature, contents)


def build_bundle(app, options):
    contents = app / "Contents"
    resources = contents / "Resources"
    mac = contents / "MacOS/NetBurrow"
    mac.parent.mkdir(parents=True)
    (resources / "Windows").mkdir(parents=True)
    shutil.copyfile(options.mac_dir / "NetBurrow", mac)
    mac.chmod(0o755)
    for name in WINDOWS_FILES:
        dest = resources / "Windows" / name
        shutil.copyfile(options.windows_dir / name, dest)
        check_windows(dest)
    for name in ("LICENSE", "THIRD_PARTY_LICENSES.txt"):
        shutil.copyfile(ROOT / name, resources / name)
    (resources / "NetBurrow.icns").write_bytes(make_icon())
    info = {
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundleName": "NetBurrow",
        "CFBundleDisplayName": "NetBurrow",
        "CFBundleExecutable": "NetBurrow",
        "CFBundleIconFile": "NetBurrow.icns",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundlePackageType": "APPL",
        "CFBundleVersion": VERSION,
        "CFBundleShortVersionString": VERSION,
        "CFBundleDevelopmentRegion": "en",
        "CFBundleLocalizations": list(PRIVACY),
        "LSMinimumSystemVersion": f"{MINIMUM}.0",
        "LSApplicationCategoryType": "public.app-category.utilities",
        "NSHighResolutionCapable": True,
        "NSPrincipalClass": "NSApplication",
        **PRIVACY["en"],
    }
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    for locale, strings in PRIVACY.items():
        folder = resources / f"{locale}.lproj"
        folder.mkdir()
        (folder / "InfoPlist.strings").write_bytes(plistlib.dumps(strings, fmt=plistlib.FMT_BINARY))

    if options.rcodesign:
        subprocess.run([options.rcodesign, "sign", app], check=True)
    elif sys.platform == "darwin":
        subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
    if sys.platform == "darwin":
        subprocess.run(["/usr/bin/codesign", "--verify", "--strict", app], check=True)
    if options.rcodesign or sys.platform == "darwin":
        require((contents / "_CodeSignature/CodeResources").is_file(), "Missing bundle seal")
        print("Ad-hoc bundle signature (not notarized)")
    else:
        print("Linker signature only (no bundle signature or notarization)")
    check_macos(contents)


def archive(app, path):
    # Windows zipfile.write() does not preserve the Unix executable bit.
    executable = "NetBurrow.app/Contents/MacOS/NetBurrow"
    with zipfile.ZipFile(path, "w") as archive:
        for item in sorted(app.rglob("*")):
            if not item.is_file():
                continue
            name = item.relative_to(app.parent).as_posix()
            entry = zipfile.ZipInfo(name)
            entry.create_system = 3
            mode = 0o755 if name == executable else 0o644
            entry.external_attr = (stat.S_IFREG | mode) << 16
            archive.writestr(entry, item.read_bytes(), zipfile.ZIP_DEFLATED)
    with zipfile.ZipFile(path) as archive:
        require(archive.getinfo(executable).external_attr >> 16 == stat.S_IFREG | 0o755
                and archive.testzip() is None, "ZIP permissions or CRC verification failed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mac-dir", type=Path, default=TARGET / "aarch64-apple-darwin/release")
    parser.add_argument("--windows-dir", type=Path, default=TARGET / "i686-pc-windows-msvc/release")
    parser.add_argument("--dist", type=Path, default=ROOT / ".local/dist")
    parser.add_argument("--rcodesign", type=Path, help="Path to the rcodesign executable")
    parser.add_argument("--release-notes", type=Path,
                        help="UTF-8 notes; emit the macOS manifest for offline sign-update signing")
    options = parser.parse_args()
    require(re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", VERSION),
            "Expected MAJOR.MINOR.PATCH")
    if options.release_notes:
        notes = options.release_notes.read_text("utf-8-sig").strip()
        require(1 <= len(notes) <= 12_000, "Supply 1 to 12000 characters of release notes")
    options.dist.mkdir(parents=True, exist_ok=True)
    target = options.dist / f"NetBurrow-{VERSION}-macos-arm64.zip"
    with tempfile.TemporaryDirectory(dir=options.dist) as stage:
        app = Path(stage) / "NetBurrow.app"
        build_bundle(app, options)
        result = Path(stage) / target.name
        archive(app, result)
        size = result.stat().st_size
        digest = hashlib.sha256(result.read_bytes()).hexdigest()
        if options.release_notes:
            require(0 < size <= 512 * 1024 * 1024, "Update exceeds the download limit")
            feed = Path(stage) / "releases.macos-arm64.json"
            data = {"platform": "macos-arm64", "version": VERSION, "notes": notes,
                    "filename": target.name, "size": size, "sha256": digest}
            feed.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n",
                            encoding="utf-8", newline="\n")
        # Keep the build identity outside the signed bundle and the release manifest.
        build = os.environ.get("NETBURROW_BUILD_ID", "unrecorded")
        receipt = result.with_suffix(".build.txt")
        receipt.write_text(f"{target.name}\nBuild: {build}\nBytes: {size}\nSHA256: {digest}\n",
                           encoding="utf-8", newline="\n")
        result.replace(target)
        receipt.replace(target.with_suffix(".build.txt"))
        if options.release_notes:
            manifest = feed.replace(options.dist / feed.name)
            print(f"Unsigned manifest: {manifest} (sign these exact bytes with sign-update)")
    print(f"{target} ({size} bytes)")
    print("SHA256", digest)


if __name__ == "__main__":
    main()
