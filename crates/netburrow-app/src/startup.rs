//! Current-user autorun. Launching the app only reads the current registration.
#[cfg(windows)]
use std::{borrow::Cow, path::Path};

// 更新后进程可能保留扩展前缀。只转换有常规写法的盘符和 UNC 路径，
// 不对注册表中的路径做 canonicalize，以免访问其他副本或触发网络连接。
#[cfg(windows)]
fn run_path(path: &str) -> Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if let [drive, b':', b'\\', ..] = rest.as_bytes()
            && drive.is_ascii_alphabetic()
        {
            return Cow::Borrowed(rest);
        }
        if rest.get(..4).is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"UNC\")) {
            return Cow::Owned(format!(r"\\{}", &rest[4..]));
        }
    }
    Cow::Borrowed(path)
}

#[cfg(windows)]
fn command_line(exe: &Path) -> Result<String, String> {
    let path = exe.to_str().ok_or(netburrow_core::text!("无法读取程序路径", "Cannot read application path"))?;
    if path.contains(['"', '\0']) {
        return Err(netburrow_core::text!("程序路径无效", "Invalid application path").into());
    }
    let command = format!("\"{}\"", run_path(path));
    if command.encode_utf16().count() + 1 > 260 {
        return Err(netburrow_core::text!("程序路径过长，请移至较短路径后重试", "Application path is too long. Move the app to a shorter path and try again.").into());
    }
    Ok(command)
}

#[cfg(windows)]
mod native {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS},
        System::Registry::*,
    };
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "NetBurrow";
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }
    fn error(code: u32) -> String {
        netburrow_core::text_format!("无法更新启动项：{}", "Cannot access startup settings: {}",
            std::io::Error::from_raw_os_error(code as i32)
        )
    }

    enum Registration {
        Disabled,
        Current,
        Elsewhere,
    }

    fn registration(root: HKEY, subkey: *const u16) -> Result<Registration, String> {
        let name = wide(NAME);
        // 只认单一路径。其他命令行或超出 Run 长度上限的值都不归本副本。
        let mut value = [0u16; 260];
        let mut size = std::mem::size_of_val(&value) as u32;
        let status = unsafe {
            RegGetValueW(
                root,
                subkey,
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                value.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match status {
            ERROR_FILE_NOT_FOUND => return Ok(Registration::Disabled),
            ERROR_MORE_DATA => return Ok(Registration::Elsewhere),
            ERROR_SUCCESS => {}
            _ => return Err(error(status)),
        }
        let Ok(command) = String::from_utf16(&value[..size as usize / 2]) else {
            return Ok(Registration::Elsewhere);
        };
        let command = command.strip_suffix('\0').unwrap_or(&command).trim_matches([' ', '\t']);
        if command.is_empty() { return Ok(Registration::Disabled); }
        let target = match command.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            Some(path) => path,
            None if !command.contains([' ', '\t']) => command,
            None => return Ok(Registration::Elsewhere),
        };
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let target = run_path(target);
        Ok(if exe.to_str().is_some_and(|path| run_path(path).eq_ignore_ascii_case(&target)) {
            Registration::Current
        } else {
            Registration::Elsewhere
        })
    }

    pub fn is_enabled() -> Result<bool, String> {
        Ok(matches!(registration(HKEY_CURRENT_USER, wide(KEY).as_ptr())?, Registration::Current))
    }

    pub fn points_elsewhere() -> Result<bool, String> {
        Ok(matches!(registration(HKEY_CURRENT_USER, wide(KEY).as_ptr())?, Registration::Elsewhere))
    }

    pub fn set_enabled(enabled: bool) -> Result<(), String> {
        let command = if enabled {
            Some(wide(&command_line(
                &std::env::current_exe().map_err(|e| e.to_string())?,
            )?))
        } else {
            None
        };
        let key = wide(KEY);
        let name = wide(NAME);
        let mut handle = std::ptr::null_mut();
        let status = unsafe {
            if enabled {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    0,
                    std::ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    std::ptr::null(),
                    &mut handle,
                    std::ptr::null_mut(),
                )
            } else {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    0,
                    KEY_SET_VALUE | KEY_QUERY_VALUE,
                    &mut handle,
                )
            }
        };
        if !enabled && status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS {
            return Err(error(status));
        }
        let result = if let Some(command) = command {
            Ok(unsafe {
                RegSetValueExW(
                    handle,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    command.as_ptr().cast(),
                    (command.len() * 2) as u32,
                )
            })
        } else {
            // 登录项可能已在界面打开后被其他副本改写，删除前重新确认实际目标。
            registration(handle, std::ptr::null()).map(|target| match target {
                Registration::Current => unsafe { RegDeleteValueW(handle, name.as_ptr()) },
                Registration::Disabled | Registration::Elsewhere => ERROR_SUCCESS,
            })
        };
        unsafe { RegCloseKey(handle); }
        let result = result?;
        if result == ERROR_SUCCESS || (!enabled && result == ERROR_FILE_NOT_FOUND) {
            Ok(())
        } else {
            Err(error(result))
        }
    }
}

#[cfg(target_os = "macos")]
mod native {
    use objc2::{msg_send, rc::Retained, runtime::{AnyClass, AnyObject}};
    use std::{fs, path::PathBuf};

    #[link(name = "ServiceManagement", kind = "framework")]
    unsafe extern "C" {}

    fn unavailable() -> String {
        netburrow_core::text!(
            "无法更改登录项。请将 NetBurrow.app 移入“应用程序”后重新打开，并检查系统设置中的登录项。",
            "Cannot update login items. Move NetBurrow.app to Applications, reopen it and check Login Items in System Settings."
        ).to_owned()
    }

    fn require_approval() -> String {
        netburrow_core::text!(
            "请在系统设置 → 通用 → 登录项中允许 NetBurrow，重新打开应用后生效。",
            "Allow NetBurrow in System Settings → General → Login Items, then reopen the app."
        ).to_owned()
    }

    // macOS 13 起由系统记录主应用，不依赖当前安装路径，也不驻留辅助进程。
    fn service() -> Result<Retained<AnyObject>, String> {
        let class = AnyClass::get(c"SMAppService").ok_or_else(unavailable)?;
        let service: Option<Retained<AnyObject>> = unsafe { msg_send![class, mainAppService] };
        service.ok_or_else(unavailable)
    }

    fn status(service: &AnyObject) -> isize {
        unsafe { msg_send![service, status] }
    }

    // Monterey 没有 SMAppService；使用用户自己的、一次性启动的登录项。
    // 按 bundle id 启动，移动 .app 不会把旧路径留在登录项中。
    const LEGACY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>com.stmluyuer.NetBurrow.login</string>
<key>RunAtLoad</key><true/>
<key>ProgramArguments</key><array>
<string>/usr/bin/open</string><string>-b</string><string>com.stmluyuer.NetBurrow</string>
</array></dict></plist>"#;

    fn legacy_path() -> Result<PathBuf, String> {
        let home = std::env::home_dir().ok_or_else(unavailable)?;
        Ok(home.join("Library/LaunchAgents/com.stmluyuer.NetBurrow.login.plist"))
    }

    fn has_legacy_item() -> Result<bool, String> {
        let path = legacy_path()?;
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Ok(info) if info.is_file() && info.len() == LEGACY.len() as u64
                && fs::read_to_string(path).is_ok_and(|text| text == LEGACY) => Ok(true),
            _ => Err(unavailable()),
        }
    }

    pub fn is_enabled() -> Result<bool, String> {
        if has_legacy_item()? { return Ok(true); }
        if !objc2::available!(macos = 13.0) { return Ok(false); }
        match status(&*service()?) {
            1 => Ok(true),
            2 => Err(require_approval()),
            _ => Ok(false),
        }
    }

    pub fn set_enabled(enabled: bool) -> Result<(), String> {
        if has_legacy_item()? {
            if enabled { return Ok(()); }
            fs::remove_file(legacy_path()?).map_err(|_| unavailable())?;
        }
        if !objc2::available!(macos = 13.0) {
            if enabled {
                use std::io::Write;
                let path = legacy_path()?;
                fs::create_dir_all(path.parent().ok_or_else(unavailable)?).map_err(|_| unavailable())?;
                let mut file = fs::File::create_new(&path).map_err(|_| unavailable())?;
                if file.write_all(LEGACY.as_bytes()).is_err() {
                    let _ = fs::remove_file(path);
                    return Err(unavailable());
                }
            }
            return Ok(());
        }
        let item = service()?;
        let before = status(&item);
        if before == 2 && enabled { return Err(require_approval()); }
        if (before == 1 && enabled) || (before == 0 && !enabled) { return Ok(()); }
        let ignore_error = std::ptr::null_mut::<*mut objc2_foundation::NSError>();
        let changed: bool = unsafe {
            if enabled { msg_send![&*item, registerAndReturnError: ignore_error] }
            else { msg_send![&*item, unregisterAndReturnError: ignore_error] }
        };
        let after = status(&item);
        if after == 2 { return Err(require_approval()); }
        if !changed || (after == 1) != enabled { return Err(unavailable()); }
        Ok(())
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub use native::{is_enabled, set_enabled};
#[cfg(windows)]
pub use native::points_elsewhere;
#[cfg(not(any(windows, target_os = "macos")))]
pub fn is_enabled() -> Result<bool, String> {
    Ok(false)
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_enabled(_: bool) -> Result<(), String> {
    Err(netburrow_core::text!("仅 Windows 支持登录时启动", "Launch at login requires Windows").into())
}
