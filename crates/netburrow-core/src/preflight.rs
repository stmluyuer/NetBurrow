use crate::{Settings, lan::LanStartRequest};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckLevel {
    Passed,
    Info,
    Warning,
    Failed,
}

#[derive(Clone, Debug)]
pub struct Check {
    pub name: &'static str,
    pub level: CheckLevel,
    pub detail: String,
}

#[derive(Clone, Debug, Default)]
pub struct PreflightReport {
    pub checks: Vec<Check>,
}

impl PreflightReport {
    pub fn can_start(&self) -> bool {
        !self.checks.is_empty()
            && self
                .checks
                .iter()
                .all(|check| check.level != CheckLevel::Failed)
    }
    fn add(&mut self, name: &'static str, level: CheckLevel, detail: impl Into<String>) {
        self.checks.push(Check {
            name,
            level,
            detail: detail.into(),
        });
    }
}

pub fn steam_hook_lan_error() -> &'static str {
    #[cfg(target_os = "macos")]
    return crate::text!(
        "尚未确认原版游戏已退出。请关闭游戏；若已关闭仍有提示，请重开 NetBurrow。",
        "Steam game exit not confirmed. Quit the game. If it is already closed, restart NetBurrow."
    );
    #[cfg(not(target_os = "macos"))]
    crate::text!(
        "游戏已被原版联机接入，请先关闭游戏",
        "The running game was attached in Steam mode. Close the game first."
    )
}

pub fn preflight_lan(request: &LanStartRequest, steam_hook_still_present: bool) -> PreflightReport {
    let mut report = PreflightReport::default();
    report.add(
        crate::text!("服务器配置", "Server configuration"),
        CheckLevel::Passed,
        crate::text!("已读取服务器证书；服务器身份在连接时确认。", "The server certificate was read. Server identity is checked when connecting."),
    );
    if request.is_direct() {
        report.add(
            crate::text!("游戏房主端口", "Game host port"),
            CheckLevel::Info,
            crate::text_format!("将转发到本机游戏端口 {}。可以先在游戏内开房。", "Traffic will be forwarded to local game port {}. You can open the game room first.", request.preferred_port()),
        );
    } else {
        report.add(
            crate::text!("本地代理监听", "Local proxy listener"),
            CheckLevel::Info,
            crate::text_format!("首选端口 {}；启用时绑定本地端口。", "Preferred port {}. The local port is bound when enabling.", request.preferred_port()),
        );
        report.add(
            crate::text!("游戏端口占用观察", "Game port observation"),
            CheckLevel::Info,
            crate::text!("取得房主身份后观察游戏端口。", "The game port is observed after acquiring the host role."),
        );
    }
    if steam_hook_still_present || crate::Client::steam_hooked_game_running() {
        report.add(crate::text!("游戏进程", "Game process"), CheckLevel::Failed, steam_hook_lan_error());
    }
    report
}

fn component_directory() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    { crate::windows_runtime::directory().ok() }
    #[cfg(not(windows))]
    {
        let exe = std::env::current_exe().ok()?;
        #[cfg(target_os = "macos")]
        { Some(crate::mac_bridge::directory(exe.parent()?)) }
        #[cfg(not(target_os = "macos"))]
        { Some(exe.parent()?.to_owned()) }
    }
}

/// Runs on the caller's background worker. Does not launch the game or inject a DLL.
pub fn preflight(settings: &Settings) -> PreflightReport {
    let directory = component_directory();
    let mut report = local_checks(settings, directory.as_deref());
    if !report.can_start() {
        return report;
    }
    match crate::client::probe_relay(settings) {
        Ok(()) => report.add(
            crate::text!("服务器", "Server"),
            CheckLevel::Passed,
            match settings.transport {
                crate::Transport::Tcp => crate::text!("已通过 TCP 入组并收到成员状态。", "Joined via TCP and received member status."),
                crate::Transport::Udp => crate::text!("已通过 TCP 入组并收到成员状态。UDP 在正式连接后确认。", "Joined via TCP and received member status. UDP is checked after connecting."),
            },
        ),
        Err(error) => report.add(crate::text!("服务器", "Server"), CheckLevel::Failed, error),
    }
    report
}

#[cfg(any(windows, target_os = "macos"))]
pub fn preflight_request(request: &crate::StartRequest, cancel: &crate::Cancellation) -> PreflightReport {
    use crate::{Room, text as tr};
    let mut report = PreflightReport::default();
    if cancel.is_cancelled() { return report; }
    let local = matches!(&request.room, Room::Local { .. });
    let directory = component_directory();
    report = check_environment(&request.settings, directory.as_deref(), local);
    if cancel.is_cancelled() { return PreflightReport::default(); }
    if !report.can_start() { return report; }
    let validate = || -> Result<(), String> {
        match &request.room {
            Room::Local { interface, invite } => {
                if !crate::local_eligible(interface) {
                    return Err(tr!("请选择物理局域网或 VPN 的私网地址，不能使用公网地址。", "Choose a private address on a physical LAN or VPN, not a public address.").into());
                }
                if let Some(invite) = invite {
                    invite.validate()?;
                    if interface.ip.is_ipv4() != invite.endpoint.is_ipv4() {
                        return Err(tr!("请选择与邀请同为 IPv4 或同为 IPv6 的网卡地址。", "Select an adapter address in the same IP family as the invitation.").into());
                    }
                    if !interface.permits_local(invite.endpoint) {
                        return Err(tr!("邀请入口不在所选局域网范围内，请核对双方网卡与路由。",
                            "The invitation is outside this local network. Check both adapters and routes.").into());
                    }
                }
                if !crate::interfaces()?.contains(interface) {
                    return Err(tr!("所选网卡已变化，请刷新并重新选择。", "The selected adapter changed. Refresh and select it again.").into());
                }
            }
            Room::Trusted { server, .. } => {
                server.validate()?;
                if server.address != request.settings.server {
                    return Err(tr!("可信入口已变化，请重新检查。", "Trusted entry changed. Run the check again.").into());
                }
            }
            Room::Legacy => {}
        }
        Ok(())
    };
    if let Err(error) = validate() {
        report.add(tr!("房间入口", "Room entry"), CheckLevel::Failed, error);
        return report;
    }
    // 仅局域网连检查阶段都不能创建 Relay 临时成员。真正的监听、互证在正式启动时完成。
    if local {
        report.add(tr!("本地网卡", "Local adapter"), CheckLevel::Passed,
            tr!("已找到所选网卡。未探测公网，尚未创建或加入本地房间。", "Selected adapter found. No public probe. A local room has not been created or joined yet."));
    } else if !cancel.is_cancelled() {
        let result = crate::client::probe_request(request, cancel);
        if cancel.is_cancelled() { return PreflightReport::default(); }
        match result {
            Ok(()) => {
                let detail = if matches!(&request.room, Room::Trusted { .. }) {
                    tr!("已核对服务身份、能力和组授权。正式连接时会再次确认。", "Server identity, capabilities and group access checked. Access will be confirmed again when joining.")
                } else {
                    tr!("旧入口已通过 TCP 入组检查。UDP 偏好仅在正式连接时使用。", "Legacy TCP join check passed. UDP preference applies after connecting.")
                };
                report.add(tr!("服务器", "Server"), CheckLevel::Passed, detail);
            }
            Err(error) => report.add(tr!("服务器", "Server"), CheckLevel::Failed, error),
        }
    }
    report
}

fn local_checks(settings: &Settings, directory: Option<&Path>) -> PreflightReport {
    check_environment(settings, directory, false)
}

fn check_environment(settings: &Settings, directory: Option<&Path>, local: bool) -> PreflightReport {
    let mut report = PreflightReport::default();
    match if local { settings.validate_local() } else { settings.validate() } {
        Ok(()) => report.add(
            crate::text!("连接与游戏", "Connection and game"),
            CheckLevel::Passed,
            if local {
                crate::text!("显示名有效，游戏为 32 位程序。", "Display name is valid. Game executable is 32-bit.")
            } else {
                crate::text!("地址与组码格式有效，游戏为 32 位程序。", "Address and group code are valid. Game executable is 32-bit.")
            },
        ),
        Err(error) => report.add(crate::text!("连接与游戏", "Connection and game"), CheckLevel::Failed, error),
    }
    #[cfg(target_os = "macos")]
    match crate::mac_bridge::game_path(settings) {
        Ok(_) => report.add("CrossOver", CheckLevel::Passed, crate::text!(
            "已确认游戏环境与安装路径。启用后将检测游戏，尚未接入。",
            "Environment and game paths verified. Game detection starts when enabled; not attached yet."
        )),
        Err(error) => report.add("CrossOver", CheckLevel::Failed, error),
    }
    #[cfg(windows)]
    let components = crate::windows_runtime::checks(directory);
    #[cfg(not(windows))]
    let components = ["netburrow-injector.exe", "netburrow_hook.dll",
        #[cfg(target_os = "macos")] "netburrow-bridge.exe"].into_iter().map(|name| {
        let result = directory
            .ok_or_else(|| crate::text!("无法确定程序目录", "Cannot locate the application folder").to_owned())
            .and_then(|directory| {
                crate::process::validate_x86_image(&directory.join(name)).map_err(|_| {
                    crate::text_format!("{name} 缺失、不可读或非 32 位，请完整解压程序包。", "{name} is missing, unreadable, or not 32-bit. Extract the complete package again.")
                })
            });
        (name, result)
    });
    for (name, result) in components {
        match result {
            Ok(()) => report.add(name, CheckLevel::Passed, crate::text!("文件与架构正常。", "File and architecture are valid.")),
            Err(error) => report.add(name, CheckLevel::Failed, error),
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(folder) = directory && !crate::mac_bridge::verify_bundle(folder) {
        report.add("NetBurrow.app", CheckLevel::Failed, crate::text!(
            "游戏组件缺失或版本不一致，请重新解压完整的 Mac 应用。",
            "Missing or mismatched game components. Extract the complete Mac app again."
        ));
    }
    #[cfg(target_os = "macos")]
    let (level, detail) = (CheckLevel::Info, crate::text!(
        "请在 Steam 确认游戏版本。", "Check the installed version in Steam."
    ));
    #[cfg(not(target_os = "macos"))]
    let (level, detail) = match file_version(Path::new(settings.game_path.trim())) {
        Ok(Some(version)) => (CheckLevel::Info, crate::text_format!("文件版本：{version}。", "File version: {version}.")),
        Ok(None) => (
            CheckLevel::Info,
            crate::text!("无可读的文件版本信息，不影响连接。", "No readable file version. This does not block connecting.").into(),
        ),
        Err(error) => (
            CheckLevel::Warning,
            crate::text_format!("无法读取文件版本：{error}。不影响连接。", "Cannot read file version: {error}. This does not block connecting."),
        ),
    };
    report.add(
        crate::text!("文件版本", "File version"),
        level,
        crate::text_format!("{detail} 仅支持忏悔+；文件版本不代表兼容性。", "{detail} Repentance+ only. File version does not establish compatibility."),
    );
    report
}

#[cfg(windows)]
fn file_version(path: &Path) -> Result<Option<String>, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        ERROR_RESOURCE_DATA_NOT_FOUND, ERROR_RESOURCE_LANG_NOT_FOUND,
        ERROR_RESOURCE_NAME_NOT_FOUND, ERROR_RESOURCE_TYPE_NOT_FOUND, GetLastError,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let size = GetFileVersionInfoSizeW(path.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            let error = GetLastError();
            return match error {
                ERROR_RESOURCE_DATA_NOT_FOUND
                | ERROR_RESOURCE_TYPE_NOT_FOUND
                | ERROR_RESOURCE_NAME_NOT_FOUND
                | ERROR_RESOURCE_LANG_NOT_FOUND => Ok(None),
                _ => Err(crate::text_format!("查询失败（Windows 错误 {error}）", "Query failed (Windows error {error})")),
            };
        }
        if size > 1024 * 1024 {
            return Err(crate::text!("版本信息超过大小限制", "Version information exceeds the size limit").into());
        }
        let mut bytes = vec![0u8; size as usize];
        if GetFileVersionInfoW(path.as_ptr(), 0, size, bytes.as_mut_ptr().cast()) == 0 {
            return Err(crate::text_format!("读取失败（Windows 错误 {}）", "Read failed (Windows error {})", GetLastError()));
        }
        let mut value = std::ptr::null_mut();
        let mut length = 0;
        if VerQueryValueW(
            bytes.as_ptr().cast(),
            [b'\\' as u16, 0].as_ptr(),
            &mut value,
            &mut length,
        ) == 0
        {
            return Err(crate::text!("缺少固定版本信息", "Fixed version information is missing").into());
        }
        if value.is_null() || length < std::mem::size_of::<VS_FIXEDFILEINFO>() as u32 {
            return Err(crate::text!("固定版本信息不完整", "Fixed version information is incomplete").into());
        }
        let info = value.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        if info.dwSignature != 0xfeef04bd {
            return Err(crate::text!("固定版本信息签名无效", "Fixed version information has an invalid signature").into());
        }
        Ok(Some(format!(
            "{}.{}.{}.{}",
            info.dwFileVersionMS >> 16,
            info.dwFileVersionMS & 0xffff,
            info.dwFileVersionLS >> 16,
            info.dwFileVersionLS & 0xffff
        )))
    }
}
#[cfg(not(any(windows, target_os = "macos")))]
fn file_version(_: &Path) -> Result<Option<String>, String> {
    Err(crate::text!("当前平台不支持读取 Windows 文件版本", "Reading Windows file versions is not supported on this platform").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_settings_and_missing_binaries_block_start() {
        let report = local_checks(&Settings::default(), None);
        assert!(!report.can_start());
        assert_eq!(
            report
                .checks
                .iter()
                .filter(|check| check.level == CheckLevel::Failed)
                .count(),
            if cfg!(target_os="macos") { 5 } else { 3 }
        );
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name == crate::text!("文件版本", "File version")
                    && matches!(check.level, CheckLevel::Info | CheckLevel::Warning))
        );
        let mut report = PreflightReport::default();
        assert!(!report.can_start());
        report.add("version", CheckLevel::Warning, "unverified");
        assert!(report.can_start());
        report.add("version", CheckLevel::Info, "unverified");
        assert!(report.can_start());
    }

}
