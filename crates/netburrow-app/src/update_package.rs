//! Windows 更新只接受本仓库已签名的完整发行包。下载可共享，安装授权不进缓存。
mod cache;

use super::update_check::{CheckedRelease, Release};
use ed25519_dalek::{Signature, VerifyingKey};
use netburrow_core::text;
use serde::Deserialize;
use std::{cmp::Ordering, sync::{Arc, mpsc}};

pub use crate::install::PreparedUpdate;

const PUBLIC_KEY: &[u8; 32] = include_bytes!("../assets/update-public-key.bin");
const MAX_FEED: usize = 1024 * 1024;
const MAX_PACKAGE: u64 = 512 * 1024 * 1024;
const PLATFORM: &str = "win-x64";
const FEED: &str = "releases.win-x64.json";
const BASE: &str = "/stmluyuer/NetBurrow/releases";

pub fn standard_channel() -> bool {
    !cfg!(feature = "crossover") && option_env!("NETBURROW_WINDOWS_CHANNEL") == Some(PLATFORM)
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
struct Manifest {
    platform: String,
    version: String,
    notes: String,
    filename: String,
    size: u64,
    sha256: String,
}

// 只有 select 能构造，保留签名覆盖的原始字节，不能用重排后的 JSON 写回缓存。
#[derive(Clone, Debug)]
pub struct SignedRelease {
    manifest: Arc<Manifest>,
    feed: Arc<[u8]>,
    signature: Arc<[u8]>,
}

impl SignedRelease {
    pub fn same_package(&self, other: &Self) -> bool {
        let (a, b) = (&self.manifest, &other.manifest);
        a.version == b.version && a.sha256 == b.sha256 && a.size == b.size
    }
}

fn invalid() -> String {
    text!("更新签名或清单无效，已拒绝更新", "Invalid update signature or manifest; update rejected").into()
}

fn version_parts(version: &str) -> Result<[u64; 3], String> {
    let mut parts = version.split('.');
    let mut numbers = [0u64; 3];
    for number in &mut numbers {
        let raw = parts.next().ok_or_else(invalid)?;
        *number = raw.parse().map_err(|_| invalid())?;
        if number.to_string() != raw { return Err(invalid()); }
    }
    if parts.next().is_some() { return Err(invalid()); }
    Ok(numbers)
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn verified_feed(bytes: &[u8], signature: &[u8], key: &[u8; 32]) -> Result<(Manifest, [u64; 3]), String> {
    if bytes.is_empty() || bytes.len() > MAX_FEED { return Err(invalid()); }
    let signature = Signature::from_slice(signature).map_err(|_| invalid())?;
    VerifyingKey::from_bytes(key).map_err(|_| invalid())?
        .verify_strict(bytes, &signature).map_err(|_| invalid())?;
    let json = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    // 只接受对象；直接反序列化结构体会拒绝重复的已知字段，并忽略额外说明字段。
    if !json.trim_start().starts_with('{') { return Err(invalid()); }
    let manifest: Manifest = serde_json::from_str(json).map_err(|_| invalid())?;
    let version = version_parts(&manifest.version)?;
    if manifest.platform != PLATFORM
        || manifest.filename != format!("NetBurrow-{}-{PLATFORM}.zip", manifest.version)
        || manifest.notes.trim().is_empty() || manifest.notes.chars().count() > 12_000
        || !(1..=MAX_PACKAGE).contains(&manifest.size)
        || !is_sha256(&manifest.sha256)
    {
        return Err(invalid());
    }
    Ok((manifest, version))
}

fn select(bytes: Vec<u8>, signature: Vec<u8>, current: &str, key: &[u8; 32]) -> Result<CheckedRelease, String> {
    let (manifest, version) = verified_feed(&bytes, &signature, key)?;
    Ok(CheckedRelease {
        release: Release { version: manifest.version.clone(), notes: manifest.notes.clone() },
        comparison: version.cmp(&version_parts(current)?),
        signed: SignedRelease { manifest: Arc::new(manifest), feed: bytes.into(), signature: signature.into() },
    })
}

pub fn check() -> Result<CheckedRelease, String> {
    let path = format!("{BASE}/latest/download/{FEED}");
    let bytes = super::update_transport::get(&path, MAX_FEED)?;
    let signature = super::update_transport::get(&format!("{path}.sig"), 64)?;
    select(bytes, signature, env!("CARGO_PKG_VERSION"), PUBLIC_KEY)
}

pub fn restore() -> Result<Option<CheckedRelease>, String> {
    if !standard_channel() { return Ok(None); }
    let Some(directory) = cache::Directory::open(false)? else { return Ok(None); };
    cache::restore_in(&directory.path, env!("CARGO_PKG_VERSION"), PUBLIC_KEY)
        .map(|cached| cached.map(|(release, _)| release))
        .map_err(PrepareError::message)
}

fn selected_package(checked: &CheckedRelease) -> Result<&SignedRelease, String> {
    if !standard_channel() {
        return Err(text!(
            "此版本不支持应用内更新，请从发行页下载完整包。",
            "This build does not support in-app updates. Download the full archive from Releases."
        ).into());
    }
    let manifest = &checked.signed.manifest;
    if checked.comparison != Ordering::Greater || checked.release.version != manifest.version
        || version_parts(&manifest.version)? <= version_parts(env!("CARGO_PKG_VERSION"))?
    {
        return Err(invalid());
    }
    Ok(&checked.signed)
}

pub fn download(checked: &CheckedRelease, progress: mpsc::Sender<i16>) -> Result<(), String> {
    cache::download(selected_package(checked)?, progress)
}

#[derive(Debug)]
pub enum PrepareError {
    Redownload(String),
    Retry(String),
}

impl PrepareError {
    fn message(self) -> String {
        match self { Self::Redownload(message) | Self::Retry(message) => message }
    }
}

impl From<String> for PrepareError {
    fn from(message: String) -> Self { Self::Retry(message) }
}

pub fn prepare(checked: &CheckedRelease, cancel: crate::install::CancelInstall) -> Result<PreparedUpdate, PrepareError> {
    let selected = selected_package(checked)?;
    cancel.check()?;
    let directory = cache::Directory::open(false)?.ok_or_else(cache::changed)?;
    // 重新验签落盘的清单，锁住并从头校验同一 ZIP 句柄。绝不按路径重新打开后解压。
    let (cached, package) = cache::restore_in(&directory.path, env!("CARGO_PKG_VERSION"), PUBLIC_KEY)?
        .ok_or_else(cache::changed)?;
    if !selected.same_package(&cached.signed) { return Err(cache::changed()); }
    crate::install::prepare(package, &cached.release.version, cancel).map_err(PrepareError::Retry)
}

/// Checking only the configured path would miss a still-injected game after that setting changed.
pub fn ensure_game_exited() -> Result<(), String> {
    ensure_idle(None)
}

pub(crate) fn ensure_target_idle(exe: &std::path::Path) -> Result<(), String> {
    ensure_idle(Some(exe))
}

fn ensure_idle(target: Option<&std::path::Path>) -> Result<(), String> {
    use windows_sys::Win32::{Foundation::{ERROR_NO_MORE_FILES, GetLastError}, System::Diagnostics::ToolHelp::*};
    let snapshot = netburrow_core::process::Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })
        .map_err(|_| netburrow_core::text!("无法确认游戏已退出，请稍后重试", "Cannot confirm that the game has exited; try again").to_owned())?;
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut valid = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
    loop {
        if !valid {
            if unsafe { GetLastError() } != ERROR_NO_MORE_FILES {
                return Err(netburrow_core::text!("无法读取进程状态，暂不安装更新", "Process state is unavailable; update postponed").into());
            }
            return Ok(());
        }
        let end = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        if name.eq_ignore_ascii_case("isaac-ng.exe") || name.eq_ignore_ascii_case("netburrow-injector.exe") {
            return Err(netburrow_core::text!("请先完全退出游戏，待接入组件结束后再更新", "Fully exit the game and wait for its helper to stop before updating").into());
        }
        // 同一目录还可能由其他账号或会话使用；无法核实进程映像时不能假定目标空闲。
        if let Some(exe) = target
            && name.eq_ignore_ascii_case("NetBurrow.exe")
            && entry.th32ProcessID != std::process::id()
            && netburrow_core::process::uses_desktop_exe(entry.th32ProcessID, exe).map_err(|_| text!(
                "无法确认其他 NetBurrow 进程是否正在使用此目录，暂不替换文件。",
                "Cannot determine whether another NetBurrow process is using this folder. File replacement postponed."
            ).to_owned())?
        {
            return Err(text!(
                "请先退出正在使用同一目录的其他 NetBurrow 副本，包括其他账号或会话中的副本。",
                "Quit other copies of NetBurrow running from this folder, including those in other accounts or sessions."
            ).into());
        }
        valid = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::cache::restore_in;
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::{Digest, Sha256};
    use std::{fs, path::PathBuf, process::{Command, Stdio}, time::Duration};

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let mut id = [0u8; 8];
            getrandom::fill(&mut id).unwrap();
            let path = std::env::temp_dir().join(format!("netburrow-update-test-{}", u64::from_le_bytes(id)));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
    fn asset(bytes: &[u8]) -> Manifest {
        Manifest {
            platform: "win-x64".into(), version: "1.2.3".into(),
            filename: "NetBurrow-1.2.3-win-x64.zip".into(), size: bytes.len() as u64,
            sha256: Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect(),
            notes: "更新说明".into(),
        }
    }
    fn signed(asset: Manifest) -> (Vec<u8>, Vec<u8>, [u8; 32]) {
        let key = SigningKey::from_bytes(&[42; 32]); // Test-only key, never accepted by the app.
        let bytes = serde_json::to_vec(&asset).unwrap();
        let signature = key.sign(&bytes).to_bytes().to_vec();
        (bytes, signature, key.verifying_key().to_bytes())
    }

    #[test]
    fn authenticated_feed_rejects_tampering_wrong_signer_and_unsafe_assets() {
        let (bytes, signature, public) = signed(asset(b"package"));
        let checked = select(bytes.clone(), signature.clone(), "1.2.2", &public).unwrap();
        assert_eq!(checked.comparison, Ordering::Greater);
        let mut changed = bytes.clone();
        changed[0] ^= 1;
        assert!(verified_feed(&changed, &signature, &public).is_err());
        assert!(verified_feed(&bytes, &signature[..63], &public).is_err());
        assert!(verified_feed(&bytes, &signature, PUBLIC_KEY).is_err());
        let mut unsafe_asset = asset(b"package");
        unsafe_asset.filename = "../NetBurrow-1.2.3-win-x64.zip".into();
        let (data, sig, key) = signed(unsafe_asset);
        assert!(verified_feed(&data, &sig, &key).is_err());
        let mut unsigned_hash = asset(b"package");
        unsigned_hash.sha256.clear();
        let (data, sig, key) = signed(unsigned_hash);
        assert!(verified_feed(&data, &sig, &key).is_err());
        assert_eq!(select(bytes, signature, "1.2.10", &public).unwrap().comparison, Ordering::Less);
    }

    #[test]
    fn downloaded_package_survives_restart_but_changed_cache_is_rejected() {
        let dir = Temp::new();
        let package = b"original bytes";
        let asset = asset(package);
        let (bytes, signature, public) = signed(asset);
        let (sig_path, archive) = cache::sidecars(&dir.0, &bytes);
        fs::write(dir.0.join(FEED), bytes).unwrap();
        fs::write(sig_path, signature).unwrap();
        fs::write(&archive, package).unwrap();
        assert!(restore_in(&dir.0, "1.2.2", &public).unwrap().is_some());
        assert!(restore_in(&dir.0, "1.2.3", &public).unwrap().is_none());
        fs::write(&archive, b"tampered bytes").unwrap();
        assert!(restore_in(&dir.0, "1.2.2", &public).is_err());
        fs::write(&archive, b"partial").unwrap();
        assert!(restore_in(&dir.0, "1.2.2", &public).is_err());
    }

    #[test]
    fn game_guard_child() {
        if std::env::var_os("NETBURROW_UPDATE_GUARD_CHILD").is_some() { std::thread::sleep(Duration::from_secs(20)); }
    }
    #[test]
    fn running_game_blocks_install_without_terminating_it() {
        use std::os::windows::process::CommandExt;
        let dir = Temp::new();
        let exe = dir.0.join("isaac-ng.exe");
        fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let mut child = Command::new(&exe).args(["--exact", "update_package::tests::game_guard_child"])
            .env("NETBURROW_UPDATE_GUARD_CHILD", "1").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .creation_flags(0x08000000).spawn().unwrap();
        let blocked = ensure_game_exited().is_err();
        let alive = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(blocked && alive, "The game must block updates and remain running");
    }
}
