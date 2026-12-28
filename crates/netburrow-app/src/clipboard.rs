//! Native text access for the group and invitation paste buttons.

#[cfg(windows)]
pub fn read_text() -> Result<String, String> {
    use std::slice;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    // Clipboard ownership is transient. A short single attempt gives the user a useful
    // error instead of blocking the UI thread when another program owns it.
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return Err(netburrow_core::text!("剪贴板没有文字", "No text in clipboard").to_owned());
        }
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err(netburrow_core::text!("无法读取剪贴板，请稍后重试", "Cannot read clipboard. Try again.").to_owned());
        }

        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            let _ = CloseClipboard();
            return Err(netburrow_core::text!("剪贴板文字不可用", "Clipboard text unavailable").to_owned());
        }
        let pointer = GlobalLock(handle);
        if pointer.is_null() {
            let _ = CloseClipboard();
            return Err(netburrow_core::text!("无法读取剪贴板文字", "Cannot read clipboard text").to_owned());
        }

        // 只读受系统分配长度保护的部分。超过所有支持格式的上限时不能截成另一个邀请码。
        let capacity = (GlobalSize(handle) / 2).min(64 * 1024 + 1);
        let words = pointer.cast::<u16>();
        let mut length = 0usize;
        while length < capacity && *words.add(length) != 0 {
            length += 1;
        }
        if length == capacity {
            let _ = GlobalUnlock(handle);
            let _ = CloseClipboard();
            return Err(netburrow_core::text!("剪贴板内容过长或不完整，请重新复制。", "Clipboard text is too long or incomplete. Copy it again.").into());
        }
        let text = String::from_utf16_lossy(slice::from_raw_parts(words, length));
        let _ = GlobalUnlock(handle);
        let _ = CloseClipboard();
        Ok(text.trim().to_owned())
    }
}

#[cfg(target_os = "macos")]
pub fn read_text() -> Result<String, String> {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    // AppKit 中的常量，生命周期覆盖整个进程。
    NSPasteboard::generalPasteboard().stringForType(unsafe { NSPasteboardTypeString })
        .map(|value| value.to_string().trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| netburrow_core::text!("剪贴板没有可用文字", "No accessible text in the clipboard").into())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn read_text() -> Result<String, String> {
    Err(netburrow_core::text!("当前平台不支持剪贴板", "Clipboard is unavailable on this platform").to_owned())
}
