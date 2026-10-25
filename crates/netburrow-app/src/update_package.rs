//! Authenticated, whole-package updates. Only signed stable releases from our repository are accepted.
use std::{cmp::Ordering, fs, io::Read, path::Path, sync::mpsc};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use velopack::{UpdateInfo, UpdateManager, VelopackAsset, VelopackAssetFeed};
use super::update_check::{CheckedRelease, Release};

pub const PUBLIC_KEY: &[u8; 32] = include_bytes!("../assets/update-public-key.bin");
pub const MAX_FEED: usize = 1024 * 1024;
const MAX_PACKAGE: u64 = 512 * 1024 * 1024;
const FEED: &str = "netburrow-feed.json";
const SIGNATURE: &str = "netburrow-feed.json.sig";
const BASE: &str = "/stmluyuer/NetBurrow/releases";

#[derive(Clone, Debug)]
pub struct SignedRelease {
    pub asset: VelopackAsset,
    feed: Vec<u8>,
    signature: Vec<u8>,
}

fn invalid() -> String {
    netburrow_core::text!("更新签名或清单无效，已拒绝更新", "Invalid update signature or feed; update rejected").into()
}

pub fn version_parts(version: &str) -> Result<[u64; 3], String> {
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() != 3 { return Err(invalid()); }
    let mut result = [0; 3];
    for (part, target) in parts.into_iter().zip(result.iter_mut()) {
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
            return Err(invalid());
        }
        *target = part.parse().map_err(|_| invalid())?;
    }
    Ok(result)
}

fn validate_asset(asset: &VelopackAsset) -> Result<(), String> {
    version_parts(&asset.Version)?;
    // File names from signed metadata still must not be paths or command arguments.
    if asset.PackageId != "NetBurrow" || asset.Type != "Full"
        || asset.FileName.is_empty() || asset.FileName.len() > 160
        || !asset.FileName.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        || !asset.FileName.starts_with("NetBurrow-") || !asset.FileName.ends_with("-full.nupkg")
        || asset.FileName.contains("..") || asset.Size == 0 || asset.Size > MAX_PACKAGE
        || asset.SHA256.len() != 64 || !asset.SHA256.bytes().all(|b| b.is_ascii_hexdigit())
        || asset.NotesMarkdown.chars().count() > 12_000
    { return Err(invalid()); }
    Ok(())
}

fn verified_feed(bytes: &[u8], signature: &[u8], key: &[u8; 32]) -> Result<VelopackAssetFeed, String> {
    if bytes.is_empty() || bytes.len() > MAX_FEED { return Err(invalid()); }
    let signature = Signature::from_slice(signature).map_err(|_| invalid())?;
    VerifyingKey::from_bytes(key).map_err(|_| invalid())?
        .verify_strict(bytes, &signature).map_err(|_| invalid())?;
    let feed: VelopackAssetFeed = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if feed.Assets.is_empty() || feed.Assets.len() > 64 { return Err(invalid()); }
    for asset in &feed.Assets { validate_asset(asset)?; }
    Ok(feed)
}

fn select(bytes: Vec<u8>, signature: Vec<u8>, current: &str, key: &[u8; 32]) -> Result<CheckedRelease, String> {
    let feed = verified_feed(&bytes, &signature, key)?;
    let asset = feed.Assets.into_iter().max_by_key(|a| version_parts(&a.Version).unwrap()).unwrap();
    let comparison = version_parts(&asset.Version)?.cmp(&version_parts(current)?);
    Ok(CheckedRelease {
        release: Release { version: asset.Version.clone(), notes: asset.NotesMarkdown.clone() },
        comparison,
        signed: SignedRelease { asset, feed: bytes, signature },
    })
}

pub fn check() -> Result<CheckedRelease, String> {
    let bytes = super::update_transport::get(&format!("{BASE}/latest/download/releases.win.json"), MAX_FEED)?;
    let signature = super::update_transport::get(&format!("{BASE}/latest/download/releases.win.json.sig"), 64)?;
    select(bytes, signature, env!("CARGO_PKG_VERSION"), PUBLIC_KEY)
}

fn locator() -> Result<velopack::locator::VelopackLocator, String> {
    velopack::locator::auto_locate_app_manifest(velopack::locator::LocationContext::FromCurrentExe)
        .map_err(|_| netburrow_core::text!("请从完整便携包启动，开发目录不支持安装更新", "Launch the complete portable package; updates cannot be installed from a development folder").into())
}

fn bounded_read(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    fs::File::open(path).map_err(|e| e.to_string())?.take(max as u64 + 1)
        .read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() > max { return Err(invalid()); }
    Ok(bytes)
}

pub fn restore() -> Result<Option<CheckedRelease>, String> {
    let Ok(location) = locator() else { return Ok(None); };
    restore_in(&location.get_packages_dir(), env!("CARGO_PKG_VERSION"), PUBLIC_KEY)
}

fn restore_in(packages: &Path, current: &str, key: &[u8; 32]) -> Result<Option<CheckedRelease>, String> {
    if !packages.join(FEED).exists() { return Ok(None); }
    let checked = select(bounded_read(&packages.join(FEED), MAX_FEED)?, bounded_read(&packages.join(SIGNATURE), 64)?, current, key)?;
    if checked.comparison != Ordering::Greater || !packages.join(&checked.signed.asset.FileName).exists() { return Ok(None); }
    verify_package(&packages.join(&checked.signed.asset.FileName), &checked.signed.asset)?;
    Ok(Some(checked))
}

fn authenticate(release: &SignedRelease) -> Result<(), String> {
    let feed = verified_feed(&release.feed, &release.signature, PUBLIC_KEY)?;
    // Never trust a separately serialized or edited asset alongside the signed bytes.
    if !feed.Assets.iter().any(|asset| serde_json::to_vec(asset).ok() == serde_json::to_vec(&release.asset).ok()) {
        return Err(invalid());
    }
    if version_parts(&release.asset.Version)? <= version_parts(env!("CARGO_PKG_VERSION"))? { return Err(invalid()); }
    Ok(())
}

fn verify_package(path: &Path, asset: &VelopackAsset) -> Result<(), String> {
    validate_asset(asset)?;
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    if file.metadata().map_err(|e| e.to_string())?.len() != asset.Size { return Err(invalid()); }
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut total = 0;
    loop {
        let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 { break; }
        total += count as u64;
        if total > asset.Size { return Err(invalid()); }
        hash.update(&buffer[..count]);
    }
    let digest: String = hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    if total != asset.Size || !digest.eq_ignore_ascii_case(&asset.SHA256) { return Err(invalid()); }
    Ok(())
}

struct GithubPackageSource;
impl velopack::sources::UpdateSource for GithubPackageSource {
    fn get_release_feed(&self, _: &str, _: &velopack::bundle::Manifest, _: &str) -> Result<VelopackAssetFeed, velopack::Error> {
        // Selection happens only after our signature check.
        Err(velopack::Error::NotSupported("Use the signed NetBurrow feed".into()))
    }
    fn download_release_entry(&self, asset: &VelopackAsset, file: &Path, progress: Option<mpsc::Sender<i16>>) -> Result<(), velopack::Error> {
        validate_asset(asset).map_err(velopack::Error::Other)?;
        let path = format!("{BASE}/download/v{}/{}", asset.Version, asset.FileName);
        super::update_transport::download(&path, file, asset.Size, progress).map_err(velopack::Error::Other)
    }
}

fn manager() -> Result<UpdateManager, String> {
    UpdateManager::new(GithubPackageSource, Some(velopack::UpdateOptions {
        MaximumDeltasBeforeFallback: -1, ..Default::default()
    }), None).map_err(|e| e.to_string())
}

fn persist_release(packages: &Path, signed: &SignedRelease) -> Result<(), String> {
    fs::write(packages.join(FEED), &signed.feed).map_err(|e| e.to_string())?;
    fs::write(packages.join(SIGNATURE), &signed.signature).map_err(|e| e.to_string())
}

pub fn download(checked: &CheckedRelease, progress: mpsc::Sender<i16>) -> Result<(), String> {
    authenticate(&checked.signed)?;
    let packages = locator()?.get_packages_dir();
    let destination = packages.join(&checked.signed.asset.FileName);
    // Velopack skips existing files; explicitly verify them before allowing reuse.
    if destination.exists() && verify_package(&destination, &checked.signed.asset).is_err() {
        fs::remove_file(&destination).map_err(|e| e.to_string())?;
    }
    let update = UpdateInfo { TargetFullRelease: checked.signed.asset.clone(), ..Default::default() };
    manager()?.download_updates(&update, Some(progress)).map_err(|e| e.to_string())?;
    verify_package(&destination, &checked.signed.asset)?;
    persist_release(&packages, &checked.signed)
}

pub struct PreparedUpdate {
    manager: UpdateManager,
    asset: VelopackAsset,
    // Deny changes to the verified package until this process exits and the updater takes over.
    _package: fs::File,
}

pub fn prepare(checked: &CheckedRelease) -> Result<PreparedUpdate, String> {
    use std::os::windows::fs::OpenOptionsExt;
    authenticate(&checked.signed)?;
    let path = locator()?.get_packages_dir().join(&checked.signed.asset.FileName);
    let file = fs::OpenOptions::new().read(true).share_mode(1).open(&path).map_err(|e| e.to_string())?;
    verify_package(&path, &checked.signed.asset)?;
    Ok(PreparedUpdate { manager: manager()?, asset: checked.signed.asset.clone(), _package: file })
}

impl PreparedUpdate {
    pub fn launch(&self) -> Result<(), String> {
        // Caller has stopped networking, checked game processes again, and will close normally.
        self.manager.wait_exit_then_apply_updates(&self.asset, true, true, Vec::<String>::new()).map_err(|e| e.to_string())
    }
}

/// Checking only the configured path would miss a still-injected game after that setting changed.
pub fn ensure_game_exited() -> Result<(), String> {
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
        valid = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::{path::PathBuf, process::{Command, Stdio}, time::Duration};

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
    fn asset(bytes: &[u8]) -> VelopackAsset {
        VelopackAsset {
            PackageId: "NetBurrow".into(), Version: "1.2.3".into(), Type: "Full".into(),
            FileName: "NetBurrow-1.2.3-full.nupkg".into(), Size: bytes.len() as u64,
            SHA256: Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect(),
            NotesMarkdown: "更新说明".into(), ..Default::default()
        }
    }
    fn signed(asset: VelopackAsset) -> (Vec<u8>, Vec<u8>, [u8; 32]) {
        let key = SigningKey::from_bytes(&[42; 32]); // Test-only key, never accepted by the app.
        let bytes = serde_json::to_vec(&VelopackAssetFeed { Assets: vec![asset] }).unwrap();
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
        unsafe_asset.FileName = "../NetBurrow-1.2.3-full.nupkg".into();
        let (data, sig, key) = signed(unsafe_asset);
        assert!(verified_feed(&data, &sig, &key).is_err());
        let mut unsigned_hash = asset(b"package");
        unsigned_hash.SHA256.clear();
        let (data, sig, key) = signed(unsigned_hash);
        assert!(verified_feed(&data, &sig, &key).is_err());
        assert_eq!(select(bytes, signature, "1.2.10", &public).unwrap().comparison, Ordering::Less);
    }

    #[test]
    fn downloaded_package_survives_restart_but_changed_cache_is_rejected() {
        let dir = Temp::new();
        let package = b"original bytes";
        let asset = asset(package);
        let (bytes, signature, public) = signed(asset.clone());
        fs::write(dir.0.join(FEED), bytes).unwrap();
        fs::write(dir.0.join(SIGNATURE), signature).unwrap();
        fs::write(dir.0.join(&asset.FileName), package).unwrap();
        assert!(restore_in(&dir.0, "1.2.2", &public).unwrap().is_some());
        assert!(restore_in(&dir.0, "1.2.3", &public).unwrap().is_none());
        fs::write(dir.0.join(&asset.FileName), b"tampered bytes").unwrap();
        assert!(restore_in(&dir.0, "1.2.2", &public).is_err());
        fs::write(dir.0.join(&asset.FileName), b"partial").unwrap();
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
