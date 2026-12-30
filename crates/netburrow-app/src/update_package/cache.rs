//! 用户锁保证同一账号的更新任务串行；缓存中没有安装目标或执行授权。
use super::{BASE, CheckedRelease, FEED, MAX_FEED, Manifest, PLATFORM, PrepareError, SignedRelease, is_sha256, select};
use netburrow_core::text;
use sha2::{Digest, Sha256};
use std::{
    cmp::Ordering,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::{ffi::OsStrExt, fs::{MetadataExt, OpenOptionsExt}, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr, sync::mpsc,
};
use windows_sys::Win32::{
    Foundation::{ERROR_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED, ERROR_HANDLE_DISK_FULL, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetDiskFreeSpaceExW, GetFileInformationByHandle,
    },
};

const ZIP_PART: &str = "download.zip.part";
const FEED_PART: &str = "manifest.json.part";
const SIG_PART: &str = "manifest.sig.part";

fn unavailable() -> String {
    text!(
        "无法访问更新缓存，请检查本机用户数据目录权限，或从发行页手动下载。",
        "Cannot access the update cache. Check local app data permissions or download manually from Releases."
    ).into()
}

fn no_space() -> String {
    text!("用户数据所在磁盘空间不足，请腾出空间后重试。", "Not enough space on the app data drive. Free up space and try again.").into()
}

fn io_error(error: io::Error) -> String {
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL | ERROR_DISK_QUOTA_EXCEEDED) => no_space(),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) =>
            text!("更新缓存正在使用，请稍后重试。", "The update cache is in use. Try again later.").into(),
        _ => unavailable(),
    }
}

pub(super) fn changed() -> PrepareError {
    PrepareError::Redownload(text!(
        "更新包缺失、已更改或校验失败，请重新下载。",
        "The update is missing, changed, or did not pass verification. Download it again."
    ).into())
}

fn invalid_manifest() -> PrepareError {
    PrepareError::Redownload(text!(
        "缓存中的更新清单或签名无效，请重新下载。",
        "The cached update manifest or signature is invalid. Download the update again."
    ).into())
}

pub(super) struct Directory {
    pub(super) path: PathBuf,
    _parents: Vec<File>,
}

impl Directory {
    pub(super) fn open(create: bool) -> Result<Option<Self>, String> {
        // 不能沿用设置目录缺失时的临时目录回退。逐层固定目录，不穿过联接或符号链接。
        let mut path = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
            .filter(|base| base.is_absolute()).ok_or_else(unavailable)?;
        let mut parents = Vec::new();
        for name in ["", "NetBurrow", "updates", PLATFORM] {
            if !name.is_empty() {
                path.push(name);
                if create && let Err(error) = fs::create_dir(&path)
                    && error.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(io_error(error));
                }
            }
            let handle = match OpenOptions::new().read(true).access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&path)
            {
                Ok(handle) => handle,
                Err(e) if !name.is_empty() && !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(io_error(e)),
            };
            let info = handle.metadata().map_err(io_error)?;
            if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(unavailable());
            }
            parents.push(handle);
        }
        Ok(Some(Self { path, _parents: parents }))
    }
}

fn open_file(path: &Path) -> Result<Option<File>, String> {
    let file = match OpenOptions::new().read(true).share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(e)),
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    if info.nNumberOfLinks != 1
        || info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE) != 0
    {
        return Err(unavailable());
    }
    Ok(Some(file))
}

fn read_metadata(path: &Path, max: usize) -> Result<Option<Vec<u8>>, String> {
    let Some(file) = open_file(path)? else { return Ok(None); };
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes).map_err(io_error)?;
    Ok(Some(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// 用清单原文摘要而非版本号分组。只有最后原子替换 FEED 才会改变可恢复的那一组。
pub(super) fn sidecars(directory: &Path, feed: &[u8]) -> (PathBuf, PathBuf) {
    let key = hex(&Sha256::digest(feed));
    (directory.join(format!("release-{key}.sig")), directory.join(format!("release-{key}.zip")))
}

fn verify_package(file: &mut File, manifest: &Manifest) -> Result<(), PrepareError> {
    if file.metadata().map_err(io_error)?.len() != manifest.size { return Err(changed()); }
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut total = 0;
    loop {
        let count = file.read(&mut buffer).map_err(io_error)?;
        if count == 0 { break; }
        total += count as u64;
        if total > manifest.size { return Err(changed()); }
        hash.update(&buffer[..count]);
    }
    if total != manifest.size || hex(&hash.finalize()) != manifest.sha256 { return Err(changed()); }
    file.rewind().map_err(io_error)?;
    Ok(())
}

pub(super) fn restore_in(
    directory: &Path, current: &str, key: &[u8; 32],
) -> Result<Option<(CheckedRelease, File)>, PrepareError> {
    let Some(feed) = read_metadata(&directory.join(FEED), MAX_FEED)? else { return Ok(None); };
    if feed.len() > MAX_FEED { return Err(invalid_manifest()); }
    let (signature, archive) = sidecars(directory, &feed);
    let signature = read_metadata(&signature, 64)?.ok_or_else(invalid_manifest)?;
    let checked = select(feed, signature, current, key).map_err(|_| invalid_manifest())?;
    if checked.comparison != Ordering::Greater { return Ok(None); }
    let mut package = open_file(&archive)?.ok_or_else(changed)?;
    verify_package(&mut package, &checked.signed.manifest)?;
    Ok(Some((checked, package)))
}

fn require_space(path: &Path, needed: u64) -> Result<(), String> {
    let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0;
    if unsafe { GetDiskFreeSpaceExW(name.as_ptr(), &mut available, ptr::null_mut(), ptr::null_mut()) } == 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    if available < needed { return Err(no_space()); }
    Ok(())
}

fn create_part(path: &Path) -> Result<File, String> {
    OpenOptions::new().create_new(true).read(true).write(true).share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path).map_err(io_error)
}

fn write_part(path: &Path, bytes: &[u8]) -> Result<File, String> {
    let mut file = create_part(path)?;
    file.write_all(bytes).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    Ok(file)
}

fn remove_file(path: &Path) -> Result<(), String> {
    if let Some(file) = open_file(path)? {
        drop(file);
        fs::remove_file(path).map_err(io_error)?;
    }
    Ok(())
}

// 只清理本通道约定的临时文件和失去清单引用的配套文件，不递归删除目录。
fn cleanup(directory: &Path) -> Result<(), String> {
    for part in [ZIP_PART, SIG_PART, FEED_PART] { remove_file(&directory.join(part))?; }
    let active = read_metadata(&directory.join(FEED), MAX_FEED)?.map(|feed| sidecars(directory, &feed));
    for entry in fs::read_dir(directory).map_err(io_error)? {
        let path = entry.map_err(io_error)?.path();
        if active.as_ref().is_some_and(|(sig, zip)| *sig == path || *zip == path) { continue; }
        let Some(name) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("release-")) else { continue; };
        let Some(key) = name.strip_suffix(".sig").or_else(|| name.strip_suffix(".zip")) else { continue; };
        if is_sha256(key) {
            remove_file(&path)?;
        }
    }
    Ok(())
}

fn store(directory: &Path, release: &SignedRelease, progress: mpsc::Sender<i16>) -> Result<(), String> {
    let manifest = &release.manifest;
    let feed = directory.join(FEED);
    let (signature, archive) = sidecars(directory, &release.feed);
    for target in [&feed, &signature, &archive] {
        // 替换前也不接管已有链接或其他文件类型。
        if let Some(file) = open_file(target)?
            && file.metadata().map_err(io_error)?.permissions().readonly()
        {
            return Err(unavailable());
        }
    }
    require_space(directory, manifest.size + release.feed.len() as u64 + release.signature.len() as u64)?;
    let feed_part = directory.join(FEED_PART);
    let sig_part = directory.join(SIG_PART);
    let zip_part = directory.join(ZIP_PART);
    let feed_file = write_part(&feed_part, &release.feed)?;
    let sig_file = write_part(&sig_part, &release.signature)?;
    let mut package = create_part(&zip_part)?;
    let source = format!("{BASE}/download/v{}/{}", manifest.version, manifest.filename);
    crate::update_transport::download(&source, manifest.size, progress, |chunk| package.write_all(chunk).map_err(io_error))?;
    package.sync_all().map_err(io_error)?;
    package.rewind().map_err(io_error)?;
    verify_package(&mut package, manifest).map_err(PrepareError::message)?;
    drop(package);
    fs::rename(zip_part, archive).map_err(io_error)?;
    drop(sig_file);
    fs::rename(sig_part, signature).map_err(io_error)?;
    drop(feed_file);
    fs::rename(feed_part, feed).map_err(io_error)
}

pub(super) fn download(release: &SignedRelease, progress: mpsc::Sender<i16>) -> Result<(), String> {
    let directory = Directory::open(true)?.ok_or_else(unavailable)?;
    cleanup(&directory.path)?;
    let result = store(&directory.path, release, progress);
    if cleanup(&directory.path).is_err() {
        // 已提交的清单仍可恢复；不能把旧包暂时清理失败报成下载失败。
        netburrow_core::diagnostics::record("WARN", "update", "Could not clean inactive update cache files");
    }
    result
}
