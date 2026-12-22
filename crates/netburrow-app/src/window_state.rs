use netburrow_core::WindowPlacement;

fn valid(placement: &WindowPlacement) -> bool {
    let [left, top, right, bottom] = placement.normal;
    let width = i64::from(right) - i64::from(left);
    let height = i64::from(bottom) - i64::from(top);
    (100..=32_000).contains(&width) && (100..=32_000).contains(&height)
}

#[cfg(windows)]
mod native {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{HWND, POINT, RECT},
        System::Threading::GetCurrentProcessId,
        UI::WindowsAndMessaging::{
            FindWindowW, GetWindowPlacement, GetWindowThreadProcessId, SW_MINIMIZE,
            SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNORMAL,
            SetWindowPlacement, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
        },
    };

    fn window() -> Option<HWND> {
        let title: Vec<u16> = super::super::WINDOW_TITLE
            .encode_utf16()
            .chain(Some(0))
            .collect();
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            let mut pid = 0;
            if hwnd.is_null() {
                return None;
            }
            GetWindowThreadProcessId(hwnd, &mut pid);
            (pid == GetCurrentProcessId()).then_some(hwnd)
        }
    }

    pub fn capture() -> Option<WindowPlacement> {
        capture_from(window()?)
    }

    fn capture_from(hwnd: HWND) -> Option<WindowPlacement> {
        let mut placement: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        if unsafe { GetWindowPlacement(hwnd, &mut placement) } == 0 {
            return None;
        }
        let rect = placement.rcNormalPosition;
        let minimized = [SW_SHOWMINIMIZED, SW_SHOWMINNOACTIVE, SW_MINIMIZE]
            .contains(&(placement.showCmd as i32));
        let saved = WindowPlacement {
            normal: [rect.left, rect.top, rect.right, rect.bottom],
            maximized: placement.showCmd == SW_SHOWMAXIMIZED as u32
                || (minimized && placement.flags & WPF_RESTORETOMAXIMIZED != 0),
        };
        valid(&saved).then_some(saved)
    }

    pub fn restore(saved: &WindowPlacement) -> Result<(), String> {
        if !valid(saved) {
            return Err(netburrow_core::text!("窗口尺寸无效，已恢复默认值", "Invalid window size. Defaults restored.").into());
        }
        let hwnd = window().ok_or(netburrow_core::text!("无法读取窗口，已使用默认位置", "Cannot read window position. Using the default."))?;
        let placement = native_placement(saved);
        // Keep workspace coordinates end-to-end. Windows relocates a saved window
        // that is off-screen after a resolution or monitor configuration change.
        if unsafe { SetWindowPlacement(hwnd, &placement) } == 0 {
            return Err(netburrow_core::text_format!("无法恢复窗口位置：{}", "Could not restore window position: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    fn native_placement(saved: &WindowPlacement) -> WINDOWPLACEMENT {
        let [left, top, right, bottom] = saved.normal;
        WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            flags: 0,
            showCmd: if saved.maximized {
                SW_SHOWMAXIMIZED
            } else {
                SW_SHOWNORMAL
            } as u32,
            ptMinPosition: POINT { x: -1, y: -1 },
            ptMaxPosition: POINT { x: -1, y: -1 },
            rcNormalPosition: RECT {
                left,
                top,
                right,
                bottom,
            },
        }
    }

}

#[cfg(target_os = "macos")]
pub(crate) fn main_window(mtm: objc2::MainThreadMarker) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    // 打开文件对话框时 keyWindow 可能是面板，Dock 最小化后 mainWindow 也可能为空。
    objc2_app_kit::NSApplication::sharedApplication(mtm)
        .windows().iter().find(|window| window.title().to_string() == crate::WINDOW_TITLE)
}

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    // AppKit 全程采用逻辑点和左下角原点，不把 Retina 像素混进保存的位置。
    pub fn capture() -> Option<WindowPlacement> {
        let window = main_window(MainThreadMarker::new()?)?;
        let frame = window.frame();
        let saved = WindowPlacement {
            normal: [
                frame.origin.x.round() as i32, frame.origin.y.round() as i32,
                (frame.origin.x + frame.size.width).round() as i32,
                (frame.origin.y + frame.size.height).round() as i32,
            ],
            maximized: window.isZoomed(),
        };
        valid(&saved).then_some(saved)
    }

    pub fn restore(saved: &WindowPlacement) -> Result<(), String> {
        if !valid(saved) {
            return Err(netburrow_core::text!("窗口尺寸无效，已恢复默认值", "Invalid window size. Defaults restored.").into());
        }
        let error = netburrow_core::text!("无法恢复窗口，已使用默认位置", "Cannot restore window. Using the default position.");
        let mtm = MainThreadMarker::new().ok_or(error)?;
        let window = main_window(mtm).ok_or(error)?;
        let [x, y, right, top] = saved.normal;
        let (x, y) = (x as f64, y as f64);
        let (width, height) = (right as f64 - x, top as f64 - y);
        let (cx, cy) = (x + width / 2., y + height / 2.);
        let screen = NSScreen::screens(mtm).iter().find(|screen| {
            let rect = screen.frame();
            (rect.origin.x..rect.origin.x + rect.size.width).contains(&cx)
                && (rect.origin.y..rect.origin.y + rect.size.height).contains(&cy)
        }).or_else(|| NSScreen::mainScreen(mtm)).ok_or(error)?;
        let rect = screen.visibleFrame();
        let size = NSSize::new(width.max(520.).min(rect.size.width), height.max(620.).min(rect.size.height));
        let origin = NSPoint::new(
            x.clamp(rect.origin.x, rect.origin.x + (rect.size.width - size.width)),
            y.clamp(rect.origin.y, rect.origin.y + (rect.size.height - size.height)),
        );
        window.setFrame_display(NSRect::new(origin, size), true);
        if saved.maximized && !window.isZoomed() { window.zoom(None); }
        Ok(())
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub use native::{capture, restore};

#[cfg(not(any(windows, target_os = "macos")))]
pub fn capture() -> Option<WindowPlacement> {
    None
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn restore(_: &WindowPlacement) -> Result<(), String> {
    Ok(())
}
