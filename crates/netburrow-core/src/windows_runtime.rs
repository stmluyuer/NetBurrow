//! Windows 原版联机组件只属于当前程序目录；独立 LAN 不依赖这些文件。
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

pub const COMPONENTS: [(&str, Option<&str>); 2] = [
    ("netburrow-injector.exe", option_env!("NETBURROW_INJECTOR_SHA256")),
    ("netburrow_hook.dll", option_env!("NETBURROW_HOOK_SHA256")),
];
const SIZES: [Option<&str>; 2] = [
    option_env!("NETBURROW_INJECTOR_SIZE"),
    option_env!("NETBURROW_HOOK_SIZE"),
];
const MAX_COMPONENT_SIZE: u64 = 64 * 1024 * 1024;

// 普通 Cargo 构建可以不绑定；标准包、特殊包或局部设置了绑定的构建都必须成套。
const _: () = {
    if option_env!("NETBURROW_WINDOWS_CHANNEL").is_some()
        || COMPONENTS[0].1.is_some() || COMPONENTS[1].1.is_some()
        || SIZES[0].is_some() || SIZES[1].is_some()
    {
        let mut index = 0;
        while index < COMPONENTS.len() {
            let (Some(hash), Some(size)) = (COMPONENTS[index].1, SIZES[index]) else {
                panic!("Windows packages require both component sizes and SHA-256 hashes");
            };
            assert!(hash.len() == 64 && !size.is_empty(), "Invalid Windows component binding");
            index += 1;
        }
    }
};

pub fn directory() -> Result<PathBuf, String> {
    std::env::current_exe().ok()
        .and_then(|exe| exe.parent().map(|root| root.join("runtime")))
        .ok_or_else(|| crate::text!(
            "无法定位程序目录。请完整解压程序，保留 runtime 文件夹。",
            "Cannot locate the application folder. Extract the entire package and keep the runtime folder."
        ).into())
}

pub fn validate(dir: &Path) -> Result<(), String> {
    checks(Some(dir)).try_for_each(|(_, result)| result)
}

// 预检逐件报告；真正启用时在 worker 中再查一次，不沿用上次预检结果。
pub(crate) fn checks(dir: Option<&Path>) -> impl Iterator<Item = (&'static str, Result<(), String>)> {
    COMPONENTS.into_iter().zip(SIZES).map(move |((name, digest), size)| {
        let result = match dir {
            Some(dir) => validate_component(dir, name, digest, size),
            None => Err(crate::text!("无法定位程序目录", "Cannot locate the application folder")),
        };
        (name, result.map_err(|reason| crate::text_format!(
            "{name}：{reason}。请完整解压程序，保留 runtime 文件夹。",
            "{name}: {reason}. Extract the entire package and keep the runtime folder."
        )))
    })
}

fn validate_component(
    dir: &Path, name: &str, digest: Option<&str>, size: Option<&str>,
) -> Result<(), &'static str> {
    let access = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => crate::text!("组件缺失", "Component missing"),
        _ => crate::text!("无法读取组件", "Cannot read component"),
    };
    let folder = fs::symlink_metadata(dir).map_err(access)?;
    if !folder.is_dir() || folder.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(crate::text!("runtime 不是普通文件夹", "runtime is not a regular folder"));
    }
    // 同一句柄核对 PE、长度与摘要，读取期间不允许替换或写入。
    let mut file = File::options().read(true).share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(dir.join(name)).map_err(access)?;
    let info = file.metadata().map_err(access)?;
    if !info.is_file() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(crate::text!("组件不是普通文件", "Component is not a regular file"));
    }
    let mismatch = crate::text!("与当前程序不是同一套组件", "Component does not match this build");
    if info.len() > MAX_COMPONENT_SIZE || size.is_some_and(|s| s.parse().ok() != Some(info.len())) {
        return Err(mismatch);
    }
    crate::process::validate_x86_file(&mut file)
        .map_err(|_| crate::text!("不是有效的 32 位组件", "Invalid x86 component"))?;
    if let Some(expected) = digest {
        file.rewind().map_err(access)?;
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer).map_err(access)?;
            if count == 0 { break; }
            hash.update(&buffer[..count]);
        }
        let actual: String = hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
        if actual != expected { return Err(mismatch); }
    }
    Ok(())
}
