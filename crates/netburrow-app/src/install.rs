//! Windows 标准包的更新入口。签名与缓存属于 update_package；从此处开始只读
//! 已复验的同一个 ZIP 句柄。正常启动、临时安装和受控重开在读写配置前分流。
mod archive;
mod files;
mod handoff;
mod transaction;
mod ui;
mod workspace;

pub(crate) use handoff::CancelInstall;
pub(crate) use ui::Progress;

use crate::update_package::{ensure_target_idle, standard_channel};
use handoff::{Incoming, Outgoing, Task};
use netburrow_core::{SingleInstance, diagnostics, text as tr, windows_runtime};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};
use workspace::Work;

const EXE: &str = "NetBurrow.exe";
const README: &str = "README.txt";
type Hashes = BTreeMap<String, files::DigestBytes>;

fn repair_error() -> String {
    tr!(
        "无法确认程序与组件成套。请将完整包解压到新文件夹，保留 runtime 文件夹。",
        "Cannot verify the app and its components. Extract the entire archive to a new folder and keep runtime."
    ).into()
}

fn storage_error() -> String {
    tr!(
        "无法写入程序目录。请检查文件占用、权限和磁盘空间，或从发行页下载完整包解压到新文件夹。",
        "Cannot write to the app folder. Check locks, permissions and free space, or extract the full release to a new folder."
    ).into()
}

pub struct PreparedUpdate {
    pending: Option<(Outgoing, Work)>,
}

impl PreparedUpdate {
    /// 发出唯一有效的执行指令。父进程在此之后必须真正退出，不能最小化到托盘。
    pub fn launch(mut self) -> Result<(), String> {
        let (child, _) = self.pending.as_mut().ok_or_else(handoff::error)?;
        child.authorize()?;
        self.pending = None;
        Ok(())
    }
}

impl Drop for PreparedUpdate {
    fn drop(&mut self) {
        let Some((child, work)) = self.pending.take() else { return; };
        // 准备结果迟到、关闭窗口或保存失败只会取消。清理不能阻塞 UI，
        // 进程提前结束时工作区仍可在下次普通启动时辨认。
        let result = thread::Builder::new().name("netburrow-update-cancel".into()).spawn(move || {
            if child.cancel_and_wait() && let Err(error) = work.finish() {
                diagnostics::record("WARN", "update cleanup", &error);
            }
        });
        if result.is_err() { diagnostics::record("WARN", "update cleanup", &workspace::retained()); }
    }
}

pub fn prepare(package: File, version: &str, cancel: CancelInstall) -> Result<PreparedUpdate, String> {
    if !standard_channel() { return Err(repair_error()); }
    cancel.check()?;
    let root = files::current_root()?;
    ensure_target_idle(&root.join(EXE))?;
    // 先固定本次原件，再用运行中主程序的绑定检查组件。不能把校验后混入的文件
    // 当成可回退版本，也不能用一套残缺的程序去清理上次的有效备份。
    let previous = archive::Staged::pin(&root, files::inventory(&root)?).map_err(|_| repair_error())?;
    windows_runtime::validate(&root.join("runtime"))?;
    let work = Work::open(root, true).map_err(|e| {
        if e.raw_os_error() == Some(32) { workspace::busy() } else { storage_error() }
    })?.ok_or_else(storage_error)?;
    work.clear()?;
    let dest = work.dir.join("new");
    let start = archive::unpack(package, &work.root, &dest, &cancel).and_then(|stage| {
        let child = Outgoing::spawn(&dest.join(EXE), &work.lock, version, Task::Install {
            previous_version: env!("CARGO_PKG_VERSION").into(),
            previous: previous.hashes.clone(),
            incoming: stage.hashes.clone(),
        }, cancel)?;
        Ok((child, stage))
    });
    let error = match start {
        Ok((child, _stage)) => {
            let Err(error) = child.wait_ready() else {
                return Ok(PreparedUpdate { pending: Some((child, work)) });
            };
            if !child.cancel_and_wait() { return Err(workspace::busy()); }
            error
        }
        Err(error) => error,
    };
    if let Err(cleanup) = work.finish() {
        diagnostics::record("WARN", "update cleanup", &cleanup);
    }
    Err(error)
}

struct Trial {
    channel: Incoming,
    work: Work,
    readme: Option<files::DigestBytes>,
    ready_sent: bool,
}

#[derive(Default)]
pub struct Startup {
    trial: Option<Trial>,
    first_frame: Option<u64>,
    inspect: Option<Receiver<Result<Option<Work>, String>>>,
    cleanup: Option<Receiver<Result<(), String>>>,
    pub problem: Option<String>,
    pub install_problem: Option<String>,
    notice: Option<String>,
    pub restored: bool,
}

impl Startup {
    fn inspect_runtime(&mut self, work: Option<Work>) {
        let (tx, rx) = mpsc::channel();
        let job = thread::Builder::new().name("netburrow-runtime".into()).spawn(move || {
            let result = if let Some(work) = work {
                work.recover().map(|_| Some(work))
            } else {
                windows_runtime::directory().and_then(|dir| windows_runtime::validate(&dir)).map(|_| None)
            };
            let _ = tx.send(result);
        });
        if job.is_ok() { self.inspect = Some(rx); } else { self.problem = Some(repair_error()); }
    }

    pub fn confirming(&self) -> bool { self.trial.is_some() }
    pub fn painted(&mut self, ctx: &eframe::egui::Context) {
        self.first_frame.get_or_insert_with(|| ctx.cumulative_frame_nr());
    }
    pub fn runtime_ready(&self) -> bool { self.inspect.is_none() && self.problem.is_none() }
    pub fn can_install(&self) -> bool {
        self.runtime_ready() && self.install_problem.is_none() && self.cleanup.is_none()
    }

    /// 第一帧实际绘制后才向安装进程回复。未收到反向确认前，不能启动检查、
    /// 写设置或恢复日常操作；父进程中断时由下一次普通启动重新判断。
    pub fn confirm(&mut self, frame: u64) -> Result<bool, String> {
        let Some(trial) = &mut self.trial else { return Ok(true); };
        // egui 可以在一帧内多次布局，第二次布局不等于上一帧已经完成。
        if self.first_frame.is_none_or(|first| frame <= first) { return Ok(false); }
        if !trial.ready_sent {
            trial.channel.ready()?;
            trial.ready_sent = true;
        }
        if !trial.channel.approved(0)? { return Ok(false); }
        let trial = self.trial.take().unwrap();
        self.finish(trial.work, Some(trial.channel), trial.readme);
        Ok(true)
    }

    fn finish(&mut self, work: Work, parent: Option<Incoming>, readme: Option<files::DigestBytes>) {
        let (tx, rx) = mpsc::channel();
        let job = thread::Builder::new().name("netburrow-update-cleanup".into()).spawn(move || {
            let result = (|| {
                if parent.is_some_and(|channel| !channel.parent_exited()) {
                    return Err(workspace::retained());
                }
                let skipped = readme.is_some_and(|hash| work.readme(&hash).is_err());
                work.finish()?;
                if skipped {
                    return Err(tr!(
                        "程序已更新，但 README.txt 未能替换。请检查文件是否只读或被占用。",
                        "The app was updated, but README.txt could not be replaced. Check whether it is read-only or in use."
                    ).into());
                }
                Ok(())
            })();
            let _ = tx.send(result);
        });
        if job.is_ok() { self.cleanup = Some(rx); } else { self.notice = Some(workspace::retained()); }
    }

    pub fn poll(&mut self, ctx: &eframe::egui::Context) -> Option<String> {
        if let Some(rx) = &self.inspect
            && self.first_frame.is_some_and(|first| ctx.cumulative_frame_nr() > first)
        {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                result => {
                    self.inspect = None;
                    match result.unwrap_or_else(|_| Err(repair_error())) {
                        Ok(Some(work)) => self.finish(work, None, None),
                        Ok(None) => {}
                        Err(error) => self.problem = Some(error),
                    }
                }
            }
        }
        if let Some(rx) = &self.cleanup {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                result => {
                    self.cleanup = None;
                    if let Err(error) = result.unwrap_or_else(|_| Err(workspace::retained())) {
                        diagnostics::record("WARN", "update cleanup", &error);
                        self.notice = Some(error);
                    }
                }
            }
        }
        self.notice.take()
    }
}

/// 手工运行保留位置下的 EXE（包括备份）不能变成另一个普通桌面实例。
fn stage_root(dir: &Path) -> Option<(&Path, bool)> {
    let name = dir.file_name()?;
    let new = name.eq_ignore_ascii_case("new");
    if !new && !name.eq_ignore_ascii_case("old") { return None; }
    let update = dir.parent()?;
    let runtime = update.parent()?;
    if !update.file_name()?.eq_ignore_ascii_case("update")
        || !runtime.file_name()?.eq_ignore_ascii_case("runtime")
    {
        return None;
    }
    Some((runtime.parent()?, new))
}

type Desktop = Option<(Option<SingleInstance>, Startup)>;

fn controlled(root: &Path, installer: bool) -> Result<Desktop, String> {
    // 受控启动失败时父进程还在等回执，不能弹出另一个阻塞式错误框。
    let Ok((channel, lock, task)) = Incoming::receive(root, installer) else { return Ok(None); };
    let Ok(work) = Work::receive(root.to_owned(), lock) else { return Ok(None); };
    let Ok(instance) = SingleInstance::continue_update() else { return Ok(None); };
    match task {
        Task::Install { previous_version, previous, incoming } => {
            transaction::install(channel, work, previous_version, previous, incoming)?;
            Ok(None)
        }
        Task::Desktop { mut expected, message } => {
            let readme = expected.remove(README);
            if files::inventory(root).as_ref().ok() != Some(&expected)
                || windows_runtime::validate(&root.join("runtime")).is_err()
            {
                return Ok(None);
            }
            Ok(Some((Some(instance), Startup {
                trial: Some(Trial { channel, work, readme, ready_sent: false }),
                restored: message.is_some(),
                notice: message.or_else(|| Some(tr!("更新已完成。", "Update complete.").into())),
                ..Default::default()
            })))
        }
    }
}

pub fn boot(smoke: bool) -> Result<Desktop, String> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).map_err(|_| repair_error())?;
    let dir = exe.parent().ok_or_else(repair_error)?;
    let stage = stage_root(dir);
    let internal = std::env::args_os().skip(1)
        .any(|arg| arg.to_string_lossy().starts_with("--netburrow-update-"));
    if internal {
        if !standard_channel() || std::env::args_os().skip(1).ne([handoff::ARG])
            || exe.file_name().is_none_or(|name| !name.eq_ignore_ascii_case(EXE))
        {
            return Ok(None);
        }
        return match stage {
            Some((root, true)) => controlled(root, true),
            Some((_, false)) => Ok(None),
            None => controlled(dir, false),
        };
    }
    if stage.is_some() {
        return Err(tr!(
            "这是更新临时文件。请从软件根目录打开 NetBurrow.exe。",
            "This is an update work file. Start NetBurrow.exe from the main app folder."
        ).into());
    }
    if smoke { return Ok(Some((None, Startup::default()))); }

    // 临时接手时命名对象仍在，但托盘窗口可能已退。此时不要只发一个无人响应的唤回事件。
    let workspace = Work::open(dir.to_owned(), false);
    if matches!(&workspace, Err(e) if e.raw_os_error() == Some(32)) {
        return Err(workspace::busy());
    }
    let Some(instance) = SingleInstance::acquire()? else { return Ok(None); };
    handoff::acquire_user()?;
    if let Ok(settings) = netburrow_core::load_settings() {
        netburrow_core::i18n::set_language(settings.language);
    }
    let mut startup = Startup::default();
    if standard_channel() {
        startup.install_problem = files::current_root().err();
    }
    let work = match workspace {
        Ok(work) if standard_channel() && startup.install_problem.is_none() => work,
        Ok(_) => None,
        Err(_) => {
            startup.notice = Some(workspace::retained());
            startup.install_problem = Some(workspace::retained());
            None
        }
    };
    startup.inspect_runtime(work);
    Ok(Some((Some(instance), startup)))
}
