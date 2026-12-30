//! 安装权属于一个程序目录，不属于共享下载缓存。锁文件中的固定标识只用于
//! 认领临时文件；既不记录执行指令，也不是启动、安装或信任某个 EXE 的依据。
use super::{EXE, README, files, repair_error, storage_error};
use crate::update_package::ensure_target_idle;
use netburrow_core::{text as tr, windows_runtime};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const MARKER: &[u8] = b"NetBurrow.update-work.v1\n";

pub(super) struct Work {
    pub root: PathBuf,
    pub dir: PathBuf,
    pub lock: File,
    _root: File,
    _runtime: File,
    _work: File,
}

fn check_marker(lock: &mut File) -> io::Result<()> {
    if lock.metadata()?.len() == MARKER.len() as u64 {
        lock.rewind()?;
        let mut bytes = [0; MARKER.len()];
        lock.read_exact(&mut bytes)?;
        if bytes.as_slice() == MARKER { return Ok(()); }
    }
    Err(io::Error::other("unrecognized workspace"))
}

pub(super) fn busy() -> String {
    tr!(
        "这个文件夹里的 NetBurrow 正在更新，请稍后再打开。",
        "NetBurrow in this folder is being updated. Try opening it again later."
    ).into()
}

pub(super) fn retained() -> String {
    tr!(
        "无法安全清理 runtime\\update 中的临时文件，已保留现场。请勿运行其中的程序。",
        "The files under runtime\\update could not be safely cleaned up. Do not run programs from that folder."
    ).into()
}

impl Work {
    /// 普通启动绝不创建工作区。只有已明确请求安装，才在本目录申请写权限。
    pub fn open(root: PathBuf, create: bool) -> io::Result<Option<Self>> {
        let runtime = root.join("runtime");
        let dir = runtime.join("update");
        if !create && (!files::exists(&runtime)? || !files::exists(&dir)?) {
            return Ok(None);
        }
        let _root = files::pin_dir(&root)?;
        let _runtime = files::pin_dir(&runtime)?;
        if create && !files::exists(&dir)? { fs::create_dir(&dir)?; }
        let _work = files::pin_dir(&dir)?;
        let marker = dir.join("lock");
        let lock = if !files::exists(&marker)? && fs::read_dir(&dir)?.next().is_none() {
            // 上次已清空、尚未来得及移除的空目录，可留给下一次明确安装使用。
            if !create { return Ok(None); }
            let mut lock = File::options().read(true).write(true).create_new(true)
                .share_mode(0).open(&marker)?;
            lock.write_all(MARKER)?;
            lock.sync_all()?;
            lock
        } else {
            let mut lock = files::lock_file(&marker, false)?;
            check_marker(&mut lock)?;
            lock
        };
        Ok(Some(Self { root, dir, lock, _root, _runtime, _work }))
    }

    /// 父进程还持有原锁。子进程只接收已验证文件路径的同一个文件对象。
    pub fn receive(root: PathBuf, mut lock: File) -> Result<Self, String> {
        let runtime = root.join("runtime");
        let dir = runtime.join("update");
        let _root = files::pin_dir(&root).map_err(|_| storage_error())?;
        let _runtime = files::pin_dir(&runtime).map_err(|_| storage_error())?;
        let _work = files::pin_dir(&dir).map_err(|_| storage_error())?;
        check_marker(&mut lock).map_err(|_| storage_error())?;
        Ok(Self { root, dir, lock, _root, _runtime, _work })
    }

    pub fn clear(&self) -> Result<(), String> {
        // 先查明整个临时集合的归属再开始删；不因目录名碰巧相同就整树清空。
        check_entries(&self.dir, &["lock", "new", "old", "replace.tmp"])?;
        for set in ["new", "old"] {
            let dir = self.dir.join(set);
            if !files::exists(&dir).map_err(|_| retained())? { continue; }
            let _set = files::pin_dir(&dir).map_err(|_| retained())?;
            check_entries(&dir, if set == "new" { &[EXE, README, "runtime"] } else { &[EXE, "runtime"] })?;
            let runtime = dir.join("runtime");
            if files::exists(&runtime).map_err(|_| retained())? {
                let _components = files::pin_dir(&runtime).map_err(|_| retained())?;
                check_entries(&runtime, &windows_runtime::COMPONENTS.map(|(name, _)| name))?;
            }
        }
        files::clean_work(&self.dir).map_err(|_| retained())
    }

    pub fn finish(self) -> Result<(), String> {
        windows_runtime::validate(&self.root.join("runtime"))?;
        self.clear()?;
        drop(self.lock);
        fs::remove_file(self.dir.join("lock")).map_err(|_| retained())?;
        drop(self._work);
        fs::remove_dir(&self.dir).map_err(|_| retained())
    }

    /// 上一次安装进程已不存在。仅当前根 EXE 内嵌的摘要可以授权修复组件。
    /// 找不到匹配来源、发现陌生覆盖或游戏在运行时，一律保留文件、允许独立 LAN。
    pub fn recover(&self) -> Result<(), String> {
        let runtime = self.root.join("runtime");
        if windows_runtime::validate(&runtime).is_ok() { return Ok(()); }
        ensure_target_idle(&self.root.join(EXE)).map_err(|reason| netburrow_core::text_format!(
            "上次更新曾中断。{reason} 处理后请重新打开 NetBurrow 恢复运行组件。",
            "The previous update was interrupted. {reason} Reopen NetBurrow afterwards to restore the components."
        ))?;
        files::remove_pending(&self.dir).map_err(|_| retained())?;
        for (name, expected) in windows_runtime::COMPONENTS {
            let Some(expected) = expected else { return Err(repair_error()); };
            let target = runtime.join(name);
            let current = hash_if_present(&target)?;
            if current.is_some_and(|hash| matches_hex(&hash, expected)) { continue; }

            let mut source = None;
            let mut known = current.is_none();
            let mut pins = Vec::new();
            for set in ["old", "new"] {
                let dir = self.dir.join(set);
                if !files::exists(&dir).map_err(|_| repair_error())? { continue; }
                pins.push(files::pin_dir(&dir).map_err(|_| repair_error())?);
                let components = dir.join("runtime");
                if !files::exists(&components).map_err(|_| repair_error())? { continue; }
                pins.push(files::pin_dir(&components).map_err(|_| repair_error())?);
                let path = components.join(name);
                let Some(hash) = hash_if_present(&path)? else { continue; };
                if matches_hex(&hash, expected) {
                    source = Some((path, hash));
                } else if current == Some(hash) {
                    known = true;
                }
            }
            if !known { return Err(repair_error()); }
            let (path, hash) = source.ok_or_else(repair_error)?;
            ensure_target_idle(&self.root.join(EXE))?;
            files::replace(&self.dir.join("replace.tmp"), &path, &target, &hash, current.as_ref())
                .map_err(|_| storage_error())?;
        }
        windows_runtime::validate(&runtime)
    }

    /// 主程序提交成功后再更新说明。说明只读或被占用不会导致程序降级。
    pub fn readme(&self, hash: &files::DigestBytes) -> io::Result<()> {
        let target = self.root.join(README);
        let current = if files::exists(&target)? {
            let file = files::locked(&target)?;
            if file.metadata()?.len() > files::README_LIMIT { return Err(io::ErrorKind::InvalidData.into()); }
            Some(files::digest(&file)?)
        } else { None };
        if current == Some(*hash) { return Ok(()); }
        let new = self.dir.join("new");
        let _pin = files::pin_dir(&new)?;
        files::replace(&self.dir.join("replace.tmp"), &new.join(README), &target, hash, current.as_ref())
    }
}

fn check_entries(dir: &Path, allowed: &[&str]) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|_| retained())? {
        let entry = entry.map_err(|_| retained())?;
        let name = entry.file_name();
        if !allowed.iter().any(|item| name == *item)
            || !files::exists(&entry.path()).map_err(|_| retained())?
        {
            return Err(retained());
        }
        if name != "lock" && name != "old" && name != "new" && name != "runtime" {
            drop(files::locked(&entry.path()).map_err(|_| retained())?);
        }
    }
    Ok(())
}

fn hash_if_present(path: &Path) -> Result<Option<files::DigestBytes>, String> {
    if files::exists(path).map_err(|_| repair_error())? {
        let file = files::locked(path).map_err(|_| repair_error())?;
        return files::digest(&file).map(Some).map_err(|_| repair_error());
    }
    Ok(None)
}

fn matches_hex(hash: &files::DigestBytes, expected: &str) -> bool {
    let actual: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    actual == expected
}
