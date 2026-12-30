//! 更新只写当前副本的受管文件。签名保护下载的内容；磁盘上的链接、别名和
//! 正在使用的文件仍需在真正操作时检查，不能由 ZIP 文件名或缓存路径授权。
use super::{EXE, README, Hashes, repair_error, storage_error};
use netburrow_core::{process::wide, text as tr, windows_runtime::COMPONENTS};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{fs::{MetadataExt, OpenOptionsExt}, io::AsRawHandle},
    path::{Path, PathBuf}, ptr,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_RENAME_INFO,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileRenameInfo, GetDiskFreeSpaceExW,
        GetFileInformationByHandle, SetFileInformationByHandle,
    },
};

pub(super) const LIMIT: u64 = 512 * 1024 * 1024;
pub(super) const COMPONENT_LIMIT: u64 = 64 * 1024 * 1024;
pub(super) const README_LIMIT: u64 = 64 * 1024;
pub(super) type DigestBytes = [u8; 32];

fn unsafe_path() -> io::Error {
    io::Error::other("unexpected file type or link")
}

fn check_file(file: &File) -> io::Result<()> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0
        || info.nNumberOfLinks != 1 || !file.metadata()?.is_file()
    {
        return Err(unsafe_path());
    }
    Ok(())
}

/// 保持目录句柄且不共享删除，防止检查后目录被移走或改成链接。
pub(super) fn pin_dir(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(unsafe_path());
    }
    Ok(file)
}

pub(super) fn lock_file(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new().read(true).write(true).create(create).share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    check_file(&file)?;
    Ok(file)
}

pub(super) fn locked(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    check_file(&file)?;
    Ok(file)
}

pub(super) fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => Err(unsafe_path()),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn available(dir: &Path, needed: u64) -> Result<(), String> {
    let mut bytes = 0;
    if unsafe {
        GetDiskFreeSpaceExW(wide(dir).as_ptr(), &mut bytes, ptr::null_mut(), ptr::null_mut())
    } == 0 {
        return Err(storage_error());
    }
    if bytes < needed {
        return Err(tr!(
            "程序所在磁盘空间不足。请腾出空间再安装，下载的更新已保留。",
            "Not enough space on the app drive. Free some space and retry; the download is retained."
        ).into());
    }
    Ok(())
}

/// 同时计算实际输出的摘要并限制展开量，不相信压缩包自报的长度。
fn transfer(input: impl Read, mut output: impl Write, limit: u64) -> io::Result<(u64, DigestBytes)> {
    let mut input = input.take(limit + 1);
    let mut buffer = [0u8; 64 * 1024];
    let mut digest = Sha256::new();
    let mut total = 0;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 { break; }
        total += count as u64;
        if total > limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "size limit exceeded"));
        }
        digest.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    Ok((total, digest.finalize().into()))
}

pub(super) fn digest(file: &File) -> io::Result<DigestBytes> {
    let size = file.metadata()?.len();
    if size == 0 || size > LIMIT { return Err(unsafe_path()); }
    let (read, hash) = transfer(file, io::sink(), size)?;
    if read != size { return Err(io::ErrorKind::UnexpectedEof.into()); }
    Ok(hash)
}

pub(super) fn write_new(input: impl Read, dest: &Path, size: u64) -> io::Result<DigestBytes> {
    let file = OpenOptions::new().write(true).create_new(true).share_mode(0).open(dest)?;
    write_contents(input, &file, size)
}

fn write_contents(input: impl Read, file: &File, size: u64) -> io::Result<DigestBytes> {
    let (written, hash) = transfer(input, file, size)?;
    if written != size { return Err(io::ErrorKind::UnexpectedEof.into()); }
    file.sync_all()?;
    Ok(hash)
}

pub(super) fn pin_matching(path: &Path, expected: &DigestBytes) -> io::Result<File> {
    let file = locked(path)?;
    if digest(&file)? != *expected { return Err(unsafe_path()); }
    Ok(file)
}

pub(super) fn is_expected(path: &Path, expected: &DigestBytes) -> io::Result<bool> {
    Ok(digest(&locked(path)?)? == *expected)
}

/// 始终按刚写好的独占句柄改名。若先关闭再按 replace.tmp 找文件，第三方有机会
/// 在复核和替换之间换掉临时文件。普通 FileRenameInfo 不越过占用检查，也不跨卷复制。
fn rename_held(file: &File, target: &Path, replace: bool) -> io::Result<()> {
    use std::mem::{offset_of, size_of};
    let name = wide(target);
    let offset = offset_of!(FILE_RENAME_INFO, FileName);
    let bytes = (offset + name.len() * size_of::<u16>()).max(size_of::<FILE_RENAME_INFO>());
    // FILE_RENAME_INFO 的末尾是变长 UTF-16 名称，按 HANDLE 的对齐要求分配整块缓冲。
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let raw = buffer.as_mut_ptr().cast::<u8>();
    let info = raw.cast::<FILE_RENAME_INFO>();
    unsafe {
        (*info).Anonymous.ReplaceIfExists = replace;
        (*info).RootDirectory = ptr::null_mut();
        (*info).FileNameLength = ((name.len() - 1) * size_of::<u16>()) as u32;
        ptr::copy_nonoverlapping(name.as_ptr(), raw.add(offset).cast::<u16>(), name.len());
        if SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfo, raw.cast(), bytes as u32) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// 备份、展开原件均保留到新界面确认。每个目标先写同卷副本，再一次替换，
/// 不把正在执行的 EXE 移走，不出现「已删除根入口、尚未放入新版」的间隙。
pub(super) fn replace(
    temp: &Path, source: &Path, target: &Path, expected: &DigestBytes, previous: Option<&DigestBytes>,
) -> io::Result<()> {
    let original = locked(source)?;
    let len = original.metadata()?.len();
    if len == 0 || len > LIMIT { return Err(unsafe_path()); }
    let pending = File::options().read(true).write(true).create_new(true)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE).share_mode(0).open(temp)?;
    if write_contents(&original, &pending, len)? != *expected { return Err(unsafe_path()); }
    check_file(&pending)?;
    // 仅覆盖已识别为本轮版本的文件；独占失败时留给回退/下一次恢复。
    if let Some(old) = previous {
        let current = lock_file(target, false)?;
        if digest(&current)? != *old { return Err(unsafe_path()); }
    } else if exists(target)? {
        return Err(unsafe_path());
    }
    rename_held(&pending, target, previous.is_some())?;
    drop(pending);
    if !is_expected(target, expected)? { return Err(unsafe_path()); }
    Ok(())
}

pub(super) fn runtime_names() -> impl Iterator<Item = String> {
    COMPONENTS.into_iter().map(|(name, _)| format!("runtime/{name}"))
}

pub(super) fn program_names() -> impl Iterator<Item = String> {
    runtime_names().chain(std::iter::once(EXE.to_owned()))
}

/// ZIP 用正斜杠；canonicalize 得到的 Windows 扩展路径不能直接拼带 / 的字符串。
/// 调用处只传本版固定名称或已通过 entry_limit 的 ZIP 条目。
pub(super) fn path(dir: &Path, name: &str) -> PathBuf {
    name.split('/').fold(dir.to_owned(), |base, part| base.join(part))
}

pub(super) fn inventory(root: &Path) -> Result<Hashes, String> {
    program_names().map(|name| {
        let hash = locked(&path(root, &name)).and_then(|f| digest(&f)).map_err(|_| repair_error())?;
        Ok((name, hash))
    }).collect()
}

pub(super) fn current_root() -> Result<PathBuf, String> {
    let current = std::env::current_exe().map_err(|_| repair_error())?;
    if current.file_name().is_none_or(|name| !name.eq_ignore_ascii_case(EXE)) {
        return Err(tr!(
            "请保留 NetBurrow.exe 的原文件名，或手动下载完整包。",
            "Keep the original NetBurrow.exe name or download the complete package manually."
        ).into());
    }
    // 先检查入口本身，再解析实际目录；不能沿文件链接去更新另一个副本。
    let dir = current.parent().ok_or_else(repair_error)?;
    let _pin = pin_dir(dir).map_err(|_| repair_error())?;
    let _exe = locked(&current).map_err(|_| repair_error())?;
    fs::canonicalize(dir).map_err(|_| repair_error())
}

// 仅删除一次更新的明确文件。严禁递归移除玩家目录或跟随磁盘链接。
fn remove_known_file(path: &Path) -> io::Result<()> {
    if exists(path)? {
        drop(locked(path)?);
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove_set(dir: &Path) -> io::Result<()> {
    if !exists(dir)? { return Ok(()); }
    let pin = pin_dir(dir)?;
    let runtime = dir.join("runtime");
    if exists(&runtime)? {
        let handles = pin_dir(&runtime)?;
        for name in runtime_names() { remove_known_file(&path(dir, &name))?; }
        drop(handles);
        fs::remove_dir(runtime)?;
    }
    for name in [EXE, README] {
        remove_known_file(&dir.join(name))?;
    }
    drop(pin);
    fs::remove_dir(dir)
}

pub(super) fn clean_work(dir: &Path) -> io::Result<()> {
    remove_known_file(&dir.join("replace.tmp"))?;
    remove_set(&dir.join("new"))?;
    remove_set(&dir.join("old"))
}

pub(super) fn remove_pending(dir: &Path) -> io::Result<()> {
    remove_known_file(&dir.join("replace.tmp"))
}
