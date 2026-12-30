//! 只读已锁定、已验签的完整 ZIP。旧版能展开后续版本的平层 runtime；
//! 真正允许替换的文件集合由目标版的内嵌组件表决定，而不取决于压缩包路径。
use super::{EXE, README, CancelInstall, Hashes, files, storage_error};
use netburrow_core::text as tr;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};
use zip::{CompressionMethod, HasZipMetadata, ZipArchive};

const MAX_ENTRIES: usize = 16;

fn invalid() -> String {
    tr!(
        "更新包的文件布局或内容不正确，请从发行页下载完整的 Windows 包。",
        "Unexpected update contents. Download the full Windows ZIP from the release page."
    ).into()
}

fn entry_limit(name: &str) -> Option<u64> {
    match name {
        EXE => Some(files::LIMIT),
        README => Some(files::README_LIMIT),
        _ => {
            let leaf = name.strip_prefix("runtime/")?;
            let stem = leaf.strip_suffix(".exe").or_else(|| leaf.strip_suffix(".dll"))?;
            if stem.len() > 100 || !(stem.starts_with("netburrow-") || stem.starts_with("netburrow_"))
                || !stem.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
            {
                return None;
            }
            Some(files::COMPONENT_LIMIT)
        }
    }
}

fn check_main(file: &mut File) -> io::Result<()> {
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos)?;
    let offset = u32::from_le_bytes(dos[60..64].try_into().unwrap()) as u64;
    if &dos[..2] != b"MZ" || offset > 16 * 1024 * 1024 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut pe = [0; 26];
    file.read_exact(&mut pe)?;
    if &pe[..6] != b"PE\0\0\x64\x86" || pe[24..26] != [0x0b, 0x02]
        || u16::from_le_bytes([pe[22], pe[23]]) & 0x2000 != 0
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// 父进程从解包完成起锁住每个文件，直到目标进程核对并取得自己的句柄。
pub(super) struct Staged {
    pub hashes: Hashes,
    _pins: Vec<File>,
}

impl Staged {
    pub fn pin(dir: &Path, hashes: Hashes) -> Result<Self, String> {
        let mut pins = vec![
            files::pin_dir(dir).map_err(|_| storage_error())?,
            files::pin_dir(&dir.join("runtime")).map_err(|_| storage_error())?,
        ];
        for (name, expected) in &hashes {
            if entry_limit(name).is_none() { return Err(invalid()); }
            let mut file = files::pin_matching(&files::path(dir, name), expected).map_err(|_| invalid())?;
            if name == EXE {
                file.rewind().and_then(|_| check_main(&mut file)).map_err(|_| invalid())?;
            }
            pins.push(file);
        }
        Ok(Self { hashes, _pins: pins })
    }
}

/// 目标程序重新核对固定名单和本版独有的 x86 绑定，不信任传入的写入目标。
pub(super) fn for_install(dir: &Path, hashes: Hashes) -> Result<Staged, String> {
    if hashes.len() != netburrow_core::windows_runtime::COMPONENTS.len() + 2
        || !hashes.contains_key(README)
        || files::program_names().any(|name| !hashes.contains_key(&name))
    {
        return Err(invalid());
    }
    let stage = Staged::pin(dir, hashes)?;
    netburrow_core::windows_runtime::validate(&dir.join("runtime"))?;
    Ok(stage)
}

fn open_archive(mut package: &File) -> Result<ZipArchive<&File>, String> {
    let mut zip = ZipArchive::new(package).map_err(|_| invalid())?;
    // zip 8.6 按原始文件名建索引，重名项会被最后一项覆盖。按库解析出的注释
    // 长度定位 ZIP 尾记录，核对去重前的条目数；本通道的小包不需要 ZIP64 计数。
    let mut end = [0u8; 22];
    let tail = (end.len() + zip.comment().len()) as i64;
    package.seek(SeekFrom::End(-tail)).and_then(|_| package.read_exact(&mut end))
        .map_err(|_| invalid())?;
    let entries = usize::from(u16::from_le_bytes([end[10], end[11]]));
    if &end[..4] != b"PK\x05\x06" || !(2..=MAX_ENTRIES).contains(&entries)
        || entries != zip.len() || zip.has_overlapping_files().map_err(|_| invalid())?
    {
        return Err(invalid());
    }
    Ok(zip)
}

pub(super) fn unpack(package: File, root: &Path, dest: &Path, cancel: &CancelInstall) -> Result<Staged, String> {
    cancel.check()?;
    let mut zip = open_archive(&package)?;
    let mut sizes = BTreeMap::new();
    let mut unpacked = 0;
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).map_err(|_| invalid())?;
        let name = entry.name();
        let limit = entry_limit(name).ok_or_else(invalid)?;
        // 与签发端一致：额外拒绝 DOS 卷标、目录、设备、重解析点和非普通 Unix 类型。
        let attributes = entry.get_metadata().external_attributes;
        if entry.name_raw() != name.as_bytes() || !entry.is_file() || entry.encrypted()
            || !matches!(entry.compression(), CompressionMethod::Stored | CompressionMethod::Deflated)
            || attributes & 0x458 != 0 || !matches!((attributes >> 16) & 0o170000, 0 | 0o100000)
            || entry.unix_mode().is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000))
            || entry.size() == 0 || entry.size() > limit || sizes.insert(name.to_owned(), entry.size()).is_some()
        {
            return Err(invalid());
        }
        unpacked += entry.size();
    }
    if !sizes.contains_key(EXE) || !sizes.contains_key(README) || unpacked > files::LIMIT {
        return Err(invalid());
    }
    // 除展开和整套备份外，先换的组件也可能比旧版大。按实际替换顺序算峰值，
    // 每步先写副本再释放旧文件，按相反顺序回退时同样够用。
    let mut occupied = unpacked;
    let mut changes = Vec::new();
    for name in files::program_names() {
        let file = files::locked(&files::path(root, &name)).map_err(|_| storage_error())?;
        let info = file.metadata().map_err(|_| storage_error())?;
        if info.permissions().readonly() || info.len() > files::LIMIT { return Err(storage_error()); }
        occupied += info.len();
        changes.push((info.len(), sizes.remove(&name).unwrap_or(0)));
    }
    let mut peak = occupied;
    for (old, new) in changes {
        peak = peak.max(occupied + new);
        occupied = occupied + new - old;
    }
    files::available(root, peak.max(occupied + sizes.values().sum::<u64>()))?;
    fs::create_dir(dest).map_err(|_| storage_error())?;
    let _dir = files::pin_dir(dest).map_err(|_| storage_error())?;
    fs::create_dir(dest.join("runtime")).map_err(|_| storage_error())?;
    let _runtime = files::pin_dir(&dest.join("runtime")).map_err(|_| storage_error())?;
    let mut hashes = Hashes::new();
    for index in 0..zip.len() {
        cancel.check()?;
        let mut entry = zip.by_index(index).map_err(|_| invalid())?;
        let name = entry.name().to_owned();
        let size = entry.size();
        let hash = files::write_new(&mut entry, &files::path(dest, &name), size).map_err(|e| {
            if e.kind() == io::ErrorKind::InvalidData { invalid() } else { storage_error() }
        })?;
        hashes.insert(name, hash);
    }
    cancel.check()?;
    Staged::pin(dest, hashes)
}

#[test]
fn rejects_duplicate_zip_names_before_staging() {
    use std::{io::{Cursor, Write}, os::windows::fs::OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.set_comment("local update").unwrap();
    for name in [EXE, README, "README.tx2"] {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(b"x").unwrap();
    }
    let mut bytes = zip.finish().unwrap().into_inner();
    let path = std::env::temp_dir().join(format!("netburrow-update-{}.zip", std::process::id()));
    let mut file = File::options().create_new(true).read(true).write(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(path).unwrap();
    file.write_all(&bytes).unwrap();
    assert_eq!(open_archive(&file).unwrap().len(), 3);

    // ZipWriter 本身禁止重名。在本地文件头和中央目录同时改成等长的重名项。
    for start in 0..=bytes.len() - README.len() {
        if &bytes[start..start + README.len()] == b"README.tx2" {
            bytes[start..start + README.len()].copy_from_slice(README.as_bytes());
        }
    }
    file.rewind().unwrap();
    file.write_all(&bytes).unwrap();
    assert!(open_archive(&file).is_err());
}
