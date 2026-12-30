mod client;
pub mod pairs;
#[cfg(any(windows, target_os = "macos"))]
mod mesh;
#[cfg(any(windows, target_os = "macos"))]
mod online;
#[cfg(any(windows, target_os = "macos"))]
mod direct;
#[cfg(any(windows, target_os = "macos"))]
mod local_room;
#[cfg(any(windows, target_os = "macos"))]
pub mod p2p_settings;
#[cfg(any(windows, target_os = "macos"))]
pub use p2p_settings::{TrustedServer, LocalInvitation};
#[cfg(any(windows, target_os = "macos"))]
pub use direct::{Interface, interfaces, local_eligible};
#[cfg(any(windows, target_os = "macos"))]
pub use client::{StartRequest, Room, Cancellation};
#[cfg(any(windows, target_os = "macos"))]
pub use preflight::preflight_request;
pub use client::{MemberRoute, RouteKind};
mod incident;
pub use incident::*;
mod io_sample;
pub(crate) use io_sample::IoSample;
mod transfer_metrics;
pub use transfer_metrics::{PacketCount, TransferMetrics};
pub mod i18n;
#[cfg(any(windows, target_os = "macos"))]
mod network_history;
mod session_trends;
pub use session_trends::{Finding, MemberBrief, MemberPoint, SessionBrief, SessionTrends, TrendPoint};

/// 打包入口同时标记源码基线和本次构建。同一提交的未提交改动不能只靠版本号辨别。
pub const BUILD_ID: &str = match option_env!("NETBURROW_BUILD_ID") {
    Some(id) => id,
    None => "dev",
};
mod path_diagnostics;
pub use path_diagnostics::{PathDiagnostics, PathPeer, SequenceReport};
#[cfg(any(windows, target_os = "macos"))]
mod client_io;
#[cfg(any(target_os = "macos", test))]
pub mod crossover;
#[cfg(target_os = "macos")]
mod mac_bridge;
pub mod diagnostics;
mod diagnostics_report;
pub mod process;
#[cfg(windows)]
pub mod windows_runtime;
mod settings;
mod preflight;
mod quality;
pub mod lan;
pub mod lan_settings;

pub use client::{Client, PeerInfo, Phase, Snapshot};
pub use diagnostics_report::{export_freeze_report, export_lan_freeze_report, export_lan_report, export_report};
#[cfg(target_os = "macos")]
pub use diagnostics_report::redact_mac_log;
pub use preflight::{preflight, preflight_lan, steam_hook_lan_error, Check, CheckLevel, PreflightReport};
pub use lan_settings::{ConnectionMode, LanInvite, LanServerConfig, LanSettings, load_lan_settings, save_lan_settings};
pub use quality::{connection_quality, Quality};
pub use netburrow_protocol::MemberStatus;
pub use settings::{
    Settings, Theme, Transport, WindowPlacement, RecentConnection, autodetect_game, config_directory, load_settings, new_group,
    save_minimize_on_close, save_notifications_enabled, save_window_placement, save_settings,
    save_start_minimized, save_recent_connections, save_game_settings, save_auto_check_updates,
    save_crash_capture, save_language, save_theme,
};

#[cfg(windows)]
pub struct SingleInstance {
    _guard: process::Handle,
    activate: process::Handle,
}

#[cfg(windows)]
impl SingleInstance {
    pub fn acquire() -> Result<Option<Self>, String> {
        Self::open(false)
    }

    /// 交接通道验证后才续持已有对象。互斥量依靠句柄的存活判重，
    /// 新进程必须在原进程退出前接手，不能在重启时误唤回即将退出的窗口。
    pub fn continue_update() -> Result<Self, String> {
        Self::open(true)?.ok_or_else(|| crate::text!(
            "无法接管正在更新的客户端。", "Cannot take over the updating client."
        ).to_owned())
    }

    fn open(handoff: bool) -> Result<Option<Self>, String> {
        use windows_sys::Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
            System::Threading::{CreateEventW, CreateMutexW, SetEvent},
            UI::WindowsAndMessaging::{
                AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId,
            },
        };
        let event_name = process::wide("Local\\NetBurrow.Desktop.Activate.1");
        let activate = process::Handle::new(unsafe {
            CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr())
        })
        .map_err(|e| crate::text_format!("无法初始化窗口唤回：{e}", "Cannot initialize window activation: {e}"))?;
        let name = process::wide("Local\\NetBurrow.Desktop.1");
        let raw = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let handle = process::Handle::new(raw).map_err(|e| e.to_string())?;
        if handoff && !already_exists { return Ok(None); }
        if already_exists && !handoff {
            let mut pid = 0;
            unsafe {
                for title in ["NetBurrow", "NetBurrow · CrossOver"] {
                    let window = FindWindowW(std::ptr::null(), process::wide(title).as_ptr());
                    if !window.is_null() {
                        GetWindowThreadProcessId(window, &mut pid);
                        if pid != 0 {
                            AllowSetForegroundWindow(pid);
                            break;
                        }
                    }
                }
                if SetEvent(activate.0) == 0 {
                    return Err(crate::text_format!("无法显示现有窗口：{}", "Cannot show the existing window: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            if pid != 0 && let Ok(active) = process::desktop_image(pid)
                && let Ok(ours) = std::env::current_exe()
                && !process::same_path(&active, &ours)
            {
                return Err(crate::text!(
                    "另一位置的 NetBurrow 正在运行。请先从托盘退出，再打开这份程序。",
                    "NetBurrow is running from another folder. Exit it from the tray before opening this copy."
                ).into());
            }
            return Ok(None);
        }
        Ok(Some(Self {
            _guard: handle,
            activate,
        }))
    }

    pub fn activation_requested(&self) -> bool {
        unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(self.activate.0, 0)
                == windows_sys::Win32::Foundation::WAIT_OBJECT_0
        }
    }
}


#[cfg(target_os = "macos")]
mod mac_instance;
#[cfg(target_os = "macos")]
pub use mac_instance::SingleInstance;

#[cfg(not(any(windows, target_os = "macos")))]
pub struct SingleInstance;
#[cfg(not(any(windows, target_os = "macos")))]
impl SingleInstance {
    pub fn acquire() -> Result<Option<Self>, String> {
        Err(crate::text!("此客户端仅支持 Windows", "This client requires Windows").into())
    }
    pub fn activation_requested(&self) -> bool {
        false
    }
}
