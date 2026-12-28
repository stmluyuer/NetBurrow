#!/usr/bin/env python3
"""Publish checked client packages or copy public releases without changing assets.

Writes only to GITHUB_REPOSITORY with its Actions GITHUB_TOKEN. Existing public
assets must match; only incomplete drafts may have their assets replaced.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import tomllib
from urllib.error import HTTPError
from urllib.parse import quote
from urllib.request import Request, urlopen
import zipfile
import xml.etree.ElementTree as ET


SIGNER = Path(".local/target/x86_64-pc-windows-msvc/release/sign-update.exe")
PUBLIC_KEY = Path("crates/netburrow-app/assets/update-public-key.bin")
MAC_FEED = "releases.macos-arm64.json"


def request_bytes(request):
    for attempt in range(3):
        try:
            with urlopen(request, timeout=120) as response:
                return response.read()
        except HTTPError as error:
            # Retry reads only; a failed write may already have reached GitHub.
            if request.get_method() != "GET" or error.code not in {429, 502, 503, 504} or attempt == 2:
                raise
            time.sleep(2 * (attempt + 1))


def api(path, method="GET", value=None, content_type="application/json"):
    data = json.dumps(value).encode() if isinstance(value, dict) else value
    headers = {"Accept": "application/vnd.github+json", "User-Agent": "NetBurrow-release"}
    token = os.environ.get("GITHUB_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if data is not None:
        headers["Content-Type"] = content_type
    host = "https://uploads.github.com" if path.startswith("/upload/") else "https://api.github.com"
    if path.startswith("/upload/"):
        path = path.removeprefix("/upload")
    body = request_bytes(Request(host + path, data=data, headers=headers, method=method))
    return json.loads(body) if body else None


def public_bytes(url):
    # Never send the repository token to public asset download redirects.
    return request_bytes(Request(url, headers={"User-Agent": "NetBurrow-release"}))


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def validate_version(version):
    if not re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", version):
        raise ValueError(f"Invalid release version: {version}")


def validate_assets(version, files, *, legacy=False):
    validate_version(version)
    expected = {"latest.json", f"NetBurrow-{version}-win-x64.zip"}
    if not legacy:
        expected |= {"releases.win.json", "releases.win.json.sig", f"NetBurrow-{version}-full.nupkg"}
        if MAC_FEED in files:
            expected |= {MAC_FEED, MAC_FEED + ".sig", f"NetBurrow-{version}-macos-arm64.zip"}
    if set(files) != expected:
        raise ValueError(f"Expected exactly {sorted(expected)}, received {sorted(files)}")
    for path in files.values():
        if not path.is_file():
            raise ValueError(f"Missing release asset: {path.name}")
    metadata = files["latest.json"].read_bytes()
    manifest = json.loads(metadata.decode("utf-8-sig"))
    if (len(metadata) > 65536 or not isinstance(manifest, dict)
            or manifest.get("version") != version or not isinstance(manifest.get("notes"), str)
            or not manifest["notes"].strip() or len(manifest["notes"]) > 12000
            or (not legacy and set(manifest) != {"version", "notes"})):
        raise ValueError("Invalid update manifest")
    if not legacy:
        validate_signed_bundle(version, files)
        if MAC_FEED in files:
            verify_feed(files[MAC_FEED], files[MAC_FEED + ".sig"])
        return
    with zipfile.ZipFile(files[f"NetBurrow-{version}-win-x64.zip"]) as archive:
        # Older packages also contained license/readme files; keep them intact.
        names = {Path(name.replace("\\", "/")).name for name in archive.namelist()}
        if not {"NetBurrow.exe", "netburrow-injector.exe", "netburrow_hook.dll"} <= names:
            raise ValueError("Client ZIP is missing a runtime component")
        damaged = archive.testzip()
        if damaged:
            raise ValueError(f"Corrupt ZIP entry: {damaged}")


def verify_feed(feed_path, signature_path):
    if not 0 < feed_path.stat().st_size <= 1024 * 1024 or signature_path.stat().st_size != 64:
        raise ValueError("Invalid signed feed or signature size")
    try:
        subprocess.run([SIGNER, "verify", PUBLIC_KEY, feed_path, signature_path], check=True)
    except subprocess.CalledProcessError as error:
        raise ValueError("Update feed signature verification failed") from error


def macos_assets(version, notes, *, sign=False):
    # 使用两台 Mac 实际启动过的同一份 ZIP，不在发布任务中重新打包。
    directory = Path(".local/macos-release")
    archive = directory / f"NetBurrow-{version}-macos-arm64.zip"
    feed = directory / MAC_FEED
    signature = directory / (MAC_FEED + ".sig")
    size = archive.stat().st_size
    if not 0 < size <= 512 * 1024 * 1024 or not 0 < feed.stat().st_size <= 1024 * 1024:
        raise ValueError("Invalid Mac ZIP or update manifest size")
    checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
    if (directory / "SHA256SUMS").read_text(encoding="ascii").split() != [checksum, archive.name]:
        raise ValueError("Mac ZIP differs from the tested artifact")
    expected = {"platform": "macos-arm64", "version": version, "notes": notes.strip(),
                "filename": archive.name, "size": size, "sha256": checksum}
    if json.loads(feed.read_bytes()) != expected:
        raise ValueError("Mac update manifest does not match the tested ZIP and release notes")
    if sign:
        subprocess.run([SIGNER, "sign", os.environ["NETBURROW_UPDATE_SIGNING_KEY"],
                        PUBLIC_KEY, feed, signature], check=True)
    return {path.name: path for path in (archive, feed, signature)}


def validate_signed_bundle(version, files):
    feed_path = files["releases.win.json"]
    verify_feed(feed_path, files["releases.win.json.sig"])
    feed = json.loads(feed_path.read_bytes())
    assets = feed.get("Assets") if isinstance(feed, dict) else None
    if not isinstance(assets, list) or len(assets) != 1 or not isinstance(assets[0], dict):
        raise ValueError("Expected one signed full release asset")
    asset = assets[0]
    package_name = f"NetBurrow-{version}-full.nupkg"
    if (asset.get("PackageId") != "NetBurrow" or asset.get("Version") != version
            or asset.get("Type") != "Full" or asset.get("FileName") != package_name
            or type(asset.get("Size")) is not int or not 0 < asset["Size"] <= 512 * 1024 * 1024
            or not isinstance(asset.get("SHA256"), str)
            or not re.fullmatch(r"[0-9A-Fa-f]{64}", asset["SHA256"])
            or not isinstance(asset.get("NotesMarkdown"), str) or len(asset["NotesMarkdown"]) > 12000):
        raise ValueError("Signed package metadata does not match this release")
    package_path = files[package_name]
    if (package_path.stat().st_size != asset["Size"]
            or hashlib.sha256(package_path.read_bytes()).hexdigest() != asset["SHA256"].lower()):
        raise ValueError("Full package size or SHA-256 does not match the signed feed")

    runtime = {"NetBurrow.exe", "netburrow-injector.exe", "netburrow_hook.dll", "sq.version"}
    portable_names = {".portable", "NetBurrow.exe", "Update.exe"} | {f"current/{name}" for name in runtime}
    full_names = {"[Content_Types].xml", "NetBurrow.nuspec", "setup.ico", "_rels/.rels",
                  "lib/app/NetBurrow_ExecutionStub.exe", "lib/app/Squirrel.exe"}
    full_names |= {f"lib/app/{name}" for name in runtime}
    with zipfile.ZipFile(files[f"NetBurrow-{version}-win-x64.zip"]) as portable, zipfile.ZipFile(package_path) as full:
        for archive, expected in [(portable, portable_names), (full, full_names)]:
            entries = archive.infolist()
            names = [entry.filename for entry in entries if not entry.is_dir()]
            if set(names) != expected or len(names) != len(expected):
                raise ValueError(f"Unexpected Velopack package layout: {archive.filename}")
            for entry in entries:
                parts = entry.filename.split("/")
                if entry.filename.startswith("/") or "\\" in entry.filename or ":" in entry.filename or ".." in parts:
                    raise ValueError("Unsafe path in release archive")
            damaged = archive.testzip()
            if damaged:
                raise ValueError(f"Corrupt ZIP entry: {damaged}")
        for name in runtime:
            if portable.read(f"current/{name}") != full.read(f"lib/app/{name}"):
                raise ValueError(f"Portable and full package differ: {name}")
        for portable_name, full_name in [("NetBurrow.exe", "NetBurrow_ExecutionStub.exe"), ("Update.exe", "Squirrel.exe")]:
            if portable.read(portable_name) != full.read(f"lib/app/{full_name}"):
                raise ValueError(f"Portable and full package differ: {portable_name}")
        for data in [portable.read("current/sq.version"), full.read("NetBurrow.nuspec")]:
            document = ET.fromstring(data)
            expected = {"id": "NetBurrow", "version": version, "channel": "win", "rid": "win-x64", "mainExe": "NetBurrow.exe"}
            if any(document.findtext(f"./{{*}}metadata/{{*}}{name}") != value for name, value in expected.items()):
                raise ValueError("Velopack bundle manifest does not match this release")


def find_release(repo, tag):
    try:
        return api(f"/repos/{repo}/releases/tags/{tag}")
    except HTTPError as error:
        if error.code != 404:
            raise
    # Drafts may not be returned by the tag endpoint.
    for release in api(f"/repos/{repo}/releases?per_page=100"):
        if release["tag_name"] == tag:
            return release
    return None


def publish(repo, version, title, notes, files, latest, dry_run, *, legacy=False):
    validate_assets(version, files, legacy=legacy)
    for name, path in files.items():
        print(f"{repo} v{version}: {name} {digest(path.read_bytes())}", flush=True)
    if dry_run:
        return
    if not os.environ.get("GITHUB_TOKEN"):
        raise ValueError("GITHUB_TOKEN is required for publishing")
    tag = f"v{version}"
    release = find_release(repo, tag)
    if release is None:
        release = api(f"/repos/{repo}/releases", "POST", {
            "tag_name": tag, "target_commitish": os.environ["GITHUB_SHA"],
            "name": title, "body": notes, "draft": True, "prerelease": False,
        })
    if release["prerelease"]:
        raise ValueError(f"Refusing to replace a prerelease: {tag}")
    if not legacy and release["draft"] and release["target_commitish"] != os.environ["GITHUB_SHA"]:
        raise ValueError(f"Draft {tag} targets another revision")
    existing = {asset["name"]: asset for asset in release["assets"]}
    if set(existing) - set(files):
        raise ValueError(f"Release contains unexpected assets; review them before publishing: {tag}")
    for name, path in files.items():
        data = path.read_bytes()
        asset = existing.get(name)
        if asset:
            actual = asset.get("digest") or digest(public_bytes(asset["browser_download_url"]))
            if actual == digest(data) and asset["size"] == len(data):
                continue
            if not release["draft"]:
                raise ValueError(f"Published asset differs; use a new version: {tag}/{name}")
            api(f"/repos/{repo}/releases/assets/{asset['id']}", "DELETE")
        elif not release["draft"]:
            raise ValueError(f"Published release is incomplete: {tag}/{name}")
        uploaded = api(
            f"/upload/repos/{repo}/releases/{release['id']}/assets?name={quote(name)}",
            "POST", data, "application/octet-stream",
        )
        if uploaded["size"] != len(data) or (uploaded.get("digest") and uploaded["digest"] != digest(data)):
            raise ValueError(f"Uploaded asset checksum mismatch: {name}")
    if release["draft"]:
        if not legacy:
            # 两个平台全部到齐才公开，防止检查更新时拿到不完整的 Latest。
            draft = api(f"/repos/{repo}/releases/{release['id']}")
            remote = {a["name"]: a for a in draft["assets"]}
            if (not draft["draft"] or draft["tag_name"] != tag
                    or draft["target_commitish"] != os.environ["GITHUB_SHA"]
                    or set(remote) != set(files)):
                raise ValueError("Release draft changed during upload")
            for name, path in files.items():
                asset = remote[name]
                if (asset["state"] != "uploaded" or asset["size"] != path.stat().st_size
                        or asset.get("digest") != digest(path.read_bytes())):
                    raise ValueError(f"Unverified draft asset: {name}")
        api(f"/repos/{repo}/releases/{release['id']}", "PATCH", {
            "draft": False, "name": title, "body": notes,
            "make_latest": "true" if latest else "false",
        })
    print(f"Verified https://github.com/{repo}/releases/tag/{tag}", flush=True)


def current_notes():
    version = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    validate_version(version)
    changelog = Path("CHANGELOG.md").read_text(encoding="utf-8")
    section = re.search(rf"^## {re.escape(version)}[：:][^\n]*\n(.*?)(?=^## |\Z)", changelog, re.M | re.S)
    if not section or not section[1].strip():
        raise ValueError(f"Missing changelog section for {version}")
    return version, section[1].strip() + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["notes", "sign-macos", "publish", "copy"])
    parser.add_argument("--source")
    parser.add_argument("--tags", nargs="+")
    parser.add_argument("--historical", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--macos", action="store_true", help="Require the tested and signed Apple Silicon release")
    args = parser.parse_args()
    if args.command == "notes":
        version, notes = current_notes()
        Path(".local").mkdir(exist_ok=True)
        Path(".local/release-notes.txt").write_text(notes, encoding="utf-8")
        print(f"Prepared release notes for {version}")
        return
    if args.command == "sign-macos":
        macos_assets(*current_notes(), sign=True)
        return
    repo = os.environ["GITHUB_REPOSITORY"]
    if args.command == "publish":
        version, notes = current_notes()
        archive = Path(f".local/dist/NetBurrow-{version}-win-x64.zip")
        updates = Path(f".local/dist/updates/{version}")
        commit = os.environ["GITHUB_SHA"]
        files = {archive.name: archive}
        files.update({name: updates / name for name in [
            "latest.json", "releases.win.json", "releases.win.json.sig", f"NetBurrow-{version}-full.nupkg",
        ]})
        if args.macos:
            files.update(macos_assets(version, notes))
        downloads = f"https://github.com/{repo}/releases/download/v{version}"
        notes += (f"\n## 下载与源码\n\n[Windows x64 便携版]({downloads}/{archive.name})，请完整解压。\n\n"
                  f"SHA-256: `{hashlib.sha256(archive.read_bytes()).hexdigest()}`\n\n")
        if args.macos:
            mac = files[f"NetBurrow-{version}-macos-arm64.zip"]
            notes += (f"[Apple Silicon · macOS 12+]({downloads}/{mac.name})，临时签名，未经 Apple 公证。"
                      f"[使用说明](https://github.com/{repo}/blob/{commit}/docs/macos.md)\n\n"
                      f"SHA-256: `{hashlib.sha256(mac.read_bytes()).hexdigest()}`\n\n")
        notes += (f"构建源码：[{commit}](https://github.com/{repo}/commit/{commit})。\n\n"
                  "GitHub 自动生成的 Source code 压缩包是源码，不是客户端。\n")
        publish(repo, version, f"NetBurrow v{version}", notes, files, True, args.dry_run)
        return
    if not args.source or not args.tags or not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", args.source):
        parser.error("copy requires --source OWNER/REPO and --tags vX.Y.Z ...")
    for tag in args.tags:
        version = tag.removeprefix("v")
        validate_version(version)
        release = api(f"/repos/{args.source}/releases/tags/{tag}")
        if release["draft"] or release["prerelease"]:
            raise ValueError(f"Not a stable public release: {tag}")
        with tempfile.TemporaryDirectory() as folder:
            files = {}
            for asset in release["assets"]:
                name = asset["name"]
                if name not in {"latest.json", f"NetBurrow-{version}-win-x64.zip"}:
                    raise ValueError(f"Unexpected source asset: {name}")
                data = public_bytes(asset["browser_download_url"])
                if len(data) != asset["size"] or (asset.get("digest") and digest(data) != asset["digest"]):
                    raise ValueError(f"Source asset checksum mismatch: {name}")
                path = Path(folder, name)
                path.write_bytes(data)
                files[name] = path
            if args.historical:
                prefix = (f"> 历史发行迁移：原始发布时间 {release['published_at']}，"
                          f"[原发行页]({release['html_url']})。附件保持原样。"
                          "本标签仅用于保留下载入口，不代表原包的准确构建源码；"
                          "旧说明中的发行仓库源码 ZIP 提示适用于原发行页。\n\n")
            else:
                prefix = (f"> 旧客户端升级过渡包，与[主仓库发行版]({release['html_url']})附件完全相同。"
                          "升级到本版后，将从主仓库检查后续更新。\n\n")
            publish(repo, version, release["name"], prefix + (release["body"] or ""),
                    files, not args.historical, args.dry_run, legacy=True)


if __name__ == "__main__":
    main()
