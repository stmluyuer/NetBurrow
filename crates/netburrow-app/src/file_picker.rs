pub fn choose_game() -> Result<Option<String>, String> {
    let path = choose_file(
        "Isaac (isaac-ng.exe)\0isaac-ng.exe\0\0",
        netburrow_core::text!("选择 isaac-ng.exe", "Select isaac-ng.exe"),
    )?;
    if path.as_ref().is_some_and(|path| {
        !std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("isaac-ng.exe"))
    }) {
        return Err(netburrow_core::text!("请选择 isaac-ng.exe", "Select isaac-ng.exe").into());
    }
    Ok(path)
}

pub fn choose_lan_config() -> Result<Option<String>, String> {
    choose_file(
        "JSON (*.json)\0*.json\0\0",
        netburrow_core::text!("导入 LAN 服务器公开配置", "Import public LAN server configuration"),
    )
}

#[cfg(any(windows, target_os = "macos"))]
pub fn choose_trusted_config() -> Result<Option<String>, String> {
    choose_file(
        "NetBurrow (*.txt; *.json)\0*.txt;*.json\0\0",
        netburrow_core::text!("导入 steam-server.txt 或可信 JSON 配置", "Import steam-server.txt or trusted JSON configuration"),
    )
}

#[cfg(windows)]
fn choose_file(filter: &str, title: &str) -> Result<Option<String>, String> {
    use windows_sys::Win32::UI::{Controls::Dialogs::*, WindowsAndMessaging::GetForegroundWindow};
    let mut buffer = vec![0u16; 32768];
    let filter: Vec<u16> = filter.encode_utf16().collect();
    let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = unsafe { GetForegroundWindow() };
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrTitle = title.as_ptr();
    dialog.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER;
    if unsafe { GetOpenFileNameW(&mut dialog) } != 0 {
        let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        let path = String::from_utf16(&buffer[..end]).map_err(|_| netburrow_core::text!("无法读取所选文件路径", "Cannot read the selected file path"))?;
        Ok(Some(path))
    } else {
        let error = unsafe { CommDlgExtendedError() };
        if error == 0 {
            Ok(None)
        } else {
            Err(netburrow_core::text_format!("无法打开文件选择器：{error}", "Could not open file picker: {error}"))
        }
    }
}
#[cfg(target_os = "macos")]
fn choose_file(_: &str, prompt: &str) -> Result<Option<String>, String> {
    pick_mac_file(prompt)?
        .map(|path| path.into_os_string().into_string().map_err(|_| {
            netburrow_core::text!("无法读取所选路径", "Cannot read the selected path").to_owned()
        }))
        .transpose()
}

#[cfg(target_os = "macos")]
pub fn pick_mac_file(prompt: &str) -> Result<Option<std::path::PathBuf>, String> {
    open_panel(prompt, false)
}

#[cfg(target_os = "macos")]
pub fn pick_mac_folder(prompt: &str) -> Result<Option<std::path::PathBuf>, String> {
    open_panel(prompt, true)
}

#[cfg(target_os = "macos")]
fn open_panel(prompt: &str, folder: bool) -> Result<Option<std::path::PathBuf>, String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSModalResponseCancel, NSModalResponseOK, NSOpenPanel};
    use objc2_foundation::NSString;

    let unavailable = netburrow_core::text!("无法打开文件选择器", "Cannot open the file picker");
    let panel = NSOpenPanel::openPanel(MainThreadMarker::new().ok_or(unavailable)?);
    panel.setMessage(Some(&NSString::from_str(prompt)));
    panel.setCanChooseFiles(!folder);
    panel.setCanChooseDirectories(folder);
    // CrossOver.app 是可直接选中的软件包，不进入其 Contents 子目录。
    panel.setTreatsFilePackagesAsDirectories(false);
    panel.setAllowsMultipleSelection(false);
    let result = panel.runModal();
    if result == NSModalResponseCancel { return Ok(None); }
    if result != NSModalResponseOK { return Err(unavailable.into()); }
    panel.URL().and_then(|url| url.to_file_path()).map(Some).ok_or_else(|| {
        netburrow_core::text!("请选择本机可访问的路径", "Select a locally accessible path").into()
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
fn choose_file(_: &str, _: &str) -> Result<Option<String>, String> {
    Err(netburrow_core::text!("当前平台请直接输入文件路径", "Enter the file path manually on this platform").into())
}
