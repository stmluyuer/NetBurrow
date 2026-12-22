//! Finder 会合并同一应用的打开请求；不同下载副本也不能同时占用相同配置或会话。
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;

pub struct SingleInstance(File);

impl SingleInstance {
    pub fn acquire() -> Result<Option<Self>, String> {
        let dir = crate::config_directory();
        let open = || -> std::io::Result<Option<Self>> {
            fs::create_dir_all(&dir)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(dir.join("desktop.lock"))?;
            match file.try_lock() {
                Ok(()) => {
                    file.set_len(0)?;
                    Ok(Some(Self(file)))
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    // 文件大小仅作唤回标记，多次打开可合并。异常退出由内核释放锁。
                    file.set_len(1)?;
                    Ok(None)
                }
                Err(std::fs::TryLockError::Error(e)) => Err(e),
            }
        };
        open().map_err(|e| {
            crate::text_format!(
                "无法打开本机设置目录，请检查访问权限：{e}",
                "Cannot access the settings folder. Check permissions: {e}"
            )
        })
    }

    pub fn activation_requested(&self) -> bool {
        self.0.metadata().is_ok_and(|m| m.len() != 0) && self.0.set_len(0).is_ok()
    }
}
