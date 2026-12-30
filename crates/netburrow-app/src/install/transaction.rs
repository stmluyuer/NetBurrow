//! 仅由本轮已验证的新版本执行。新、旧原件都留在工作区，切换时复制，
//! 入口最后换、最先退。安装进程不读写玩家设置，也不接受任意目标路径。
use super::{
    EXE, Hashes, CancelInstall, archive::{self, Staged}, files,
    handoff::{Incoming, Outgoing, Task}, repair_error, storage_error, workspace::Work,
};
use crate::update_package::ensure_target_idle;
use netburrow_core::{text as tr, text_format as trf};
use std::{fs, path::Path};

fn occupied() -> String {
    tr!(
        "程序文件被占用或无法替换。请退出其他副本，检查目录权限后重试。",
        "App files are in use or cannot be replaced. Close other copies and check folder permissions."
    ).into()
}

fn interrupted() -> String {
    tr!(
        "未能安全完成更新。请退出所有副本和游戏，从发行页将完整包解压到新文件夹；设置仍在 AppData。",
        "The update could not finish safely. Exit all copies and the game, then extract the full release into a new folder. Your settings remain in AppData."
    ).into()
}

fn waiting() -> String {
    tr!(
        "无法确认上一个进程已退出，已停止替换。请等待程序退出后再打开 NetBurrow.exe。",
        "Could not confirm that the previous process exited. File replacement stopped. Wait for it to exit before reopening NetBurrow.exe."
    ).into()
}

/// 先同时独占检查三件，再从这些句柄制作完整、可复核的备份。
fn backup(work: &Work, previous: &Hashes) -> Result<Staged, String> {
    let mut sources = Vec::new();
    for name in files::program_names() {
        let file = files::lock_file(&files::path(&work.root, &name), false).map_err(|_| occupied())?;
        sources.push((name, file));
    }
    let dir = work.dir.join("old");
    fs::create_dir(&dir).map_err(|_| storage_error())?;
    let _pin = files::pin_dir(&dir).map_err(|_| storage_error())?;
    fs::create_dir(dir.join("runtime")).map_err(|_| storage_error())?;
    let _runtime = files::pin_dir(&dir.join("runtime")).map_err(|_| storage_error())?;
    for (name, file) in sources {
        let size = file.metadata().map_err(|_| occupied())?.len();
        if size == 0 || size > files::LIMIT { return Err(repair_error()); }
        let hash = files::write_new(file, &files::path(&dir, &name), size).map_err(|_| storage_error())?;
        if previous.get(&name) != Some(&hash) { return Err(repair_error()); }
    }
    Staged::pin(&dir, previous.clone())
}

fn replace_set(
    work: &Work, source: &Path, expected: &Hashes, other: &Hashes, restoring: bool,
) -> Result<(), String> {
    files::remove_pending(&work.dir).map_err(|_| storage_error())?;
    let mut order: Vec<_> = files::program_names().collect();
    if restoring { order.reverse(); }
    for name in order {
        let target = files::path(&work.root, &name);
        let hash = expected.get(&name).ok_or_else(repair_error)?;
        let before = other.get(&name).ok_or_else(repair_error)?;
        if files::is_expected(&target, hash).map_err(|_| occupied())? { continue; }
        ensure_target_idle(&work.root.join(EXE))?;
        files::replace(
            &work.dir.join("replace.tmp"), &files::path(source, &name), &target, hash, Some(before),
        ).map_err(|_| occupied())?;
    }
    Ok(())
}

enum LaunchFailure {
    Stopped(String),
    Unconfirmed,
}

/// 成套复核后保持只读锁直到收到界面回执。超时未退出与普通启动失败分开处理。
fn restart(work: &Work, version: &str, expected: &Hashes, message: Option<String>) -> Result<(), LaunchFailure> {
    let mut pins = Vec::new();
    for name in files::program_names() {
        let hash = expected.get(&name).ok_or_else(|| LaunchFailure::Stopped(repair_error()))?;
        let file = files::pin_matching(&files::path(&work.root, &name), hash)
            .map_err(|_| LaunchFailure::Stopped(repair_error()))?;
        pins.push(file);
    }
    let mut child = Outgoing::spawn(
        &work.root.join(EXE), &work.lock, version, Task::Desktop { expected: expected.clone(), message },
        CancelInstall::new().map_err(LaunchFailure::Stopped)?,
    ).map_err(LaunchFailure::Stopped)?;
    if let Err(error) = child.wait_ready().and_then(|_| child.authorize()) {
        return Err(if child.cancel_and_wait() {
            LaunchFailure::Stopped(error)
        } else {
            LaunchFailure::Unconfirmed
        });
    }
    Ok(())
}

fn switch(work: &Work, stage: &Staged, previous: &Hashes, previous_version: &str) -> Result<(), String> {
    let mut saved = None;
    let result = (|| {
        ensure_target_idle(&work.root.join(EXE))?;
        saved = Some(backup(work, previous)?);
        replace_set(work, &work.dir.join("new"), &stage.hashes, previous, false)
    })();
    let reason = match result {
        Ok(()) => match restart(work, env!("CARGO_PKG_VERSION"), &stage.hashes, None) {
            Ok(()) => return Ok(()),
            Err(LaunchFailure::Unconfirmed) => return Err(waiting()),
            Err(LaunchFailure::Stopped(error)) => error,
        },
        Err(error) => error,
    };

    // 未开始替换时（包括游戏被重新打开），旧版完整即可重开，不强行碰文件。
    if files::inventory(&work.root).as_ref().ok() != Some(previous) {
        let saved = saved.as_ref().ok_or_else(interrupted)?;
        replace_set(work, &work.dir.join("old"), &saved.hashes, &stage.hashes, true)
            .map_err(|_| interrupted())?;
    }
    let message = trf!(
        "更新未完成，已重新打开原版本。{reason}",
        "The update did not finish. The previous version has reopened. {reason}"
    );
    restart(work, previous_version, previous, Some(message)).map_err(|failure| match failure {
        LaunchFailure::Unconfirmed => waiting(),
        LaunchFailure::Stopped(_) => interrupted(),
    })
}

pub(super) fn install(
    channel: Incoming, work: Work, previous_version: String, previous: Hashes, incoming: Hashes,
) -> Result<(), String> {
    // 此时原 UI 还在等 ready。确认前出错时只需退出，交给原 UI 报告，不能弹窗阻塞交接。
    let Ok(stage) = archive::for_install(&work.dir.join("new"), incoming) else { return Ok(()); };
    if files::inventory(&work.root).as_ref().ok() != Some(&previous)
        || channel.ready().is_err()
        || !matches!(channel.approved(180_000), Ok(true))
    {
        return Ok(());
    }
    if !channel.parent_exited() { return Err(waiting()); }
    drop(channel);
    switch(&work, &stage, &previous, &previous_version)
}
