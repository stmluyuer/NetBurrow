//! Only downloads a signed, complete macOS bundle for manual installation.
//! Never execute a downloaded file or replace the running app.
use super::update_check::{CheckedRelease, RELEASES, Release};
use ed25519_dalek::{Signature, VerifyingKey};
use netburrow_core::text;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    cmp::Ordering,
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc::Sender},
};

const PUBLIC_KEY: &[u8; 32] = include_bytes!("../assets/update-public-key.bin");
const FEED: &str = "releases.macos-arm64.json";
const MAX_PACKAGE: u64 = 512 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    platform: String,
    version: String,
    notes: String,
    filename: String,
    size: u64,
    sha256: String,
}

// 只有 check 能生成此类型。下载地址仅由签过名的版本及固定仓库组成。
#[derive(Clone, Debug)]
pub struct SignedRelease {
    manifest: Arc<Manifest>,
    verified: Arc<Mutex<Option<FileStamp>>>,
}

fn invalid() -> String {
    text!(
        "Mac 更新签名或清单无效，已取消更新。",
        "Invalid Mac update signature or manifest. Update cancelled."
    )
    .into()
}

fn network_error() -> String {
    text!(
        "无法下载 Mac 更新，请检查网络后重试。",
        "Could not fetch the Mac update. Check your network and try again."
    )
    .into()
}

fn cache_error() -> String {
    text!(
        "无法保存更新，请检查可用空间和缓存目录权限。",
        "Could not save the update. Check free space and cache folder permissions."
    )
    .into()
}

fn version(s: &str) -> Result<[u64; 3], String> {
    let mut parts = s.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let raw = parts.next().ok_or_else(invalid)?;
        *number = raw.parse().map_err(|_| invalid())?;
        if number.to_string() != raw {
            return Err(invalid());
        }
    }
    if parts.next().is_some() {
        return Err(invalid());
    }
    Ok(numbers)
}

fn transfer(
    url: &str,
    limit: u64,
    is_feed: bool,
    mut consume: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    // -q 必须为首个参数，禁止 ~/.curlrc 改变目的地、校验方式或输出。
    // GitHub 附件会重定向到 CDN；仅允许 HTTPS，签名校验不依赖 CDN。
    let mut child = Command::new("/usr/bin/curl")
        .args([
            "-q",
            "--silent",
            "--fail",
            "--location",
            "--max-redirs",
            "5",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "8",
            "--speed-limit",
            "1",
            "--speed-time",
            "20",
            "--max-time",
            if is_feed { "30" } else { "900" },
            "--write-out",
            "%{stderr}%{http_code}",
            "--url",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| network_error())?;
    let mut stdout = child.stdout.take().unwrap();
    let mut buf = [0; 64 * 1024];
    let mut remaining = limit;
    let read = loop {
        match stdout.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                let Some(left) = remaining.checked_sub(n as u64) else {
                    break Err(invalid());
                };
                remaining = left;
                if let Err(error) = consume(&buf[..n]) {
                    break Err(error);
                }
            }
            Err(_) => break Err(network_error()),
        }
    };
    drop(stdout);
    if let Err(error) = read {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let output = child.wait_with_output().map_err(|_| network_error())?;
    if output.stderr == b"404" {
        return Err(if is_feed {
            text!(
                "当前发行版尚未提供签名的 Mac 更新，可稍后重试。",
                "No signed Mac update is published for this release yet. Try again later."
            )
        } else {
            text!(
                "该 Mac 安装包已不可用，请重新检查更新。",
                "This Mac download is unavailable. Check for updates again."
            )
        }
        .into());
    }
    if !output.status.success() || output.stderr != b"200" {
        return Err(network_error());
    }
    Ok(())
}

fn metadata(name: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    transfer(
        &format!("{RELEASES}/latest/download/{name}"),
        limit,
        true,
        |chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    Ok(bytes)
}

pub fn check() -> Result<CheckedRelease, String> {
    let bytes = metadata(FEED, 1024 * 1024)?;
    let raw = metadata(&format!("{FEED}.sig"), 64)?;
    let signature = Signature::from_slice(&raw).map_err(|_| invalid())?;
    VerifyingKey::from_bytes(PUBLIC_KEY)
        .map_err(|_| invalid())?
        .verify_strict(&bytes, &signature)
        .map_err(|_| invalid())?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let comparison = version(&manifest.version)?.cmp(&version(env!("CARGO_PKG_VERSION"))?);
    if manifest.platform != "macos-arm64"
        || manifest.filename != format!("NetBurrow-{}-macos-arm64.zip", manifest.version)
        || !(1..=MAX_PACKAGE).contains(&manifest.size)
        || manifest.sha256.len() != 64
        || !manifest.sha256.bytes().all(|c| c.is_ascii_hexdigit())
        || manifest.notes.trim().is_empty()
        || manifest.notes.chars().count() > 12_000
    {
        return Err(invalid());
    }
    Ok(CheckedRelease {
        release: Release {
            version: manifest.version.clone(),
            notes: manifest.notes.clone(),
        },
        comparison,
        signed: SignedRelease {
            manifest: Arc::new(manifest),
            verified: Arc::default(),
        },
    })
}

fn destination(checked: &CheckedRelease) -> Result<PathBuf, String> {
    let asset = &checked.signed.manifest;
    if asset.version != checked.release.version
        || checked.comparison != Ordering::Greater
        || version(&asset.version)? <= version(env!("CARGO_PKG_VERSION"))?
    {
        return Err(invalid());
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(cache_error)?;
    Ok(home.join("Library/Caches/NetBurrow").join(&asset.filename))
}

// Finder 仅展示已校验的缓存文件。UI 不重读大文件，缓存被删或改动需重新下载。
#[derive(Debug, PartialEq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    change: (i64, i64),
}

fn stamp(path: &Path) -> Option<FileStamp> {
    let m = fs::symlink_metadata(path).ok().filter(|m| m.is_file())?;
    Some(FileStamp {
        dev: m.dev(),
        ino: m.ino(),
        size: m.len(),
        change: (m.ctime(), m.ctime_nsec()),
    })
}

pub fn verified_path(checked: &CheckedRelease) -> Result<PathBuf, String> {
    let path = destination(checked)?;
    let previous = checked.signed.verified.lock().map_err(|_| cache_error())?;
    if previous.is_none() || *previous != stamp(&path) {
        return Err(text!(
            "更新包已移动或更改，请重新下载。",
            "Update moved or changed. Download it again."
        )
        .into());
    }
    Ok(path)
}

pub fn download(checked: &CheckedRelease, sender: Sender<i16>) -> Result<(), String> {
    let dest = destination(checked)?;
    let asset = &checked.signed.manifest;
    fs::create_dir_all(dest.parent().unwrap()).map_err(|_| cache_error())?;
    // 更新任务单实例串行运行。只清理此版本上次中途退出遗留的临时包。
    let temp = dest.with_extension("zip.part");
    if let Err(err) = fs::remove_file(&temp)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(cache_error());
    }
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|_| cache_error())?;
    let result = (|| {
        let mut total = 0;
        let mut last = 0;
        let mut hash = Sha256::new();
        transfer(
            &format!("{RELEASES}/download/v{}/{}", asset.version, asset.filename),
            asset.size,
            false,
            |chunk| {
                file.write_all(chunk).map_err(|_| cache_error())?;
                hash.update(chunk);
                total += chunk.len() as u64;
                let percent = (total * 100 / asset.size).min(99) as i16;
                if last != percent {
                    sender.send(percent).map_err(|_| network_error())?;
                    last = percent;
                }
                Ok(())
            },
        )?;
        let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if total != asset.size || !digest.eq_ignore_ascii_case(&asset.sha256) {
            return Err(text!(
                "Mac 更新包不完整或校验失败，请重新下载。",
                "Mac update incomplete or invalid. Download it again."
            )
            .into());
        }
        file.sync_all().map_err(|_| cache_error())?;
        let info = file.metadata().map_err(|_| cache_error())?;
        fs::rename(&temp, &dest).map_err(|_| cache_error())?;
        let saved = stamp(&dest)
            .filter(|s| s.ino == info.ino() && s.dev == info.dev() && s.size == asset.size)
            .ok_or_else(cache_error)?;
        *checked.signed.verified.lock().map_err(|_| cache_error())? = Some(saved);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
