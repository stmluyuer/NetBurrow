//! 一次性交接：启动参数只有协议版本。受控子进程从父进程的匿名管道读工作描述，
//! 向同用户、同会话、路径匹配且被固定的直接父进程复制本轮事件和两个文件锁。
//! 两端都在场才允许继续；任一侧取消或提前退出均不能被当成确认。
use super::{EXE, Hashes, files, storage_error};
use netburrow_core::{i18n, process, text as tr};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr, sync::{Arc, OnceLock},
};
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType, GetFinalPathNameByHandleW},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            CREATE_NO_WINDOW, CreateEventW, GetCurrentProcess, OpenProcess,
            PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            SetEvent, WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

pub(super) const ARG: &str = "--netburrow-update-v1";
const READY_MS: u32 = 90_000;
const SHUTDOWN_MS: u32 = 30_000;
// 持有到进程结束，包括窗口销毁后的最后几次配置写入。安装和回退都续持同一文件对象。
static USER_LOCK: OnceLock<File> = OnceLock::new();

fn invalid() -> io::Error {
    io::Error::other("invalid update handoff")
}

pub(super) fn error() -> String {
    tr!(
        "无法与更新进程完成交接。请关闭其他副本后重试，或手动下载完整包。",
        "The update handoff failed. Close other copies and retry, or download the full ZIP."
    ).into()
}

fn user_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        .filter(|p| p.is_absolute()).ok_or_else(invalid)?;
    Ok(base.join("NetBurrow").join("instance.lock"))
}

pub(super) fn acquire_user() -> Result<(), String> {
    let unavailable = || tr!(
        "无法使用本机 AppData。请检查用户目录权限，设置不会保存到临时目录。",
        "Cannot access local AppData. Check its permissions. Settings will not be written to a temporary folder."
    ).to_owned();
    let path = user_path().map_err(|_| unavailable())?;
    fs::create_dir_all(path.parent().unwrap()).map_err(|_| unavailable())?;
    let file = super::files::lock_file(&path, true).map_err(|e| {
        if e.raw_os_error() == Some(32) {
            tr!("此账号正在另一会话中使用 NetBurrow，请先退出。", "Exit NetBurrow in the other session for this account first.").to_owned()
        } else { unavailable() }
    })?;
    USER_LOCK.set(file).map_err(|_| unavailable())
}

#[derive(Serialize, Deserialize)]
pub(super) enum Task {
    Install { previous_version: String, previous: Hashes, incoming: Hashes },
    Desktop { expected: Hashes, message: Option<String> },
}

#[derive(Serialize, Deserialize)]
struct Ticket {
    version: String,
    language: i18n::Language,
    parent: u32,
    user: usize,
    workspace: usize,
    ready: usize,
    proceed: usize,
    cancel: usize,
    task: Task,
}

fn owned(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() { return Err(io::Error::last_os_error()); }
    // 此处只接收成功创建或复制的本进程句柄，不接管管道内的远端句柄值。
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn event() -> io::Result<OwnedHandle> {
    owned(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })
}

fn signal(event: &OwnedHandle) -> io::Result<()> {
    if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 界面、解包线程与本轮安装进程等待同一只匿名事件。取消不需要排在就绪超时后面，
/// 也不会误取消用户下一次重新发起的安装。
#[derive(Clone)]
pub(crate) struct CancelInstall(Arc<OwnedHandle>);

impl CancelInstall {
    pub(super) fn new() -> Result<Self, String> {
        event().map(|handle| Self(Arc::new(handle))).map_err(|_| error())
    }

    pub(super) fn request(&self) -> io::Result<()> { signal(&self.0) }

    pub(crate) fn check(&self) -> Result<(), String> {
        match unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(()),
            WAIT_OBJECT_0 => Err(tr!("安装已取消。", "Installation canceled.").into()),
            _ => Err(error()),
        }
    }
}

fn wait(handles: &[HANDLE], ms: u32) -> io::Result<Option<usize>> {
    let value = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, ms) };
    if value == WAIT_TIMEOUT { return Ok(None); }
    if value < WAIT_OBJECT_0 + handles.len() as u32 {
        return Ok(Some((value - WAIT_OBJECT_0) as usize));
    }
    Err(io::Error::last_os_error())
}

pub(super) struct Outgoing {
    child: Child,
    ready: OwnedHandle,
    proceed: OwnedHandle,
    cancel: CancelInstall,
    committed: bool,
    sent: bool,
}

impl Outgoing {
    pub fn spawn(
        exe: &Path, lock: &File, version: &str, task: Task, cancel: CancelInstall,
    ) -> Result<Self, String> {
        let ready = event().map_err(|_| error())?;
        let proceed = event().map_err(|_| error())?;
        let ticket = Ticket {
            version: version.to_owned(),
            language: i18n::language(),
            parent: std::process::id(),
            user: USER_LOCK.get().ok_or_else(error)?.as_raw_handle() as usize,
            workspace: lock.as_raw_handle() as usize,
            ready: ready.as_raw_handle() as usize,
            proceed: proceed.as_raw_handle() as usize,
            cancel: cancel.0.as_raw_handle() as usize,
            task,
        };
        let bytes = serde_json::to_vec(&ticket).map_err(|_| error())?;
        cancel.check()?;
        let mut child = Command::new(exe).arg(ARG)
            .current_dir(exe.parent().ok_or_else(storage_error)?)
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn().map_err(|_| tr!(
                "无法启动更新程序。请检查文件占用或系统拦截提示。",
                "Could not start the updater. Check for locked files or an OS warning."
            ).to_owned())?;
        // 即便管道写到一半断开，也要把已启动的子进程交还给调用方，
        // 由它确认子进程退出后才能回退文件。
        let sent = child.stdin.take().is_some_and(|mut pipe| pipe.write_all(&bytes).is_ok());
        Ok(Self { child, ready, proceed, cancel, committed: false, sent })
    }

    pub fn wait_ready(&self) -> Result<(), String> {
        if !self.sent { return Err(error()); }
        match wait(&[self.cancel.0.as_raw_handle(), self.child.as_raw_handle(), self.ready.as_raw_handle()], READY_MS) {
            Ok(Some(0)) => Err(tr!("安装已取消。", "Installation canceled.").into()),
            Ok(Some(2)) => Ok(()),
            Ok(None) => Err(tr!(
                "等待新版程序启动超时，未确认安装。请稍后再试。",
                "The new app did not report ready in time. The update is unconfirmed."
            ).into()),
            _ => Err(error()),
        }
    }

    pub fn authorize(&mut self) -> Result<(), String> {
        self.cancel.check()?;
        if unsafe { WaitForSingleObject(self.child.as_raw_handle(), 0) } != WAIT_TIMEOUT {
            return Err(error());
        }
        signal(&self.proceed).map_err(|_| error())?;
        self.committed = true;
        Ok(())
    }

    /// 超时不说明新版已经退出，不能在它还运行时覆盖文件。
    pub fn cancel_and_wait(&self) -> bool {
        let _ = self.cancel.request();
        unsafe { WaitForSingleObject(self.child.as_raw_handle(), SHUTDOWN_MS) == WAIT_OBJECT_0 }
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        if !self.committed {
            // 即便窗口销毁或后台结果无人接收，也只能取消，绝不默认接着装。
            let _ = self.cancel.request();
        }
    }
}

fn parent_pid() -> io::Result<u32> {
    let snapshot = process::Handle::new(unsafe {
        CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    })?;
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut found = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while found != 0 {
        if entry.th32ProcessID == std::process::id() { return Ok(entry.th32ParentProcessID); }
        found = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    Err(invalid())
}

fn take_handle(parent: &OwnedHandle, source: usize) -> io::Result<OwnedHandle> {
    let mut raw = ptr::null_mut();
    if unsafe {
        DuplicateHandle(parent.as_raw_handle(), source as HANDLE, GetCurrentProcess(),
            &mut raw, 0, 0, DUPLICATE_SAME_ACCESS)
    } == 0 {
        return Err(io::Error::last_os_error());
    }
    owned(raw)
}

fn take_lock(parent: &OwnedHandle, source: usize, path: &Path) -> io::Result<File> {
    let handle = take_handle(parent, source)?;
    let mut name = vec![0u16; 32768];
    let count = unsafe {
        GetFinalPathNameByHandleW(handle.as_raw_handle(), name.as_mut_ptr(), name.len() as u32, 0)
    } as usize;
    if count == 0 || count >= name.len() { return Err(invalid()); }
    let actual = PathBuf::from(std::ffi::OsString::from_wide(&name[..count]));
    // 锁是独占打开的，不能通过重开锁文件做 canonicalize。
    let expected = path.parent().ok_or_else(invalid)?.canonicalize()?.join(path.file_name().ok_or_else(invalid)?);
    if actual != expected { return Err(invalid()); }
    Ok(File::from(handle))
}

pub(super) struct Incoming {
    parent: OwnedHandle,
    ready: OwnedHandle,
    proceed: OwnedHandle,
    cancel: OwnedHandle,
}

impl Incoming {
    pub fn receive(root: &Path, installer: bool) -> io::Result<(Self, File, Task)> {
        let pid = parent_pid()?;
        let parent = owned(unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_DUP_HANDLE, 0, pid)
        })?;
        let parent_exe = if installer { root.join(EXE) } else { files::path(root, "runtime/update/new").join(EXE) };
        if !process::same_path(&process::desktop_image(pid)?, &parent_exe)
            || unsafe { GetFileType(io::stdin().as_raw_handle()) } != FILE_TYPE_PIPE
        {
            return Err(invalid());
        }
        let mut input = Vec::new();
        io::stdin().lock().take(16384).read_to_end(&mut input)?;
        let data: Ticket = serde_json::from_slice(&input).map_err(|_| invalid())?;
        if data.parent != pid || data.version != env!("CARGO_PKG_VERSION")
            || installer != matches!(data.task, Task::Install { .. })
            || unsafe { WaitForSingleObject(parent.as_raw_handle(), 0) } != WAIT_TIMEOUT
        {
            return Err(invalid());
        }
        let user = take_lock(&parent, data.user, &user_path()?)?;
        let workspace = take_lock(&parent, data.workspace, &files::path(root, "runtime/update/lock"))?;
        let ready = take_handle(&parent, data.ready)?;
        let proceed = take_handle(&parent, data.proceed)?;
        let cancel = take_handle(&parent, data.cancel)?;
        USER_LOCK.set(user).map_err(|_| invalid())?;
        i18n::set_language(data.language);
        Ok((Self { parent, ready, proceed, cancel }, workspace, data.task))
    }

    pub fn ready(&self) -> Result<(), String> {
        signal(&self.ready).map_err(|_| error())
    }

    /// 明确同意和进程结束可能同时可见，因此优先取同意；仅有退出信号不能继续。
    pub fn approved(&self, ms: u32) -> Result<bool, String> {
        match wait(&[self.proceed.as_raw_handle(), self.cancel.as_raw_handle(), self.parent.as_raw_handle()], ms) {
            Ok(Some(0)) => Ok(true),
            Ok(None) => Ok(false),
            _ => Err(error()),
        }
    }

    pub fn parent_exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.parent.as_raw_handle(), SHUTDOWN_MS) == WAIT_OBJECT_0 }
    }
}
