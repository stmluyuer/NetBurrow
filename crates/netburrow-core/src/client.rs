use crate::{Settings, lan_settings::ConnectionMode};
use std::{
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

#[path = "diagnostics/client_log.rs"]
pub(crate) mod client_log;
pub(crate) use client_log::peer_diagnostic_lines;

#[cfg(any(windows, target_os = "macos"))]
mod request;
#[cfg(any(windows, target_os = "macos"))]
pub use request::{StartRequest, Room, Cancellation};
#[cfg(any(windows, target_os = "macos"))]
pub(crate) use request::probe_request;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteKind {
    Legacy, Compatible, Relay, Lan, VirtualLan, Internet, Direct, Checking, Missing,
}

impl RouteKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Legacy => crate::text!("原中继 · 未加密", "Legacy relay · unencrypted"),
            Self::Compatible => crate::text!("兼容中继 · 旧段未加密", "Compatible relay · legacy leg unencrypted"),
            Self::Relay => crate::text!("安全中继", "TLS relay"),
            Self::Lan => crate::text!("局域网直连", "LAN direct"),
            Self::VirtualLan => crate::text!("经虚拟网卡直连", "Virtual adapter direct"),
            Self::Internet => crate::text!("公网直连", "Internet direct"),
            Self::Direct => crate::text!("直连", "Direct"),
            Self::Checking => crate::text!("正在尝试直连", "Checking direct path"),
            Self::Missing => crate::text!("暂无可用路径", "No path available"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MemberRoute {
    pub client_id: u64,
    /// 可用的候选类型。实际游戏收发方向以 PairSnapshot 为准。
    pub kind: RouteKind,
    pub allowed: bool,
    pub ready: bool,
    pub note: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Stopped,
    Connecting,
    WaitingForGame,
    Attaching,
    Ready,
    RestartRequired,
    Failed,
}

#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub client_id: u64,
    pub game_epoch: u64,
    pub steam_id: u64,
    pub ready: bool,
    pub is_self: bool,
    pub status: Option<netburrow_protocol::MemberStatus>,
    pub status_updated: Option<std::time::Instant>,
}

impl PeerInfo {
    pub fn status_is_stale(&self) -> bool {
        self.status_updated
            .is_none_or(|updated| updated.elapsed() > std::time::Duration::from_secs(10))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub mode: ConnectionMode,
    pub batch: u64,
    pub trusted: bool,
    pub local_only: bool,
    pub smart: bool,
    pub policy_revision: u64,
    pub room_notice: Option<String>,
    #[cfg(any(windows, target_os = "macos"))]
    pub local_invite: Option<crate::LocalInvitation>,
    pub routes: Vec<MemberRoute>,
    pub pairs: Vec<crate::pairs::PairSnapshot>,
    pub relay_recovering: bool,
    /// 只在当前会话收到恢复邀请后确认；未收到不代表服务器不支持。
    pub relay_recovery_negotiated: bool,
    pub fast_resume_negotiated: bool,
    pub recovery: crate::RecoveryTimeline,
    pub metrics: crate::TransferMetrics,
    pub incidents: Arc<crate::IncidentHistory>,
    pub ipc_recovering: bool,
    pub relay_recoveries: u64,
    pub ipc_recoveries: u64,
    pub path_diagnostics: crate::PathDiagnostics,
    pub trends: Arc<crate::SessionTrends>,
    pub phase: Phase,
    pub detail: String,
    pub peers: Vec<PeerInfo>,
    pub sent: u64,
    pub received: u64,
    pub udp_sent: u64,
    pub udp_received: u64,
    pub ping_ms: Option<u64>,
    pub rtt_samples: std::collections::VecDeque<u64>,
    pub last_pong_at: Option<std::time::Instant>,
    pub last_disconnect_at: Option<std::time::Instant>,
    pub disconnects: u64,
    pub heartbeat_timeouts: u64,
    pub hook_health: Option<netburrow_protocol::HookHealth>,
    pub hook_health_at: Option<std::time::Instant>,
    pub ipc_slow: bool,
    pub process_unknown: bool,
    pub peer_faults: u64,
    pub logs: Vec<String>,
}

impl Snapshot {
    fn clear_hook_health(&mut self) {
        self.hook_health = None;
        self.hook_health_at = None;
    }

    fn clear_game(&mut self) {
        self.clear_hook_health();
        self.ipc_recovering = false;
        self.ipc_slow = false;
        self.process_unknown = false;
        self.peer_faults = 0;
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn clear_latency(&mut self) {
        self.ping_ms = None;
        self.rtt_samples.clear();
        self.last_pong_at = None;
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn begin_relay_recovery(&mut self, reason: crate::RecoveryReason, now: std::time::Instant) {
        // 先固定最近的往返、路径和队列峰值，再清空只能用于当前连接的读数。
        let new_event = !self.recovery.awaiting_pong();
        self.start_recovery(reason, now);
        if new_event {
            self.disconnects += 1;
            self.last_disconnect_at = Some(now);
        }
        self.relay_recovering = true;
        self.clear_latency();
        self.path_diagnostics.peers.clear();
        self.path_diagnostics.omitted = 0;
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn clear_relay(&mut self) {
        self.clear_latency();
        self.peers.clear();
        self.routes.clear();
        self.pairs.clear();
        self.room_notice = None;
        #[cfg(any(windows, target_os = "macos"))]
        { self.local_invite = None; }
        self.path_diagnostics = Default::default();
        self.relay_recovering = false;
        self.relay_recovery_negotiated = false;
        self.fast_resume_negotiated = false;
    }
}

type Shared = Arc<Mutex<Snapshot>>;

pub(crate) fn probe_relay(settings: &Settings) -> Result<(), String> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| crate::text!("无法启动连接自检。请检查系统资源并重试。", "Cannot start connection checks. Check available system resources and retry.").to_owned())?;
        runtime.block_on(runtime::probe(settings))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = settings;
        Err(crate::text!("此平台不支持桌面连接自检。", "Desktop connection checks are not supported on this platform.").into())
    }
}
fn change(shared: &Shared, update: impl FnOnce(&mut Snapshot)) {
    let started = std::time::Instant::now();
    let mut snapshot = shared.lock().unwrap_or_else(|p| p.into_inner());
    snapshot.metrics.lock_wait(started);
    update(&mut snapshot);
}
fn status(shared: &Shared, phase: Phase, detail: impl Into<String>) {
    let detail = detail.into();
    let mut changed = false;
    change(shared, |s| {
        if s.phase != phase || s.detail != detail {
            changed = true;
            s.logs.push(detail.clone());
            if s.logs.len() > 64 {
                s.logs.remove(0);
            }
            s.phase = phase;
            s.detail.clone_from(&detail);
        }
        if matches!(phase, Phase::WaitingForGame | Phase::RestartRequired) {
            s.clear_game();
        }
    });
    if changed { client_log::state(phase, &detail); }
}

pub struct Client {
    stop: tokio::sync::watch::Sender<bool>,
    #[cfg(any(windows, target_os = "macos"))]
    policy: tokio::sync::watch::Sender<crate::mesh::Policy>,
    #[cfg(any(windows, target_os = "macos"))]
    renew: tokio::sync::mpsc::Sender<()>,
    state: Shared,
    worker: Option<JoinHandle<()>>,
}

impl Client {
    pub fn steam_hooked_game_running() -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        { runtime::steam_hooked_game_running() }
        #[cfg(not(any(windows, target_os = "macos")))]
        { false }
    }

    pub fn start(settings: Settings) -> Result<Self, String> {
        Self::start_inner(settings, #[cfg(any(windows, target_os = "macos"))] None)
    }

    fn start_inner(settings: Settings, #[cfg(any(windows, target_os = "macos"))] request: Option<StartRequest>) -> Result<Self, String> {
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(request) = &request { request.validate()?; } else { settings.validate()?; }
        #[cfg(not(any(windows, target_os = "macos")))]
        settings.validate()?;
        client_log::record(
            "INFO",
            "enable",
            &format!(
                "transport={:?} allow_late_hook={}",
                settings.transport, settings.allow_late_hook
            ),
        );
        #[cfg(not(any(windows, target_os = "macos")))]
        return Err(crate::text!("此平台不支持 NetBurrow 桌面客户端。", "NetBurrow Desktop is not supported on this platform.").into());
        #[cfg(any(windows, target_os = "macos"))]
        {
            #[cfg(windows)]
            let directory = crate::windows_runtime::directory()?;
            #[cfg(target_os = "macos")]
            let directory = std::env::current_exe()
                .map_err(|_| crate::text!("无法定位程序目录，请重新解压完整应用。", "Cannot locate the application folder. Extract the full package again."))?
                .parent()
                .ok_or(crate::text!("程序目录不可用", "Application folder is unavailable"))?
                .to_owned();
            #[cfg(target_os = "macos")]
            let directory = crate::mac_bridge::directory(&directory);
            #[cfg(target_os = "macos")]
            if !directory.join("netburrow-bridge.exe").is_file() {
                return Err(crate::text!("缺少 CrossOver 检测组件，请重新解压完整 Mac 应用。", "Missing CrossOver observer. Extract the complete Mac app again.").into());
            }
            #[cfg(target_os = "macos")]
            if !directory.join("netburrow-injector.exe").is_file()
                || !directory.join("netburrow_hook.dll").is_file()
            {
                return Err(crate::text!("缺少注入器或 Hook DLL，请完整解压程序包。", "Injector or Hook DLL is missing. Extract the complete package.").into());
            }
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let state = Arc::new(Mutex::new(Snapshot::default()));
            #[cfg(any(windows, target_os = "macos"))]
            let (policy, changes, renew) = {
                let initial = request.as_ref().map_or(
                    crate::mesh::Policy { revision: 1, smart: false }, StartRequest::policy);
                let (policy, rx) = tokio::sync::watch::channel(initial);
                let (renew, invitations) = tokio::sync::mpsc::channel(1);
                if let Some(r) = &request {
                    change(&state, |s| {
                        s.batch = r.batch;
                        s.local_only = matches!(r.room, Room::Local { .. });
                        s.trusted = matches!(r.room, Room::Trusted { .. });
                        s.smart = initial.smart;
                        s.policy_revision = initial.revision;
                        s.phase = Phase::Connecting;
                    });
                }
                (policy, request::Changes { policy: rx, renew: invitations }, renew)
            };
            let shared = state.clone();
            let worker = std::thread::Builder::new()
                .name("netburrow-client".into())
                .spawn(move || {
                    #[cfg(windows)]
                    {
                        if let Err(error) = crate::windows_runtime::validate(&directory) {
                            status(&shared, Phase::Failed, error);
                            return;
                        }
                        if *stopped.borrow() { return; }
                    }
                    match tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime.block_on(async {
                            #[cfg(any(windows, target_os = "macos"))]
                            if let Some(request) = request.filter(|r| !matches!(r.room, Room::Legacy)) {
                                return runtime::mesh_session::run(request, directory, changes, stopped, shared).await;
                            }
                            runtime::run(settings, directory, stopped, shared).await
                        }),
                        Err(_) => status(&shared, Phase::Failed, crate::text!("无法启动客户端运行环境", "Cannot start the client runtime")),
                    }
                })
                .map_err(|_| crate::text!("无法启动联机线程，请检查系统资源并重新启用联机。", "Cannot start the connection worker. Check system resources and enable the connection again."))?;
            Ok(Self {
                stop,
                #[cfg(any(windows, target_os = "macos"))]
                policy,
                #[cfg(any(windows, target_os = "macos"))]
                renew,
                state,
                worker: Some(worker),
            })
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut snapshot = self.state.lock().unwrap_or_else(|p| p.into_inner()).clone();
        // 本机接入失败需要用户处理，不能被并行恢复的公网连接遮住。
        if matches!(snapshot.phase, Phase::Stopped | Phase::Failed | Phase::RestartRequired) {
            return snapshot;
        }
        if snapshot.relay_recovering && snapshot.trusted {
            snapshot.detail = if snapshot.ipc_recovering {
                crate::text!("正在分别恢复安全中继和本机游戏接入。", "Restoring TLS relay and local game access independently.")
            } else {
                crate::text!("正在恢复安全中继。只有原许可尚有效的既有直连可暂时继续。", "Restoring TLS relay. Only established direct paths with valid leases can continue briefly.")
            }.into();
            if snapshot.ipc_recovering { snapshot.phase = Phase::Attaching; }
        } else if snapshot.relay_recovering {
            snapshot.phase = Phase::Connecting;
            snapshot.detail = if snapshot.recovery.waiting_for_release() {
                crate::text!("已联系到服务器，正在恢复原连接。请先保留游戏。", "Server reached. Restoring the original connection. Keep the game open.")
            } else {
                crate::text!("正在确认服务器连接，请先保留游戏。", "Checking the server connection. Keep the game open for now.")
            }.into();
        } else if snapshot.ipc_recovering
            && matches!(snapshot.phase, Phase::Ready | Phase::Attaching)
        {
            snapshot.phase = Phase::Attaching;
            snapshot.detail = if snapshot.recovery.awaiting_pong()
                || snapshot.last_pong_at.is_some_and(|t| t.elapsed() <= std::time::Duration::from_secs(3))
            {
                crate::text!("服务器已答复，正在恢复本机游戏接入。请先保留游戏。", "Server reached. Restoring local game access. Keep the game open.")
            } else {
                crate::text!("本机游戏通信中断，正在尝试恢复。请先保留游戏。", "Restoring the local game connection. Keep the game open for now.")
            }.into();
        } else if snapshot.recovery.awaiting_pong() {
            snapshot.detail = crate::text!(
                "服务器已答复，正在确认新连接的往返。请先保留游戏。",
                "The server replied. Checking the new connection in both directions. Keep the game open."
            ).into();
        }
        snapshot
    }
    pub fn stop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
            client_log::finish();
        }
    }
    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(any(windows, target_os = "macos"))]
use crate::process::GameProcess;
#[cfg(windows)]
#[path = "mac_bridge/component.rs"]
mod component;

#[cfg(any(windows, target_os = "macos"))]
mod runtime {
    use super::*;
    pub(super) mod mesh_session;
    mod legacy;
    use crate::client_io::{Budget, Mailbox, Writer as SocketWriter, reader_resumable as socket_reader};
    use super::client_log::{NetworkNote, note, record as log};
    use crate::{
        RecoveryEnd, RecoveryReason, TransferMetrics, Transport,
        process::ProcessState,
        settings::parse_group,
    };
    use netburrow_protocol::{
        Datagram, Group, MAX_FRAME, MemberStatus, Message, Packet, Peer, PeerStatus, Token, decode,
        decode_datagram, encode, encode_datagram, random_epoch, random_token, udp_data_len, UDP_LIMIT,
        FAST_RESUME_PING, FAST_RESUME_OFFER, FAST_RESUME_ENABLE, DIAGNOSTICS_PING, RECOVERY_PING,
    };
    use std::{
        collections::{HashSet, VecDeque},
        io,
        path::PathBuf,
        time::Duration,
    };
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
        net::{TcpListener, TcpStream, UdpSocket},
        sync::watch,
        task::JoinHandle as Task,
        time::{Instant, interval, timeout},
    };

    const IO_TIMEOUT: Duration = Duration::from_secs(5);
    static HOOKED_GAMES: Mutex<Vec<Arc<ProcessMonitor>>> = Mutex::new(Vec::new());

    pub(super) fn steam_hooked_game_running() -> bool {
        let mut games = HOOKED_GAMES.lock().unwrap_or_else(|error| error.into_inner());
        games.retain(|game| game.state() != ProcessState::Exited);
        !games.is_empty()
    }
    use netburrow_protocol::{
        IPC_CAPABILITIES,
        local::{IPC_TIMEOUT, IPC_WARNING},
    };
    #[cfg(windows)]
    use {crate::process::ProcessMonitor, std::process::{Child, Stdio}};
    #[cfg(target_os = "macos")]
    use crate::mac_bridge::{Bridge, ProcessMonitor};

    #[derive(Clone)]
    enum GameSource {
        #[cfg(windows)]
        Local { path: PathBuf, directory: PathBuf },
        #[cfg(target_os = "macos")]
        Bottle(Bridge),
        #[cfg(test)]
        NoGame,
    }
    impl GameSource {
        fn open(settings: &Settings, directory: PathBuf, _stop: &watch::Receiver<bool>, _state: &Shared) -> Result<Self, String> {
            #[cfg(windows)]
            { Ok(Self::Local { path: PathBuf::from(settings.game_path.trim()), directory }) }
            #[cfg(target_os = "macos")]
            {
                status(_state, Phase::Connecting, crate::text!(
                    "正在检查 CrossOver 游戏环境…", "Checking the CrossOver game environment…"
                ));
                Bridge::open(settings, &directory, _stop).map(Self::Bottle)
            }
        }

        fn check(&self) -> Result<(), &'static str> {
            match self {
                #[cfg(target_os = "macos")]
                Self::Bottle(bridge) => bridge.check(),
                #[cfg(windows)]
                Self::Local { .. } => Ok(()),
                #[cfg(test)]
                Self::NoGame => Ok(()),
            }
        }

        fn find(&self) -> io::Result<Vec<GameProcess>> {
            match self {
                #[cfg(windows)]
                Self::Local {path, ..} => crate::process::find_games(path),
                #[cfg(target_os = "macos")]
                Self::Bottle(bridge) => bridge.games().map_err(io::Error::other),
                #[cfg(test)]
                Self::NoGame => Ok(Vec::new()),
            }
        }
    }

    fn group_not_allowed_hint() -> &'static str {
        crate::text!("组码未授权。请联系管理员，或更换已授权组码后重新连接。", "Group code is not authorized. Contact the administrator or use an authorized code, then reconnect.")
    }

    // 只把能确定原因的拒绝交给用户处理，不能把一般网络错误当成版本不兼容。
    #[derive(Clone, Copy, Debug)]
    enum RelayFailure {
        GroupNotAllowed,
        JoinRejected,
        Protocol,
        InvalidProgress,
        StatusUnsupported,
        StatusUnconfirmed,
        StatusRejected,
    }

    impl RelayFailure {
        fn from_error(error: &io::Error) -> Option<Self> {
            error.get_ref()?.downcast_ref::<Self>().copied()
        }

        // 仅对 Relay 收到的响应分类，不能把本机重放窗口等处的 InvalidData 当作协议不兼容。
        fn response_error(error: io::Error) -> io::Error {
            if error.kind() == io::ErrorKind::InvalidData { Self::Protocol.error() } else { error }
        }

        fn status_rejection(reason: &str) -> Self {
            match reason {
                "group is not allowed" => Self::GroupNotAllowed,
                "message is not accepted from a client" => Self::StatusUnsupported,
                _ => Self::StatusRejected,
            }
        }

        fn error(self) -> io::Error {
            let kind = match self {
                Self::GroupNotAllowed | Self::JoinRejected | Self::StatusRejected => io::ErrorKind::PermissionDenied,
                Self::Protocol | Self::InvalidProgress => io::ErrorKind::InvalidData,
                // 两种情况都无法继续接入游戏，但只有明确拒绝才能提示升级。
                Self::StatusUnsupported | Self::StatusUnconfirmed => io::ErrorKind::Unsupported,
            };
            io::Error::new(kind, self)
        }

        fn hint(self) -> &'static str {
            match self {
                Self::GroupNotAllowed => group_not_allowed_hint(),
                Self::JoinRejected => crate::text!("服务器拒绝加入。请核对服务器地址和端口，或联系管理员。", "The server denied the join request. Check the address and port or contact the administrator."),
                Self::Protocol => crate::text!("无法识别服务器响应。请核对原版联机端口和双方协议版本。", "Unrecognized server response. Check the Steam mode port and protocol versions on both ends."),
                Self::InvalidProgress => crate::text!("可靠数据的确认位置不一致，已停止恢复。请重新启用联机。", "Reliable data acknowledgements do not match. Recovery stopped. Go online again."),
                Self::StatusUnsupported => crate::text!("服务器不支持成员状态。请联系管理员更新 Relay 后重连。", "This server does not support member status. Ask the administrator to update the Relay, then reconnect."),
                Self::StatusUnconfirmed => crate::text!("已入组，但未在限时内收到成员状态。请检查网络和服务器后重试。", "Joined the group, but member status did not arrive in time. Check the network and server, then retry."),
                Self::StatusRejected => crate::text!("已入组，但服务器拒绝了后续请求。请联系管理员查看服务器日志。", "Joined the group, but the server rejected a subsequent request. Ask the administrator to check the server logs."),
            }
        }
    }

    impl std::fmt::Display for RelayFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(match self {
                Self::GroupNotAllowed => "Relay group is not allowed",
                Self::JoinRejected => "Relay rejected join",
                Self::Protocol => "Unexpected Relay response",
                Self::InvalidProgress => "Resume acknowledgement outside retained range",
                Self::StatusUnsupported => "Relay does not support member status; update Relay",
                Self::StatusUnconfirmed => "Relay member status handshake timed out",
                Self::StatusRejected => "Relay rejected member status",
            })
        }
    }

    impl std::error::Error for RelayFailure {}

    fn connection_hint(error: &io::Error) -> &'static str {
        if let Some(failure) = RelayFailure::from_error(error) {
            return failure.hint();
        }
        match error.kind() {
            io::ErrorKind::TimedOut => crate::text!("连接超时，请检查地址、网络和防火墙。", "Connection timed out. Check the address, network, and firewall."),
            io::ErrorKind::ConnectionRefused => crate::text!("连接被拒绝，请检查服务和端口。", "Connection refused. Check the server and port."),
            io::ErrorKind::WouldBlock => crate::text!("服务器已满。", "Server is full."),
            _ => crate::text!("无法连接，请检查地址、网络和服务器。", "Cannot connect. Check the address, network, and server."),
        }
    }

    pub(super) async fn probe(settings: &Settings) -> Result<(), String> {
        let group = parse_group(&settings.group)?;
        // 连接与成员状态共用原自检预算，超时提示取决于是否已经收到 Welcome。
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut network = tokio::time::timeout_at(deadline, Network::connect(settings.server.trim(), group, Transport::Tcp))
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
            .map_err(|error| connection_hint(&error).to_owned())?;
        network
            .send(&Message::Status(MemberStatus {
                name: String::new(),
                phase: 0,
                ping_ms: None,
                transport: 0,
                sent: 0,
                received: 0,
            }))
            .await
            .map_err(|_| crate::text!("无法发送服务器状态检查，请重试。", "Cannot send the server status check. Try again.").to_owned())?;
        let result = loop {
            if Instant::now() >= deadline { break Err(RelayFailure::StatusUnconfirmed.hint().to_owned()); }
            match tokio::time::timeout_at(deadline, network.events.recv()).await {
                Err(_) => break Err(RelayFailure::StatusUnconfirmed.hint().to_owned()),
                Ok(Some(NetworkEvent::Tcp(Message::Statuses(_)))) => break Ok(()),
                Ok(Some(NetworkEvent::Tcp(Message::Members(_)))) => {}
                Ok(Some(NetworkEvent::Tcp(Message::Ping(value)))) => {
                    if network.send(&Message::Pong(value)).await.is_err() {
                        break Err(crate::text!("服务器连接中断，请重试。", "Server disconnected. Try again.").into());
                    }
                }
                Ok(Some(NetworkEvent::Tcp(Message::Error(reason)))) => {
                    if reason == "status reports are limited to once per second" { continue; }
                    break Err(RelayFailure::status_rejection(&reason).hint().to_owned());
                }
                Ok(Some(NetworkEvent::Fault(error))) => break Err(connection_hint(&RelayFailure::response_error(error)).to_owned()),
                Ok(Some(NetworkEvent::Closed) | None) => break Err(crate::text!("服务器连接中断，请重试。", "Server disconnected. Try again.").into()),
                _ => break Err(RelayFailure::Protocol.hint().to_owned()),
            }
        };
        let _ = network.send(&Message::Leave).await;
        let _ = tokio::time::timeout_at(deadline, network.writer.drain()).await;
        result
    }

    async fn read<R: AsyncRead + Unpin>(socket: &mut R) -> io::Result<Message> {
        let length = socket.read_u32().await? as usize;
        if length == 0 || length > MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid message length"));
        }
        let mut body = vec![0; length];
        socket.read_exact(&mut body).await?;
        decode(&body)
    }
    async fn write<W: AsyncWrite + Unpin>(socket: &mut W, message: &Message) -> io::Result<()> {
        let data = encode(message)?;
        timeout(IO_TIMEOUT, socket.write_all(&data))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timeout"))?
    }

    enum NetworkEvent {
        Tcp(Message),
        Udp(Packet),
        UdpBound,
        Closed,
        Fault(io::Error),
    }
    struct NetworkEvents {
        tcp: Mailbox,
        udp: Mailbox,
    }
    impl NetworkEvents {
        async fn recv(&mut self) -> Option<NetworkEvent> {
            tokio::select! {
                value=self.tcp.recv()=>Some(match value {Some(Ok(m))=>NetworkEvent::Tcp(m),Some(Err(e))=>NetworkEvent::Fault(e),_=>NetworkEvent::Closed}),
                value=self.udp.recv()=>Some(match value {Some(Ok(Message::Data(p)))=>NetworkEvent::Udp(p),Some(Ok(Message::IpcReady))=>NetworkEvent::UdpBound,Some(Ok(m))=>NetworkEvent::Tcp(m),_=>NetworkEvent::Closed}),
            }
        }
    }

    // 普通心跳只接受本轮确实发起、尚未答复的序号。换连接清掉未决请求但不复用序号，
    // 否则留在本机队列中的旧 Pong 和能力回显都可能让新通路看起来已恢复。
    struct Heartbeats {
        next: u64,
        pending: VecDeque<(u64, Instant)>,
        last_reply: Instant,
    }

    impl Heartbeats {
        fn new(now: Instant) -> Self {
            Self { next: 1, pending: VecDeque::new(), last_reply: now }
        }

        fn reset(&mut self, now: Instant) {
            self.pending.clear();
            self.last_reply = now;
        }

        fn request(&mut self, now: Instant) -> Message {
            let sequence = self.next;
            self.next += 1;
            if self.pending.len() >= 16 {
                self.pending.pop_front();
            }
            self.pending.push_back((sequence, now));
            Message::Ping(sequence)
        }

        fn reply(&mut self, sequence: u64, now: Instant) -> Option<u64> {
            let index = self.pending.iter().position(|&(value, _)| value == sequence)?;
            let sent = self.pending[index].1;
            self.pending.drain(..=index);
            self.last_reply = now;
            Some(now.saturating_duration_since(sent).as_millis() as u64)
        }
    }

    struct Network {
        group: Group,
        resume_key: Option<Token>,
        fast_resume: bool,
        recovering: bool,
        recovery_deadline: Option<Instant>,
        // 自检只完成入组握手，不发布运行状态或现场记录。
        observer: Option<Shared>,
        metrics: TransferMetrics,
        last_incoming_at: Option<std::time::Instant>,
        diagnostics: crate::path_diagnostics::Tracker,
        writer: SocketWriter,
        events: NetworkEvents,
        tasks: Vec<Task<()>>,
        udp: Option<Arc<UdpSocket>>,
        client_id: u64,
        token: Token,
        udp_requested: bool,
        udp_bound: bool,
        udp_written: u64,
        incoming_budget: Budget,
        outgoing_budget: Budget,
    }
    impl Drop for Network {
        fn drop(&mut self) {
            for task in &self.tasks {
                task.abort();
            }
        }
    }
    impl Network {
        async fn connect(server: &str, group: Group, transport: Transport) -> io::Result<Self> {
            Self::connect_with_budgets(server, group, transport, Budget::default(), Budget::default()).await
        }
        async fn connect_with_budgets(server: &str, group: Group, transport: Transport, incoming_budget: Budget, outgoing_budget: Budget) -> io::Result<Self> {
            let socket = timeout(IO_TIMEOUT, TcpStream::connect(server))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timeout"))??;
            socket.set_nodelay(true)?;
            let address = socket.peer_addr()?;
            let (mut input, mut writer) = socket.into_split();
            write(&mut writer, &Message::Join { group }).await?;
            let hello = timeout(IO_TIMEOUT, read(&mut input))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "join timeout"))?
                .map_err(RelayFailure::response_error)?;
            let (client_id, token) = match hello {
                Message::Welcome {
                    client_id,
                    udp_token,
                } => (client_id, udp_token),
                Message::Error(reason) if reason == "relay is full" => {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "Relay is full"));
                }
                Message::Error(reason) if reason == "group is not allowed" => {
                    return Err(RelayFailure::GroupNotAllowed.error());
                }
                Message::Error(_) => return Err(RelayFailure::JoinRejected.error()),
                _ => return Err(RelayFailure::Protocol.error()),
            };
            let events = NetworkEvents {
                tcp: Mailbox::with_budget(true, incoming_budget.clone()),
                udp: Mailbox::with_budget(true, incoming_budget.clone()),
            };
            let writer=SocketWriter::with_budget(writer,false,IO_TIMEOUT,outgoing_budget.clone());
            let reader = socket_reader(input, events.tcp.clone(), false,writer.session.clone(),writer.queue.clone());
            let mut tasks = vec![reader];
            let udp = if transport == Transport::Udp {
                let socket = Arc::new(
                    UdpSocket::bind(if address.is_ipv4() {
                        "0.0.0.0:0"
                    } else {
                        "[::]:0"
                    })
                    .await?,
                );
                socket.connect(address).await?;
                let udp_input = socket.clone();
                let udp_events = events.udp.clone();
                tasks.push(tokio::spawn(async move {
                    let mut buffer = [0; netburrow_protocol::UDP_LIMIT + 1];
                    while let Ok(count) = udp_input.recv(&mut buffer).await {
                        let event = match decode_datagram(&buffer[..count]) {
                            Ok(Datagram::Bound { client_id: id }) if id == client_id => {
                                Message::IpcReady
                            }
                            Ok(Datagram::Data {
                                client_id: id,
                                token: key,
                                packet,
                            }) if id == client_id && key == token => Message::Data(packet),
                            _ => continue,
                        };
                        if udp_events.post(event).is_err() {
                            break;
                        }
                    }
                }));
                Some(socket)
            } else {
                None
            };
            Ok(Self {
                group,
                resume_key: None,
                fast_resume: false,
                recovering: false,
                recovery_deadline: None,
                observer: None,
                metrics: TransferMetrics::default(),
                last_incoming_at: None,
                diagnostics: Default::default(),
                writer,
                events,
                tasks,
                udp,
                client_id,
                token,
                udp_requested: transport == Transport::Udp,
                udp_bound: false,
                udp_written: 0,
                incoming_budget,
                outgoing_budget,
            })
        }
        async fn negotiate(&mut self) -> io::Result<()> {
            for value in [DIAGNOSTICS_PING, RECOVERY_PING, FAST_RESUME_PING] {
                self.send(&Message::Ping(value)).await?;
            }
            Ok(())
        }

        fn sample(&mut self, hook: Option<&Hook>) -> (u64, u64) {
            let Some(state) = &self.observer else { return (0, 0); };
            // 依次取各自队列的短快照；不在共享状态锁内进入队列或重放窗口。
            let mut next = std::mem::take(&mut self.metrics);
            next.tcp_out = self.writer.take_sample();
            next.tcp_in = self.events.tcp.take_sample();
            next.udp_in = self.events.udp.take_sample();
            next.udp_observed = self.udp.is_some();
            if let Some(h) = hook {
                next.ipc_observed = true;
                next.ipc_in = h.input.take_sample();
                next.ipc_out = h.writer.take_sample();
            }
            next.observed_at = Some(std::time::Instant::now());
            let first = next.incoming(self.last_incoming_at);
            self.last_incoming_at = next.last_incoming_at;
            change(state, |s| {
                // 取实际接纳时刻，不能把断线前已在等待交给 IPC 的包当成新连接首包。
                if let Some(at) = first { s.recovery.game_packet(at); }
                s.metrics.merge(next);
            });
            (next.tcp_out.queued_packets, next.tcp_out.queued_bytes)
        }

        async fn send(&mut self, message: &Message) -> io::Result<()> {
            if self.recovering && !netburrow_protocol::replayable(message) {return Ok(());}
            if let Message::Bind { epoch, .. } = message {
                self.udp_bound = false;
                // These queues outlive Hook instances, including games restarted during recovery.
                for queue in [&self.writer.queue, &self.events.tcp, &self.events.udp] {
                    queue.set_local_epoch(*epoch);
                }
            }
            self.writer.send(message.clone()).map(|_| ())
        }
        async fn bind_udp(&self) -> io::Result<()> {
            if let Some(socket) = &self.udp {
                let bytes = encode_datagram(&Datagram::Bind {
                    client_id: self.client_id,
                    token: self.token,
                })?;
                match socket.try_send(&bytes) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        async fn packet(&mut self, mut packet: Packet) -> io::Result<bool> {
            self.diagnostics.assign(&mut packet);
            let payload = packet.payload.len();
            let eligible = packet.send_type <= 1 && udp_data_len(&packet) <= UDP_LIMIT;
            if packet.send_type > 1 {
                self.metrics.reliable.add(payload);
            } else if eligible {
                self.metrics.eligible.add(payload);
            } else {
                self.metrics.oversized.add(payload);
            }
            if self.recovering && packet.send_type <= 1 {
                self.metrics.recovery_skipped.add(payload);
                return Ok(false);
            }
            if eligible {
                if !self.udp_requested {
                    self.metrics.tcp_preferred.add(payload);
                } else if !self.udp_bound {
                    self.metrics.udp_unbound.add(payload);
                    if self.udp.is_none() { self.metrics.udp_after_resume.add(payload); }
                } else if let Some(socket) = &self.udp {
                    let bytes = encode_datagram(&Datagram::Data {
                        client_id: self.client_id, token: self.token, packet,
                    })?;
                    self.metrics.udp_attempted.add(payload);
                    // 发送结果只说明本机写出。缓冲忙不计成功，也不再从 TCP 双发。
                    return match socket.try_send(&bytes) {
                        Ok(n) if n == bytes.len() => {
                            self.udp_written += 1;
                            self.metrics.udp_written.add(payload);
                            Ok(true)
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            self.metrics.udp_busy.add(payload);
                            self.metrics.udp_busy_at.get_or_insert_with(std::time::Instant::now);
                            Ok(false)
                        }
                        Ok(_) => {
                            self.metrics.udp_failed.add(payload);
                            Ok(false)
                        }
                        Err(e) => {
                            self.metrics.udp_failed.add(payload);
                            Err(e)
                        }
                    };
                }
            }
            self.writer.send(Message::Data(packet))?;
            Ok(false)
        }
    }

    fn recoverable(error:&io::Error)->bool {
        !matches!(error.kind(),io::ErrorKind::InvalidData|io::ErrorKind::InvalidInput|io::ErrorKind::PermissionDenied|io::ErrorKind::Unsupported)
    }
    enum RelayRecovery {
        Resumed(TcpStream, u64),
        Rejoined(Box<Network>),
    }

    enum ResumeReply {
        Connected(RelayRecovery),
        Waiting,
        Rejected,
    }

    fn recovery_progress(
        state: Option<&Shared>,
        update: impl FnOnce(&mut crate::RecoveryTimeline, std::time::Instant),
    ) {
        if let Some(state) = state {
            let now = std::time::Instant::now();
            change(state, |s| update(&mut s.recovery, now));
        }
    }

    impl Network {
        async fn interrupt(
            &mut self, server: &str, stop: &watch::Receiver<bool>, hook: Option<&Hook>,
            reason: RecoveryReason,
        ) -> io::Result<Task<io::Result<RelayRecovery>>> {
            let now = std::time::Instant::now();
            self.sample(hook);
            if let Some(state) = &self.observer {
                let paths = self.diagnostics.snapshot(now);
                change(state, |s| {
                    s.path_diagnostics = paths;
                    s.begin_relay_recovery(reason, now);
                });
            }
            self.begin_resume(server.to_owned(), stop.clone()).await
        }

        async fn begin_resume(
            &mut self, server: String, mut stop: watch::Receiver<bool>,
        ) -> io::Result<Task<io::Result<RelayRecovery>>> {
            let key = self.resume_key.ok_or_else(|| io::Error::new(
                io::ErrorKind::ConnectionReset, "Relay disconnected; original session recovery unavailable",
            ))?;
            // 交接确认丢失、或刚接续又失联，都不能从头再领一份恢复预算。
            let deadline = *self.recovery_deadline.get_or_insert_with(||
                Instant::now() + netburrow_protocol::RECOVERY_TIMEOUT
            );
            self.recovering = true;
            self.udp_bound = false;
            for task in &self.tasks { task.abort(); }
            self.writer.suspend().await;
            // 旧任务不再推进连续接收位置后才取水位。旧 UDP 绑定答复不带代次，恢复后保持 TCP。
            for task in &mut self.tasks { let _ = task.await; }
            self.udp = None;
            self.tasks.truncate(1);
            let received = self.writer.session.received();
            let client_id = self.client_id;
            let group = self.group;
            let incoming_budget = self.incoming_budget.clone();
            let outgoing_budget = self.outgoing_budget.clone();
            let fast_resume = self.fast_resume;
            let observer = self.observer.clone();
            Ok(tokio::spawn(async move {
                let state = observer.as_ref();
                let mut attempts = 0_u32;
                let stopped = || io::Error::new(io::ErrorKind::Interrupted, "recovery stopped");
                let exhausted = || io::Error::new(io::ErrorKind::TimedOut, "Relay session recovery exhausted");
                loop {
                    if *stop.borrow() { return Err(stopped()); }
                    if Instant::now() >= deadline { return Err(exhausted()); }
                    let attempt = async {
                        let mut socket = TcpStream::connect(server.trim()).await?;
                        socket.set_nodelay(true)?;
                        write(&mut socket, &Message::Resume { client_id, key, received }).await?;
                        let mut response = read(&mut socket).await.map_err(RelayFailure::response_error)?;
                        // 新 TCP 上的单次随机问答证明本轮双向可达，不充当游戏流量或心跳。
                        let mut challenged = false;
                        if let Message::Ping(challenge) = response
                            && fast_resume && challenge != 0
                        {
                            challenged = true;
                            recovery_progress(state, |r, at| r.waiting(at));
                            write(&mut socket, &Message::Pong(challenge)).await?;
                            response = read(&mut socket).await.map_err(RelayFailure::response_error)?;
                        }
                        match response {
                            Message::Resumed { client_id: id, received } if id == client_id => {
                                recovery_progress(state, |r, at| r.reachable(at));
                                Ok(ResumeReply::Connected(RelayRecovery::Resumed(socket, received)))
                            }
                            Message::Error(reason) if reason == netburrow_protocol::RESUME_REJOIN_ALLOWED => {
                                recovery_progress(state, |r, at| r.rejected(at));
                                drop(socket);
                                let replacement = Self::connect_with_budgets(
                                    server.trim(), group, Transport::Tcp, incoming_budget.clone(), outgoing_budget.clone(),
                                ).await?;
                                Ok(ResumeReply::Connected(RelayRecovery::Rejoined(Box::new(replacement))))
                            }
                            Message::Error(reason) if reason == "group is not allowed" => Err(RelayFailure::GroupNotAllowed.error()),
                            Message::Error(reason) if fast_resume && reason == netburrow_protocol::RESUME_INVALID_PROGRESS => {
                                recovery_progress(state, |r, at| r.rejected(at));
                                Err(RelayFailure::InvalidProgress.error())
                            }
                            Message::Error(reason) if reason == "session resume pending" => {
                                recovery_progress(state, |r, at| {
                                    if challenged { r.reachable(at); } else { r.waiting(at); }
                                });
                                Ok(ResumeReply::Waiting)
                            }
                            Message::Error(_) => {
                                // 旧服务器的普通拒绝既不是重新入组许可，也不表示网络不可达。
                                recovery_progress(state, |r, at| r.rejected(at));
                                Ok(ResumeReply::Rejected)
                            }
                            _ => Err(RelayFailure::Protocol.error()),
                        }
                    };
                    let limit = IO_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
                    let result = tokio::select! {
                        biased;
                        _ = stop.changed() => return Err(stopped()),
                        r = timeout(limit, attempt) => r,
                    };
                    attempts += 1;
                    let log_attempt = attempts == 1 || attempts % 20 == 0;
                    match result {
                        Ok(Ok(ResumeReply::Connected(link))) => return Ok(link),
                        Ok(Ok(ResumeReply::Waiting)) => {
                            if log_attempt { log("INFO", "relay recovery", "server reached; waiting for previous connection"); }
                        }
                        Ok(Ok(ResumeReply::Rejected)) => {
                            if log_attempt { log("WARN", "relay recovery", "resume rejected; no permission to rejoin"); }
                        }
                        Ok(Err(error)) if RelayFailure::from_error(&error).is_some() => return Err(error),
                        result => {
                            recovery_progress(state, |r, at| r.unreachable(at));
                            if log_attempt {
                                let kind = match result { Ok(Err(e)) => e.kind(), _ => io::ErrorKind::TimedOut };
                                note(NetworkNote::RecoveryRetry(attempts, kind));
                            }
                        }
                    }
                    let delay = Duration::from_millis(250).min(deadline.saturating_duration_since(Instant::now()));
                    tokio::select! {
                        _ = stop.changed() => return Err(stopped()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }))
        }
        fn finish_resume(&mut self,socket:TcpStream,received:u64)->io::Result<()> {
            self.writer.session.resume_acknowledge(received)
                .map_err(|_| RelayFailure::InvalidProgress.error())?;
            let(input,output)=socket.into_split();self.events.tcp.reopen();self.writer.rebind(output);
            self.tasks[0]=socket_reader(input,self.events.tcp.clone(),false,self.writer.session.clone(),self.writer.queue.clone());
            // 不依赖额外刷新通知：成员屏障可能已经在重放窗内。旧探测不能命中新连接。
            self.diagnostics.resumed();
            self.recovering=false;Ok(())
        }
        async fn finish_recovery(&mut self, recovery: RelayRecovery, hook: &mut Option<Hook>) -> io::Result<bool> {
            if let Err(error) = self.writer.check() && !recoverable(&error) {
                return Err(error);
            }
            // 最后一批旧读写必须在新读者启动之前结算，避免跨代合算首包或漏记丢弃量。
            let (queued, queued_bytes) = self.sample(hook.as_ref());
            let RelayRecovery::Rejoined(mut replacement)=recovery else {
                if let RelayRecovery::Resumed(socket,received)=recovery {self.finish_resume(socket,received)?;}
                return Ok(false);
            };
            replacement.writer.completed.fetch_add(self.writer.count(),std::sync::atomic::Ordering::Relaxed);
            replacement.udp_written=self.udp_written;
            replacement.udp_requested = self.udp_requested;
            replacement.observer = self.observer.take();
            replacement.recovery_deadline = self.recovery_deadline;
            if let Some(state) = &replacement.observer {
                let (frames, bytes) = {
                    let window = self.writer.session.window.lock().unwrap_or_else(|p| p.into_inner());
                    (window.pending_len() as u64, window.pending_bytes() as u64)
                };
                change(state, |s| s.recovery.discarded_on_rejoin(frames, bytes, queued, queued_bytes));
            }
            // A fresh Relay has no receive watermark for the old replay window.
            // Drop that window and its queues instead of replaying possibly delivered data twice.
            *self=*replacement;
            if let Some(h)=hook.as_mut() {
                h.bound=false;
                h.acknowledged=false;
                if h.ready {
                    self.send(&Message::Bind {steam_id:h.steam_id,epoch:h.epoch}).await?;
                }
                // 已公布的旧关系由调用方在交接前撤下；不要让尚未解除隔离的包入队。
                for &(peer,epoch) in &h.failed {
                    for queue in [&self.writer.queue,&self.events.tcp,&self.events.udp] {queue.fail_peer(peer,epoch);}
                }
            }
            self.negotiate().await?;
            Ok(true)
        }
    }

    struct Launch {
        game: GameProcess,
        epoch: u64,
        nonce: Token,
        since: Instant,
        #[cfg(windows)]
        helper: Option<Child>,
        monitor: watch::Receiver<ProcessState>,
        monitor_task: Task<()>,
        process_monitor: Arc<ProcessMonitor>,
    }
    impl Drop for Launch {
        fn drop(&mut self) {
            self.monitor_task.abort();
            // Read the pinned handle even if cleanup beat the next monitor tick.
            match self.process_monitor.exit_code() {
                Ok(Some(code)) => log("INFO", "game process exited", &format!("pid={} exit_code=0x{code:08X}", self.game.pid)),
                Ok(None) => {},
                Err(error) => log("WARN", "game process exit status", &format!("unavailable: {:?}", error.kind())),
            }
            #[cfg(target_os = "macos")]
            self.process_monitor.stop_helper();
            #[cfg(windows)]
            if let Some(mut child) = self.helper.take() {
                if child.try_wait().ok().flatten().is_none() {
                    let _ = child.kill();
                }
                let _ = child.wait();
            }
        }
    }
    struct Hook {
        pid:u32,
        nonce:Token,
        recovering_since:Option<Instant>,
        writer: SocketWriter,
        input: Mailbox,
        reader: Task<()>,
        steam_id: u64,
        epoch: u64,
        ready: bool,
        bound: bool,
        acknowledged: bool,
        received_base: u64,
        udp_received_base: u64,
        failed: HashSet<(u64, u64)>,
    }
    impl Drop for Hook {
        fn drop(&mut self) {
            self.reader.abort();
        }
    }
    impl Hook {
        async fn interrupt(&mut self, state: &Shared) {
            let now = std::time::Instant::now();
            change(state, |s| {
                s.start_ipc_incident(now);
                s.ipc_recovering = true;
            });
            self.begin_resume().await;
        }

        async fn begin_resume(&mut self) {
            if self.recovering_since.is_none(){
                self.recovering_since=Some(Instant::now());
                self.reader.abort();
                self.writer.suspend().await;
                let _ = (&mut self.reader).await;
            }
        }
        async fn resume_candidate(mut socket:TcpStream,pid:u32,nonce:Token,steam_id:u64,epoch:u64,session:crate::client_io::Session)->io::Result<TcpStream> {
            timeout(Duration::from_millis(500),async {
                match read(&mut socket).await? {
                    Message::IpcResume{nonce:n,pid:p,steam_id:s,epoch:e,received} if n==nonce&&p==pid&&s==steam_id&&e==epoch=>session.resume_acknowledge(received)?,
                    _=>return Err(io::Error::new(io::ErrorKind::PermissionDenied,"IPC resume identity mismatch")),
                }
                write(&mut socket,&Message::SessionAck(session.received())).await?;
                Ok(socket)
            }).await.map_err(|_|io::Error::new(io::ErrorKind::TimedOut,"IPC resume handshake timeout"))?
        }
        fn finish_resume(&mut self,socket:TcpStream) {
            let(input,output)=socket.into_split();self.input.reopen();self.writer.rebind(output);
            self.reader=socket_reader(input,self.input.clone(),true,self.writer.session.clone(),self.writer.queue.clone());
            self.recovering_since=None;
        }
        async fn accept(
            mut socket: TcpStream,
            expected_pid: u32,
            expected_nonce: Token,
            expected_epoch: u64,
            incoming_budget: Budget,
            outgoing_budget: Budget,
        ) -> io::Result<Self> {
            socket.set_nodelay(true)?;
            let hello = timeout(IO_TIMEOUT, read(&mut socket))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC hello timeout"))??;
            let old_known = matches!(&hello,Message::IpcHello {nonce,pid,steam_id,epoch} if *nonce==expected_nonce && *pid==expected_pid && *steam_id!=0 && *epoch==expected_epoch);
            let unsupported_known = matches!(&hello,Message::IpcHelloV2 {nonce,pid,steam_id,epoch,capabilities} if *nonce==expected_nonce && *pid==expected_pid && *steam_id!=0 && *epoch==expected_epoch && *capabilities!=IPC_CAPABILITIES);
            if old_known || unsupported_known {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Hook capabilities require a complete package update",
                ));
            }
            if !matches!(hello, Message::IpcHelloV2 { nonce, pid, steam_id, epoch, capabilities } if nonce == expected_nonce && pid == expected_pid && steam_id != 0 && epoch == expected_epoch && capabilities==IPC_CAPABILITIES)
            {
                return Err(io::Error::other(
                    "IPC identity/capability mismatch; update the complete client package and restart the game",
                ));
            }
            let Message::IpcHelloV2 {
                steam_id, epoch, ..
            } = hello
            else {
                unreachable!()
            };
            write(&mut socket, &Message::IpcAccepted(IPC_CAPABILITIES)).await?;
            let (input, writer) = socket.into_split();
            let rx = Mailbox::with_budget(false, outgoing_budget);
            let writer=SocketWriter::with_budget(writer,true,IPC_TIMEOUT,incoming_budget);
            writer.session.enable();
            let reader = socket_reader(input, rx.clone(), true,writer.session.clone(),writer.queue.clone());
            Ok(Self {
                writer,
                input: rx,
                pid:expected_pid,nonce:expected_nonce,recovering_since:None,
                reader,
                steam_id,
                epoch,
                ready: false,
                bound: false,
                acknowledged: false,
                received_base: 0,
                udp_received_base: 0,
                failed: HashSet::new(),
            })
        }
        async fn send(&mut self, message: &Message) -> io::Result<()> {
            if let Err(error) = self.writer.send(message.clone()) {
                self.writer.report_failure(error);
            }
            Ok(()) // Tick handles an IPC failure without tearing down the Relay connection.
        }
        fn fail_peer(&mut self, peer: u64, epoch: u64) -> io::Result<()> {
            if self.failed.insert((peer, epoch)) {
                self.writer.queue.fail_peer(peer, epoch);
                self.input.fail_peer(peer, epoch);
                if let Err(error) = self.writer.send(Message::IpcPeerFault { peer, epoch }) {
                    self.writer.report_failure(error);
                }
            }
            Ok(())
        }
    }

    fn launch(game: GameProcess, source: &GameSource, port: u16) -> io::Result<Launch> {
        log("INFO", "inject", "starting the game helper");
        let nonce = random_token()?;
        let epoch = random_epoch()?;
        #[cfg(windows)]
        let helper;
        let process_monitor = match source {
            #[cfg(windows)]
            GameSource::Local {directory, ..} => {
                let monitor = ProcessMonitor::open(&game)?;
                helper = Some(component::start(directory, &game, port, epoch, &nonce, Stdio::null())?);
                monitor
            }
            #[cfg(target_os = "macos")]
            GameSource::Bottle(bridge) => {
                // 下一次请求会替换观察器的当前目标，先根据上一份快照清走已退出实例。
                // 不能将旧实例丢失的状态当作退出，也不能让它永久阻止切换 LAN。
                steam_hooked_game_running();
                bridge.start(&game, port, epoch, nonce)?
            }
            #[cfg(test)]
            GameSource::NoGame => return Err(io::Error::other("no game in fixture")),
        };
        let process_monitor = Arc::new(process_monitor);
        {
            // 注入器收到凭据后可能先加载 DLL，再建立 IPC。停止工具也不能解除这个约束。
            let mut games = HOOKED_GAMES.lock().unwrap_or_else(|error| error.into_inner());
            games.retain(|game| game.state() != ProcessState::Exited);
            games.push(process_monitor.clone());
        }
        let (observed, monitor) = watch::channel(process_monitor.state());
        let watched_process = process_monitor.clone();
        let monitor_task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let state = watched_process.state();
                if observed.send(state).is_err() || state == ProcessState::Exited {
                    break;
                }
            }
        });
        Ok(Launch {
            game,
            epoch,
            nonce,
            since: Instant::now(),
            #[cfg(windows)]
            helper,
            monitor,
            monitor_task,
            process_monitor,
        })
    }

    async fn disconnect_hook(
        hook: &mut Option<Hook>,
        pending: &mut Option<Launch>,
        network: &mut Network,
    ) {
        let had_game = hook.is_some();
        if had_game { network.sample(hook.as_ref()); }
        if let Some(mut link) = hook.take() {
            log("INFO", "ipc", "stopping Hook and clearing game binding");
            let _ = link.send(&Message::Stop).await;
        }
        *pending = None;
        let unbound = network
            .send(&Message::Bind {
                steam_id: 0,
                epoch: 0,
            })
            .await;
        if let Err(error) = unbound {
            // 解绑是身份屏障。不能让仍在使用旧身份的连接静默接纳新一局。
            network.writer.report_failure(io::Error::new(
                io::ErrorKind::InvalidData, format!("game binding could not be cleared: {error}"),
            ));
        }
        if had_game {
            network.sample(None);
            network.last_incoming_at = None;
            network.diagnostics.members(network.client_id, &[]);
            if let Some(state) = &network.observer {
                change(state, |s| {
                    s.end_incident_game(std::time::Instant::now());
                    s.clear_game();
                    s.path_diagnostics.peers.clear();
                    s.path_diagnostics.omitted = 0;
                    // Relay 的解绑通知可能仍在路上，此时本机已经没有能接收旧代数据的游戏。
                    if let Some(own) = s.peers.iter_mut().find(|p| p.is_self) {
                        own.steam_id = 0;
                        own.game_epoch = 0;
                        own.ready = false;
                        own.status = None;
                        own.status_updated = None;
                    }
                });
            }
        }
    }

    pub async fn run(
        settings: Settings,
        directory: PathBuf,
        stop: watch::Receiver<bool>,
        state: Shared,
    ) {
        let source = match GameSource::open(&settings, directory, &stop, &state) {
            Ok(source) => source,
            Err(error) => {
                status(&state, if *stop.borrow() { Phase::Stopped } else { Phase::Failed }, error);
                return;
            }
        };
        run_session(settings, source, stop, state).await;
    }

    fn game_baseline(settings: &Settings, source: &GameSource) -> Result<HashSet<(u32, u64)>, String> {
        // 停止联机并不卸载已接入的组件。不要在切房后再次初始化仍存活的进程。
        let allow_late_hook = settings.allow_late_hook && !steam_hooked_game_running();
        let games = source.find().map_err(|_| crate::text!(
            "无法读取当前用户的游戏进程", "Cannot list the current user's game processes"
        ).to_owned())?;
        let seen: HashSet<_> = games.into_iter().filter(|_| !allow_late_hook)
            .map(|g| (g.pid, g.created)).collect();
        log("INFO", "process baseline", &format!(
            "excluded_running_processes={} allow_late_hook={allow_late_hook}", seen.len()
        ));
        Ok(seen)
    }

    async fn run_session(
        settings: Settings,
        source: GameSource,
        mut stop: watch::Receiver<bool>,
        state: Shared,
    ) {
        let _network_history = crate::network_history::Monitor::start(state.clone());
        let group = match parse_group(&settings.group) {
            Ok(g) => g,
            Err(e) => {
                status(&state, Phase::Failed, e);
                return;
            }
        };
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(_) => {
                status(&state, Phase::Failed, crate::text!("无法创建本地通信端口", "Cannot create a local IPC port"));
                return;
            }
        };
        let port = listener.local_addr().unwrap().port();
        let mut seen = match game_baseline(&settings, &source) {
            Ok(seen) => seen,
            Err(reason) => {
                status(&state, Phase::Failed, reason);
                return;
            }
        };
        status(&state, Phase::Connecting, crate::text!("正在连接服务器…", "Connecting to server…"));
        while !*stop.borrow() {
            let result = tokio::select! { biased; _ = stop.changed() => break, result = Network::connect(settings.server.trim(), group, settings.transport) => result };
            let mut network = match result {
                Ok(n) => n,
                Err(error) => {
                    log("WARN", "relay connect", &format!("kind={:?} os_error={:?}", error.kind(), error.raw_os_error()));
                    if let Some(failure) = RelayFailure::from_error(&error) {
                        change(&state, Snapshot::clear_relay);
                        let hint = failure.hint();
                        let detail = if seen.is_empty() {
                            hint.to_owned()
                        } else {
                            crate::text_format!("{hint} 请重开已运行的游戏。", "{hint} Restart any running game.")
                        };
                        status(&state, Phase::Failed, detail);
                        return;
                    }
                    let hint = connection_hint(&error);
                    status(&state, Phase::Connecting, crate::text_format!("{hint} 3 秒后重试。", "{hint} Retrying in 3 seconds."));
                    tokio::select! { _ = stop.changed() => break, _ = tokio::time::sleep(Duration::from_secs(3)) => {} }
                    continue;
                }
            };
            log(
                "INFO",
                "relay",
                "joined successfully; control TCP connected",
            );
            change(&state, |s| { s.clear_relay(); s.clear_game(); });
            status(&state, Phase::Connecting, crate::text!("已入组，正在等待成员状态…", "Joined the group. Waiting for member status…"));
            let result = connected(
                &settings,
                &source,
                &listener,
                port,
                &mut seen,
                &mut network,
                &mut stop,
                &state,
            )
            .await;
            if !network.recovering {
                let _ = network.send(&Message::Leave).await;
                let _ = network.writer.drain().await;
            }
            if let Err(error) = &result {
                log("ERROR", "connection ended", &format!("kind={:?} os_error={:?}", error.kind(), error.raw_os_error()));
            }
            if *stop.borrow() {
                break;
            }
            if let Err(error) = &result {
                if let Some(failure) = RelayFailure::from_error(error) {
                    status(&state, Phase::Failed, failure.hint());
                    return;
                }
                if network.recovery_deadline.is_some() {
                    // 恢复耗尽、确认位置无效或恢复中断都不是服务器授权重新入组。
                    let detail = if error.kind() == io::ErrorKind::TimedOut {
                        crate::text!("原会话恢复超时。请检查网络后重新启用联机。", "Session recovery timed out. Check your network and go online again.")
                    } else {
                        crate::text!("无法安全恢复原会话。请查看诊断后重新启用联机。", "The original session could not be safely restored. Check diagnostics and go online again.")
                    };
                    status(&state, Phase::Failed, detail);
                    return;
                }
                if error.kind() == io::ErrorKind::PermissionDenied
                    && state.lock().unwrap_or_else(|p| p.into_inner()).phase == Phase::Failed
                {
                    return;
                }
                status(
                    &state,
                    Phase::Connecting,
                    crate::text!("连接中断，正在重连；请重开已接入的游戏", "Disconnected. Reconnecting… Restart any connected game"),
                );
            }
            tokio::select! { _ = stop.changed() => break, _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
        }
        change(&state, |s| {
            s.peers.clear();
            s.ping_ms = None;
        });
        status(
            &state,
            Phase::Stopped,
            crate::text!("已停止。已接入的游戏需重开以恢复普通网络", "Stopped. Restart any connected game to restore normal networking"),
        );
    }

    #[allow(clippy::too_many_arguments)]
    async fn connected(
        settings: &Settings,
        source: &GameSource,
        listener: &TcpListener,
        port: u16,
        seen: &mut HashSet<(u32, u64)>,
        network: &mut Network,
        stop: &mut watch::Receiver<bool>,
        state: &Shared,
    ) -> io::Result<()> {
        let mut pending: Option<Launch> = None;
        let mut hook: Option<Hook> = None;
        let mut peers = Vec::<Peer>::new();
        let mut legacy = legacy::Projection::default();
        let mut clock = interval(Duration::from_millis(250));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let since = Instant::now();
        let mut heartbeats = Heartbeats::new(since);
        let mut previous_tick = std::time::Instant::now();
        let mut status_since = since;
        let mut last_ping = Instant::now() - Duration::from_secs(1);
        let mut last_stats = Instant::now();
        let mut last_report = Instant::now() - Duration::from_secs(3);
        let mut status_supported = false;
        let sent_base = state.lock().unwrap_or_else(|p| p.into_inner()).sent;
        let udp_base = state.lock().unwrap_or_else(|p| p.into_inner()).udp_sent;
        let mut candidate: Option<Task<io::Result<Hook>>> = None;
        let mut discovery: Option<Task<io::Result<Vec<GameProcess>>>> = None;
        let mut next_discovery = Instant::now();
        let mut relay_recovery:Option<Task<io::Result<RelayRecovery>>>=None;
        // 验证完成前旧游戏可能已经退出，结果仍须属于当前这次接入。
        let mut ipc_recovery: Option<(u64, Task<io::Result<TcpStream>>)> = None;
        network.observer = Some(state.clone());
        let result = async {
            network.negotiate().await?;
            loop {
                if *stop.borrow() { return Ok(()); }
                tokio::select! {
                    _ = stop.changed() => return Ok(()),
                    recovered=async {match relay_recovery.as_mut(){Some(task)=>task.await,None=>std::future::pending().await}}=>{
                        relay_recovery=None;
                        let recovery=recovered.map_err(io::Error::other)??;
                        if *stop.borrow() { return Ok(()); }
                        let confirmed_at = std::time::Instant::now();
                        if pending.as_ref().is_some_and(|p| *p.monitor.borrow() == ProcessState::Exited) {
                            disconnect_hook(&mut hook, &mut pending, network).await;
                            status(state, Phase::WaitingForGame, crate::text!("游戏已退出，等待从 Steam 启动", "Game exited. Start it again from Steam"));
                        }
                        if matches!(&recovery, RelayRecovery::Rejoined(_)) && let Some(h) = &mut hook {
                            legacy.retire(h)?;
                        }
                        let rejoined=network.finish_recovery(recovery,&mut hook).await?;
                        if hook.as_ref().is_some_and(|h| h.ready && !h.bound) {
                            legacy.waiting_for_bind();
                        }
                        let mut local_failure = false;
                        change(state, |s| {
                            s.relay_recoveries += 1;
                            s.relay_recovering = false;
                            if rejoined { s.clear_relay(); } else { s.clear_latency(); }
                            s.recovery.confirmed(confirmed_at, rejoined);
                            local_failure = matches!(s.phase, Phase::RestartRequired | Phase::Failed);
                        });
                        // 恢复确认只表示会话接续。继续等真正属于新通路的心跳，不借用握手估算 RTT。
                        let now = Instant::now();
                        heartbeats.reset(now);
                        network.send(&heartbeats.request(now)).await?;
                        last_ping = now;
                        // 失联期间无法收到成员状态，不能用恢复耗时判断服务器能力。
                        if rejoined || !status_supported { status_since = Instant::now(); }
                        if rejoined {
                            peers.clear();status_supported=false;
                            last_report=Instant::now()-Duration::from_secs(3);
                            log("WARN","relay recovery","Relay allowed fresh join; keeping Hook and rebinding current game; old Relay replay data discarded");
                        } else {
                            log("INFO","relay recovery","original session resumed; replaying unacknowledged records");
                        }
                        // 公网恢复不能清除或延长本地 IPC 的独立恢复窗口。
                        if !local_failure {
                            if hook.as_ref().is_some_and(|h| h.acknowledged) {
                                status(state, Phase::Ready, crate::text!("服务器已连上，本机游戏仍接入。请确认画面是否继续。", "Server connected. Local game still attached. Check whether play continues."));
                            } else if hook.is_some() || pending.is_some() {
                                status(state, Phase::Attaching, crate::text!("服务器已连上，正在恢复本机游戏接入。", "Server connected. Restoring local game access."));
                            } else if status_supported {
                                status(state, Phase::WaitingForGame, crate::text!("已连接，请从 Steam 启动游戏", "Connected. Start the game from Steam"));
                            } else {
                                status(state, Phase::Connecting, crate::text!("已连接，正在等待成员状态…", "Connected. Waiting for member status…"));
                            }
                        }
                    }
                    event = network.events.recv(), if relay_recovery.is_none() => {
                        match event {
                            Some(NetworkEvent::Tcp(Message::Members(members))) => {
                                note(NetworkNote::Members(members.len(), members.iter().filter(|p| p.steam_id != 0).count()));
                                peers = members;
                                // 原会话可能先重放旧成员屏障。仍按原顺序交给下游，但本机观测不能把
                                // 已退出游戏的通路重新算到当前窗口，也不能在旧代上启动新探测。
                                let current_binding = hook.as_ref().is_some_and(|h| h.ready && peers.iter().any(|p|
                                    p.client_id == network.client_id && p.steam_id == h.steam_id && p.epoch == h.epoch
                                ));
                                network.diagnostics.members(network.client_id, if current_binding { &peers } else { &[] });
                                // 路径只标记成员编号，须与包含游戏代次的成员列表同时发布。
                                let paths = network.diagnostics.snapshot(std::time::Instant::now());
                                change(state, |s| {
                                    s.path_diagnostics = paths;
                                    let old = std::mem::take(&mut s.peers);
                                    s.peers = peers.iter().map(|p| {
                                        let is_self = p.client_id == network.client_id;
                                        let (steam_id, game_epoch) = if is_self && !current_binding { (0, 0) } else { (p.steam_id, p.epoch) };
                                        let previous = old.iter().find(|old| old.client_id == p.client_id && old.game_epoch == game_epoch);
                                        PeerInfo { client_id:p.client_id, game_epoch, steam_id, ready:steam_id != 0, is_self,
                                            status:previous.and_then(|p| p.status.clone()), status_updated:previous.and_then(|p| p.status_updated) }
                                    }).collect();
                                    s.routes = s.peers.iter().filter(|p| !p.is_self).map(|p| MemberRoute {
                                        client_id: p.client_id, kind: RouteKind::Legacy, ready: p.ready, allowed: false,
                                        note: crate::text!("原服务器不支持新版逐对投递和直连。", "Legacy server: no pair delivery or direct paths.").into(),
                                    }).collect();
                                });
                                if let Some(h) = hook.as_mut() {
                                    let was_bound = h.bound;
                                    h.bound = current_binding;
                                    if h.bound && !was_bound { network.udp_bound = false; network.bind_udp().await?; }
                                    if h.bound {
                                        legacy.bound(h, &peers)?;
                                        if !h.acknowledged {
                                            if !matches!(h.writer.send(Message::IpcReady)?, netburrow_protocol::local::Admission::Queued) {
                                                return Err(io::Error::other("IPC readiness barrier rejected"));
                                            }
                                            h.acknowledged = true;
                                            status(state, Phase::Ready, crate::text!("本机游戏已接入。等好友也接入后，再在游戏中邀请。", "Your game is connected. Once your friends are connected too, invite them in-game."));
                                        }
                                    }
                                    if !h.bound && h.acknowledged { return Err(io::Error::other("Relay unbound current game")); }
                                }
                            }
                            Some(NetworkEvent::Tcp(Message::Statuses(reports))) => {
                                if !status_supported && hook.is_none() && pending.is_none()
                                    && !matches!(state.lock().unwrap_or_else(|p| p.into_inner()).phase, Phase::RestartRequired | Phase::Failed)
                                {
                                    if seen.is_empty() {
                                        status(state, Phase::WaitingForGame, crate::text!("已连接，请从 Steam 启动游戏", "Connected. Start the game from Steam"));
                                    } else {
                                        status(state, Phase::RestartRequired, crate::text!("游戏已在运行，请退出后从 Steam 重开", "Game is already running. Exit and restart it from Steam"));
                                    }
                                }
                                status_supported = true;
                                change(state, |s| apply_statuses(&mut s.peers, &reports));
                            }
                            Some(NetworkEvent::Tcp(Message::DiagnosticsPeers(members))) => network.diagnostics.capabilities(members),
                            Some(NetworkEvent::Tcp(Message::RecoveryOffer(key))) => {
                                network.resume_key = Some(key);
                                change(state, |s| {
                                    s.relay_recovery_negotiated = true;
                                    s.fast_resume_negotiated = network.fast_resume;
                                });
                                log("INFO", "relay recovery", "original session recovery negotiated");
                            }
                            Some(NetworkEvent::Tcp(Message::PeerProbe(probe))) => {
                                if let Some(reply) = network.diagnostics.probe(probe, std::time::Instant::now()) { network.send(&Message::PeerProbe(reply)).await?; }
                            }
                            Some(NetworkEvent::Tcp(Message::Data(packet))) => {
                                network.diagnostics.receive(&packet, false);
                                legacy.incoming(packet, false, &mut hook)?;
                            }
                            Some(NetworkEvent::Udp(packet)) => {
                                network.diagnostics.receive(&packet, true);
                                legacy.incoming(packet, true, &mut hook)?;
                            }
                            Some(NetworkEvent::Tcp(Message::Pong(FAST_RESUME_OFFER))) => {
                                if !network.fast_resume {
                                    network.send(&Message::Ping(FAST_RESUME_ENABLE)).await?;
                                    network.fast_resume = true;
                                    change(state, |s| s.fast_resume_negotiated = s.relay_recovery_negotiated);
                                    log("INFO", "relay recovery", "fast handoff offered; opt-in sent");
                                }
                            }
                            Some(NetworkEvent::Tcp(Message::Pong(DIAGNOSTICS_PING | RECOVERY_PING | FAST_RESUME_PING | FAST_RESUME_ENABLE))) => {},
                            Some(NetworkEvent::Tcp(Message::Pong(sequence))) => {
                                let Some(ping) = heartbeats.reply(sequence, Instant::now()) else { continue; };
                                network.recovery_deadline = None;
                                let now = std::time::Instant::now();
                                let mut gap = None;
                                change(state, |s| {
                                    gap = s.last_pong_at.map(|t| now.saturating_duration_since(t).as_millis());
                                    s.ping_ms = Some(ping);
                                    s.last_pong_at = Some(now);
                                    s.recovery.round_trip(now);
                                    s.rtt_samples.push_back(ping);
                                    if s.rtt_samples.len() > 20 { s.rtt_samples.pop_front(); }
                                });
                                if ping >= 500 || gap.is_some_and(|ms| ms >= 2500) {
                                    note(NetworkNote::DelayedPong { rtt_ms: ping, gap_ms: gap });
                                }
                            }
                            Some(NetworkEvent::Tcp(Message::Ping(value))) => network.send(&Message::Pong(value)).await?,
                            Some(NetworkEvent::UdpBound) if network.udp.is_some() => { network.udp_bound = true; log("INFO", "udp", "endpoint bound; unreliable packets may use UDP"); }
                            Some(NetworkEvent::UdpBound)=>{},
                            Some(NetworkEvent::Tcp(Message::IpcPeerFault {peer,epoch})) => {
                                if let Some(epoch) = legacy.to_hook(peer, epoch) {
                                    if let Some(h)=hook.as_mut() { h.fail_peer(peer,epoch)?; }
                                }
                            }
                            Some(NetworkEvent::Tcp(Message::Error(reason))) if matches!(reason.as_str(), "target connection is slow" | "target connection closed") => {
                                log("WARN", "relay peer disconnected", relay_reason(&reason));
                                // Members is authoritative for peer cleanup; these errors carry no target identity.
                                let phase = state.lock().unwrap_or_else(|p| p.into_inner()).phase;
                                if matches!(phase, Phase::RestartRequired | Phase::Failed) { continue; }
                                status(state, phase, if reason == "target connection is slow" {
                                    crate::text!("对方因拥堵断开，本机仍在线；等待重新加入。", "Peer disconnected due to congestion. You are still online; waiting for them to rejoin.")
                                } else {
                                    crate::text!("对方已断开，本机仍在线；等待重新加入。", "Peer disconnected. You are still online; waiting for them to rejoin.")
                                });
                            }
                            Some(NetworkEvent::Tcp(Message::Error(reason))) if reason == "status reports are limited to once per second" => {
                                log("WARN", "relay status throttled", relay_reason(&reason));
                            }
                            Some(NetworkEvent::Tcp(Message::Error(reason))) => {
                                log("ERROR", "relay rejected", relay_reason(&reason));
                                if reason == "group is not allowed" {
                                    return Err(RelayFailure::GroupNotAllowed.error());
                                }
                                if !status_supported && (hook.is_none() || reason == "message is not accepted from a client") {
                                    return Err(RelayFailure::status_rejection(&reason).error());
                                }
                                status(state, Phase::Failed, if reason == "steam_id is already bound in this group" {
                                    crate::text!("同组存在重复 Steam 身份。关闭重复实例，重开游戏并重新连接。", "Duplicate Steam identity in this group. Close duplicate instances, restart the game, and reconnect.")
                                } else {
                                    crate::text!("服务器拒绝游戏数据。请查看日志，重开游戏并重新连接。", "Server rejected game data. Check the logs, restart the game, and reconnect.")
                                }); return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Relay rejected state"));
                            }
                            Some(NetworkEvent::Closed) | None => {
                                note(NetworkNote::Closed);
                                relay_recovery = Some(network.interrupt(
                                    &settings.server, stop, hook.as_ref(), RecoveryReason::Closed,
                                ).await?);
                            }
                            Some(NetworkEvent::Fault(e))=>{
                                note(NetworkNote::ReadFault(e.kind(), e.raw_os_error()));
                                if !recoverable(&e){return Err(RelayFailure::response_error(e));}
                                relay_recovery = Some(network.interrupt(
                                    &settings.server, stop, hook.as_ref(), RecoveryReason::Read,
                                ).await?);
                            }
                            _ => return Err(RelayFailure::Protocol.error()),
                        }
                    }
                    incoming = listener.accept() => {
                        let (socket, address) = incoming?;
                        if !address.ip().is_loopback() || candidate.is_some() || ipc_recovery.is_some() { continue; }
                        if let Some(h)=hook.as_mut() {
                            if h.recovering_since.is_some() {
                                ipc_recovery = Some((h.epoch, tokio::spawn(Hook::resume_candidate(
                                    socket, h.pid, h.nonce, h.steam_id, h.epoch, h.writer.session.clone(),
                                ))));
                            }
                            continue;
                        }
                        if let Some(p) = pending.as_ref() {
                            let (pid,nonce,epoch)=(p.game.pid,p.nonce,p.epoch);
                            candidate=Some(tokio::spawn(Hook::accept(socket,pid,nonce,epoch,network.incoming_budget.clone(),network.outgoing_budget.clone())));
                        }
                    }
                    accepted = async { match candidate.as_mut() {Some(task)=>Some(task.await),None=>std::future::pending().await} } => {
                            candidate=None;
                            if let Some(Ok(Ok(mut h))) = accepted {
                                if hook.is_some() || pending.as_ref().is_none_or(|p|p.epoch!=h.epoch) {continue;}
                            log("INFO", "ipc", "Hook hello verified; waiting for game readiness");
                                h.received_base=state.lock().unwrap_or_else(|p|p.into_inner()).received;
                                h.udp_received_base=state.lock().unwrap_or_else(|p|p.into_inner()).udp_received;
                            legacy = legacy::Projection::default();
                                change(state, Snapshot::clear_game);
                                hook = Some(h);
                            } else {
                                log("WARN", "ipc hello rejected", "identity/capability verification failed; use the complete client package");
                                if let Some(Ok(Err(error)))=accepted {
                                    if error.kind()==io::ErrorKind::Unsupported {
                                        pending=None;
                                        status(state,Phase::RestartRequired,crate::text!("客户端与 Hook 版本不匹配。请完整解压同一版本并重开游戏；服务器连接保持", "Client and Hook versions differ. Extract the same release and restart the game; server connection retained"));
                                    }
                                }
                            }
                    }
                    recovered=async {match ipc_recovery.as_mut(){Some((epoch, task))=>(*epoch, task.await),None=>std::future::pending().await}}=>{
                        ipc_recovery=None;
                        if let (epoch, Ok(Ok(socket))) = recovered
                            && let Some(h) = hook.as_mut().filter(|h| h.epoch == epoch
                                && h.recovering_since.is_some_and(|t| t.elapsed() < Duration::from_secs(3)))
                        {
                            h.finish_resume(socket);
                            change(state, |s| { s.clear_hook_health(); s.ipc_recovering = false; s.ipc_recoveries += 1; });
                            log("INFO","ipc recovery","original Hook session resumed");
                        }
                    }
                    message = async { match hook.as_mut() { Some(h) if h.recovering_since.is_none() => h.input.recv().await, _ => std::future::pending().await } } => {
                        match message {
                            Some(Ok(Message::IpcReady)) => {
                                log("INFO", "hook ready", "received adapter readiness; awaiting/confirming Relay binding");
                                if let Some(h) = hook.as_mut() && !h.ready {
                                    // 即使旧 Relay 会立即公布绑定，也只能在本机可收后才请求公布。
                                    h.ready = true;
                                    network.send(&Message::Bind { steam_id: h.steam_id, epoch: h.epoch }).await?;
                                    legacy.waiting_for_bind();
                                }
                            }
                            Some(Ok(Message::Data(mut packet))) => {
                                if let Some(h) = hook.as_ref() {
                                    if h.acknowledged && !h.failed.contains(&(packet.to,packet.target_epoch)) && packet.from == h.steam_id && packet.source_epoch == h.epoch
                                        && let Some(epoch) = legacy.to_wire(packet.to, packet.target_epoch) {
                                        packet.target_epoch = epoch;
                                        network.packet(packet).await?;
                                    }
                                }
                            }
                            Some(Ok(Message::IpcHealth(mut health))) => {
                                health.peers.retain_mut(|item| {
                                    let Some(epoch) = legacy.to_wire(item.peer, item.epoch) else { return false };
                                    item.epoch = epoch;
                                    true
                                });
                                let now = std::time::Instant::now();
                                change(state, |s| {
                                    if let Some(previous_at) = s.hook_health_at
                                        && s.hook_health.as_ref().is_some_and(|previous| health.consumed > previous.consumed)
                                    {
                                        s.recovery.game_consumed(previous_at, now);
                                    }
                                    s.hook_health = Some(health);
                                    s.hook_health_at = Some(now);
                                });
                            }
                            Some(Ok(Message::IpcPeerFault {peer,epoch})) => {
                                if let Some(wire_epoch) = legacy.to_wire(peer, epoch) {
                                    if let Some(h)=hook.as_mut() {h.fail_peer(peer,epoch)?;}
                                    network.writer.queue.fail_peer(peer,wire_epoch);
                                    network.events.tcp.fail_peer(peer,wire_epoch);
                                    network.events.udp.fail_peer(peer,wire_epoch);
                                    log("WARN","peer fault","one peer session failed; other peers and Relay remain active");
                                }
                            }
                            Some(Ok(Message::Diagnostic(_))) => log("INFO", "hook", "component diagnostic received"),
                            Some(Ok(Message::Ping(value))) => { if let Some(h) = hook.as_mut() { h.send(&Message::Pong(value)).await?; } }
                            ended @ (Some(Ok(Message::Stop)) | Some(Err(_)) | None) => {
                                let recover=match &ended {Some(Ok(Message::Stop))=>false,Some(Err(e))=>recoverable(e),_=>true};
                                if let Some(Err(error)) = ended { log("ERROR", "ipc disconnected", &format!("kind={:?}", error.kind())); }
                                else { log("INFO", "ipc disconnected", "Hook stopped or reader channel closed"); }
                                if recover {
                                    network.sample(hook.as_ref());
                                    if let Some(h) = hook.as_mut() { h.interrupt(state).await; }
                                    log("WARN","ipc recovery","waiting up to 3s for original Hook to reconnect");
                                }
                                else {disconnect_hook(&mut hook, &mut pending, network).await;status(state, Phase::RestartRequired, crate::text!("游戏接入已停止，请重开游戏", "Game connection stopped. Restart the game"));}
                            }
                            _ => return Err(io::Error::other("unexpected Hook message")),
                        }
                    }
                    _ = clock.tick() => {
                        let tick = std::time::Instant::now();
                        network.metrics.tick(previous_tick, tick);
                        previous_tick = tick;
                        network.sample(hook.as_ref());
                        if !network.recovering {
                            for probe in network.diagnostics.tick(std::time::Instant::now()) { network.send(&Message::PeerProbe(probe)).await?; }
                            let paths = network.diagnostics.snapshot(std::time::Instant::now());
                            change(state, |s| s.path_diagnostics = paths);
                        }
                        if relay_recovery.is_none() {
                            if let Err(e)=network.writer.check() {
                                note(NetworkNote::WriteFault(e.kind(), e.raw_os_error()));
                                if !recoverable(&e){return Err(e);}
                                relay_recovery = Some(network.interrupt(
                                    &settings.server, stop, hook.as_ref(), RecoveryReason::Write,
                                ).await?);
                            }
                        }
                        while let Some((peer,epoch))=network.writer.queue.fault() {
                            if let Some(h) = hook.as_mut() && let Some(epoch) = legacy.to_hook(peer, epoch) {
                                h.fail_peer(peer, epoch)?;
                            }
                        }
                        let ipc_error=hook.as_ref().filter(|h|h.recovering_since.is_none()).and_then(|h|h.writer.check().err().or_else(||(h.input.age()>=IPC_TIMEOUT).then(||io::Error::new(io::ErrorKind::TimedOut,"IPC liveness deadline"))));
                        if let Some(error)=ipc_error {
                            log("ERROR","ipc interrupted",&format!("kind={:?}", error.kind()));
                            if recoverable(&error) {if let Some(h)=hook.as_mut(){h.interrupt(state).await;}}
                            else {disconnect_hook(&mut hook,&mut pending,network).await;status(state,Phase::RestartRequired,crate::text!("游戏接入无法恢复，请重开游戏", "Game connection cannot recover. Restart the game"));}
                        }
                        if hook.as_ref().is_some_and(|h|h.recovering_since.is_some_and(|t|t.elapsed()>=Duration::from_secs(3))) {
                            if let Some((_, task))=ipc_recovery.take(){task.abort();}
                            disconnect_hook(&mut hook,&mut pending,network).await;
                            status(state,Phase::RestartRequired,crate::text!("本地连接恢复超时，请重开游戏", "Local connection recovery timed out. Restart the game"));
                        }
                        if let Some(h)=hook.as_mut() {
                            while let Some((peer,epoch))=h.writer.queue.fault() {h.fail_peer(peer,epoch)?;}
                            change(state,|s| {s.received=h.received_base+h.writer.count();s.udp_received=h.udp_received_base+h.writer.udp_count();s.ipc_recovering=h.recovering_since.is_some();s.ipc_slow=s.ipc_recovering || h.input.age()>=IPC_WARNING || h.writer.slow();s.peer_faults=h.failed.len() as u64;});
                        } else {
                            change(state, Snapshot::clear_game);
                        }
                        change(state,|s|{s.sent=sent_base+network.writer.count()+network.udp_written;s.udp_sent=udp_base+network.udp_written;});
                        if last_report.elapsed() >= Duration::from_secs(3) {
                            let report = {
                                let s = state.lock().unwrap_or_else(|p| p.into_inner());
                                let phase = if s.ipc_recovering && s.phase == Phase::Ready { Phase::Attaching } else { s.phase };
                                MemberStatus { name:settings.display_name.trim().to_owned(), phase:phase_code(phase),
                                    ping_ms:s.ping_ms.map(|ms| ms.min(u32::MAX as u64 - 1) as u32),
                                    transport:if settings.transport == Transport::Tcp { 0 } else if network.udp_bound { 2 } else { 1 },
                                    sent:s.sent, received:s.received }
                            };
                            network.send(&Message::Status(report)).await?;
                            last_report = Instant::now();
                        }
                        if last_stats.elapsed() >= Duration::from_secs(10) {
                            let drops=network.events.tcp.dropped()+network.events.udp.dropped()+network.writer.queue.dropped()+hook.as_ref().map_or(0,|h|h.input.dropped()+h.writer.queue.dropped());
                            super::client_log::periodic(state, network.udp_bound, drops);
                            last_stats = Instant::now();
                        }
                        if relay_recovery.is_none() && heartbeats.last_reply.elapsed() > Duration::from_secs(15) {
                            note(NetworkNote::HeartbeatTimeout(heartbeats.last_reply.elapsed().as_millis()));
                            change(state, |s| s.heartbeat_timeouts += 1);
                            relay_recovery = Some(network.interrupt(
                                &settings.server, stop, hook.as_ref(), RecoveryReason::Heartbeat,
                            ).await?);
                        }
                        if relay_recovery.is_none() && last_ping.elapsed() >= Duration::from_secs(1) {
                            last_ping = Instant::now();
                            network.send(&heartbeats.request(last_ping)).await?;
                            if settings.transport == Transport::Udp && !network.udp_bound { network.bind_udp().await?; }
                        }
                        // Confirm the Relay extension before attaching a game to an old server.
                        if !status_supported {
                            if relay_recovery.is_none() && status_since.elapsed() > Duration::from_secs(10) {
                                return Err(RelayFailure::StatusUnconfirmed.error());
                            }
                            continue;
                        }
                        #[cfg(target_os = "macos")]
                    if let Err(error) = source.check() {
                            status(state, Phase::Failed, error);
                            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "CrossOver observer failed"));
                        }
                        let mut games=Vec::new();
                        if pending.is_none() {
                            if discovery.as_ref().is_some_and(|task|task.is_finished()) {
                                match discovery.take().unwrap().await {
                                    Ok(Ok(found))=> {games=found;seen.retain(|key|games.iter().any(|p|(p.pid,p.created)==*key));},
                                    _=>log("WARN","process discovery","process enumeration temporarily unavailable"),
                                }
                            }
                            if discovery.is_none() && Instant::now()>=next_discovery {let source=source.clone();discovery=Some(tokio::task::spawn_blocking(move||source.find()));next_discovery=Instant::now()+Duration::from_secs(1);}
                        }
                        if let Some(p) = pending.as_mut() {
                            #[cfg(target_os = "macos")]
                            if let Some(error) = p.process_monitor.helper_error() {
                                disconnect_hook(&mut hook, &mut pending, network).await;
                                status(state, Phase::RestartRequired, error);
                                continue;
                            }
                            let process_state=*p.monitor.borrow();
                            let unknown=matches!(process_state,ProcessState::Unknown(_));
                            let mut changed = false;
                            change(state, |s| {
                                changed = s.process_unknown != unknown;
                                s.process_unknown = unknown;
                            });
                            if changed { super::client_log::process_state(process_state); }
                            if process_state==ProcessState::Exited {
                                disconnect_hook(&mut hook, &mut pending, network).await;
                                status(state, Phase::WaitingForGame, crate::text!("游戏已退出，等待从 Steam 启动", "Game exited. Start it again from Steam"));
                                continue;
                            }
                            #[cfg(windows)]
                            if let Some(child) = p.helper.as_mut() {
                                if let Some(exit) = child.try_wait()? {
                                    log("INFO", "helper exit", &format!("code={:?} elapsed_ms={}", exit.code(), p.since.elapsed().as_millis()));
                                    p.helper = None;
                                    if !exit.success() {
                                    log("ERROR", "helper", "game helper reported a failure; see local component diagnostics");
                                        disconnect_hook(&mut hook, &mut pending, network).await;
                                        status(state, Phase::RestartRequired, crate::text!("Hook 加载失败。请完整解压程序、检查安全软件拦截及日志，再从 Steam 重开游戏。", "Hook failed to load. Extract the complete package, check security software and logs, then restart the game from Steam."));
                                        continue;
                                    }
                                }
                            }
                        if relay_recovery.is_none() && hook.as_ref().is_some_and(|h| h.ready && !h.bound) && legacy.timed_out() {
                            disconnect_hook(&mut hook, &mut pending, network).await;
                            status(state, Phase::RestartRequired, crate::text!("旧服务器未确认本次游戏绑定，请检查服务器并重开游戏。", "The legacy server did not confirm this game binding. Check the server and restart the game."));
                        } else if p.since.elapsed() > Duration::from_secs(35) && !hook.as_ref().is_some_and(|h| h.ready) {
                                disconnect_hook(&mut hook, &mut pending, network).await;
                                status(state, Phase::RestartRequired, crate::text!("游戏接入超时。请确认使用受支持的忏悔+版本，查看日志并从 Steam 重开。", "Game connection timed out. Check that your Repentance+ version is supported, review the logs, and restart from Steam."));
                            }
                        } else if games.len() > 1 {
                            status(state, Phase::RestartRequired, crate::text!("检测到多个游戏进程，请仅保留一个并重开", "Multiple game processes found. Keep one instance and restart it"));
                        } else if let Some(game) = games.into_iter().next() {
                            let key = (game.pid, game.created);
                            if !seen.contains(&key) {
                                seen.insert(key);
                                match launch(game, source, port) {
                                    Ok(value) => { pending = Some(value); status(state, Phase::Attaching, crate::text!("已检测到游戏，正在接入…", "Game detected. Connecting…")); }
                                    Err(error) => { log("ERROR", "helper launch", &format!("kind={:?}", error.kind())); status(state, Phase::RestartRequired, crate::text!("无法启动注入器，请检查文件权限并重开游戏", "Cannot start the injector. Check file permissions and restart the game")); },
                                }
                            }
                        } else if seen.is_empty() && hook.is_none() {
                            status(state, Phase::WaitingForGame, crate::text!("已连接，请从 Steam 启动游戏", "Connected. Start the game from Steam"));
                        }
                    }
                }
            }
        }.await;
        if let Some(task) = candidate {
            task.abort();
        }
        if let Some(task) = discovery {
            task.abort();
        }
        if let Some(task) = relay_recovery {
            task.abort();
            // 恢复工作会发布可达性，结束后才能固定终态，不能让迟到的等待答复盖过用户停止。
            let _ = task.await;
        }
        if let Some((_, task)) = ipc_recovery { task.abort(); }
        let end = if *stop.borrow() || result.is_ok() {
            RecoveryEnd::Cancelled
        } else if network.recovery_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            RecoveryEnd::Exhausted
        } else {
            RecoveryEnd::Failed
        };
        change(state, |s| {
            let now = std::time::Instant::now();
            if result.is_err() && !*stop.borrow() && !s.relay_recovering && !s.recovery.awaiting_pong() {
                s.disconnects += 1;
                s.last_disconnect_at = Some(now);
            }
            s.recovery.finish(now, end);
        });
        if hook.is_none() { network.sample(None); }
        disconnect_hook(&mut hook, &mut pending, network).await;
        change(state, |s| { s.clear_game(); s.clear_relay(); });
        result
    }

    fn phase_code(phase: Phase) -> u8 {
        match phase {
            Phase::Connecting => 0,
            Phase::WaitingForGame => 1,
            Phase::Attaching => 2,
            Phase::Ready => 3,
            Phase::RestartRequired => 4,
            Phase::Failed => 5,
            Phase::Stopped => 6,
        }
    }

    fn apply_statuses(peers: &mut [PeerInfo], reports: &[PeerStatus]) {
        let now = std::time::Instant::now();
        for peer in peers {
            let report = reports
                .iter()
                .find(|r| r.client_id == peer.client_id && r.game_epoch == peer.game_epoch);
            peer.status = report.map(|r| r.status.clone());
            peer.status_updated =
                report.and_then(|r| now.checked_sub(Duration::from_millis(r.age_ms as u64)));
        }
    }

    fn relay_reason(reason: &str) -> &str {
        match reason {
            "steam_id and epoch must both be zero or nonzero"
            | "steam_id is already bound in this group"
            | "connection is not active"
            | "packet source, target, or epoch is invalid"
            | "packet source or epoch is invalid"
            | "UDP endpoint is not bound"
            | "target connection is slow"
            | "target connection closed"
            | "invalid TCP data"
            | "invalid UDP data"
            | "status reports are limited to once per second"
            | "Join is only valid during handshake"
            | "message is not accepted from a client" => reason,
            _ => "unrecognized server error (text omitted)",
        }
    }

    enum Handoff {
        Legacy { udp: bool },
        #[cfg(any(windows, target_os = "macos"))]
        Compatible,
        #[cfg(any(windows, target_os = "macos"))]
        Pair,
    }

    /// 调用方持有会话循环唯一的 &mut Hook。接纳结果与逐对水位在同一轮同步提交。
    fn admit_to_hook(
        mut packet: Packet,
        origin: Handoff,
        peers: &[Peer],
        hook: &mut Option<Hook>,
    ) -> crate::pairs::Acceptance {
        use crate::pairs::Acceptance;
        use netburrow_protocol::local::Admission;
        let Some(h) = hook.as_mut() else { return Acceptance::Expired; };
        if packet.to != h.steam_id || packet.target_epoch != h.epoch ||
            !peers.iter().any(|p| p.steam_id != 0 && p.steam_id == packet.from && p.epoch == packet.source_epoch)
        {
            return Acceptance::Expired;
        }
        if h.failed.contains(&(packet.from, packet.source_epoch)) { return Acceptance::Failed; }
        if !h.acknowledged { return Acceptance::Deferred; }
        packet.delivery = None;
        let result = match origin {
            Handoff::Legacy { udp } => h.writer.send_data(Message::Data(packet), udp).map(Some),
            #[cfg(any(windows, target_os = "macos"))]
            Handoff::Compatible => h.writer.stage_compat(packet).map(Some),
            #[cfg(any(windows, target_os = "macos"))]
            Handoff::Pair => {
                if h.recovering_since.is_some() || h.writer.check().is_err() {
                    return Acceptance::Deferred;
                }
                h.writer.stage(packet)
            }
        };
        match result {
            Ok(Some(Admission::Queued)) => Acceptance::Queued,
            Ok(Some(Admission::Dropped)) => Acceptance::Dropped,
            Ok(Some(Admission::PeerFailed(peer, epoch))) => {
                let _ = h.fail_peer(peer, epoch);
                Acceptance::Failed
            }
            Ok(None) => Acceptance::Deferred,
            Err(error) => {
                let transient = recoverable(&error);
                h.writer.report_failure(error);
                if transient { Acceptance::Deferred } else { Acceptance::Failed }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use netburrow_relay::{AllowedGroups, Config, spawn};

        #[tokio::test]
        async fn relay_resume_rejection_retries_until_cancelled_without_joining() {
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address=listener.local_addr().unwrap().to_string();
            let (retried, retry_seen)=tokio::sync::oneshot::channel();
            let server=tokio::spawn(async move {
                let (mut socket,_)=listener.accept().await.unwrap();
                assert!(matches!(read(&mut socket).await.unwrap(),Message::Join {..}));
                write(&mut socket,&Message::Welcome {client_id:7,udp_token:[0;16]}).await.unwrap();
                for _ in 0..2 {
                    let (mut retry,_)=listener.accept().await.unwrap();
                    assert!(matches!(read(&mut retry).await.unwrap(),Message::Resume {client_id:7,..}),"generic rejection must not permit Join");
                    write(&mut retry,&Message::Error("session resume rejected".into())).await.unwrap();
                }
                let _=retried.send(());
                std::future::pending::<()>().await;
            });
            let mut network=Network::connect(&address,[9;32],Transport::Tcp).await.unwrap();
            network.resume_key=Some([7;16]);
            let (stop,stopped)=watch::channel(false);
            let recovery=network.begin_resume(address,stopped).await.unwrap();
            timeout(Duration::from_secs(2),retry_seen).await.expect("rejection ended recovery instead of retrying").unwrap();
            assert!(!recovery.is_finished());
            stop.send(true).unwrap();
            let outcome=timeout(Duration::from_secs(1),recovery).await.unwrap().unwrap();
            assert!(matches!(outcome,Err(e) if e.kind()==io::ErrorKind::Interrupted));
            server.abort();
        }

        #[tokio::test]
        async fn relay_resume_rejection_can_later_resume_original_session() {
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address=listener.local_addr().unwrap().to_string();
            let server=tokio::spawn(async move {
                let (mut socket,_)=listener.accept().await.unwrap();
                assert!(matches!(read(&mut socket).await.unwrap(),Message::Join {..}));
                write(&mut socket,&Message::Welcome {client_id:7,udp_token:[0;16]}).await.unwrap();
                let (mut retry,_)=listener.accept().await.unwrap();
                assert!(matches!(read(&mut retry).await.unwrap(),Message::Resume {client_id:7,..}));
                write(&mut retry,&Message::Error("session resume rejected".into())).await.unwrap();
                let (mut retry,_)=listener.accept().await.unwrap();
                assert!(matches!(read(&mut retry).await.unwrap(),Message::Resume {client_id:7,..}));
                write(&mut retry,&Message::Resumed {client_id:7,received:0}).await.unwrap();
                assert_eq!(read(&mut retry).await.unwrap(),Message::Ping(42));
                write(&mut retry,&Message::Pong(42)).await.unwrap();
                std::future::pending::<()>().await;
            });
            let mut network=Network::connect(&address,[9;32],Transport::Tcp).await.unwrap();
            network.resume_key=Some([7;16]);
            let (_stop,stopped)=watch::channel(false);
            let recovery=network.begin_resume(address,stopped).await.unwrap();
            let recovery=timeout(Duration::from_secs(2),recovery).await.unwrap().unwrap().unwrap();
            assert!(!network.finish_recovery(recovery,&mut None).await.unwrap());
            assert_eq!(network.client_id,7);
            network.send(&Message::Ping(42)).await.unwrap();
            assert!(matches!(timeout(Duration::from_secs(1),network.events.recv()).await.unwrap(),Some(NetworkEvent::Tcp(Message::Pong(42)))));
            server.abort();
        }

        #[tokio::test]
        async fn relay_fresh_join_keeps_hook_identity_and_discards_old_replay() {
            let config=Config {bind:"127.0.0.1:0".parse().unwrap(),allowed_groups:AllowedGroups::parse(&format!("NB1-{}","09".repeat(32))).unwrap(),..Config::default()};
            let relay=spawn(config.clone()).await.unwrap();
            let address=relay.local_addr();
            let mut network=Network::connect(&address.to_string(),[9;32],Transport::Tcp).await.unwrap();
            network.send(&Message::Bind {steam_id:101,epoch:1001}).await.unwrap();
            wait_member(&mut network,101,1001).await;
            network.send(&Message::Ping(netburrow_protocol::RECOVERY_PING)).await.unwrap();
            timeout(Duration::from_secs(2),async {
                loop {if let Some(NetworkEvent::Tcp(Message::RecoveryOffer(key)))=network.events.recv().await {network.resume_key=Some(key);break;}}
            }).await.unwrap();
            // Model an attached game with a live IPC socket throughout Relay restart.
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut game=TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (socket,_)=listener.accept().await.unwrap();
            write(&mut game,&Message::IpcHelloV2 {nonce:[7;16],pid:42,steam_id:101,epoch:1001,capabilities:IPC_CAPABILITIES}).await.unwrap();
            let mut hook=Some(Hook::accept(socket,42,[7;16],1001,network.incoming_budget.clone(),network.outgoing_budget.clone()).await.unwrap());
            assert_eq!(read(&mut game).await.unwrap(),Message::IpcAccepted(IPC_CAPABILITIES));
            {let h=hook.as_mut().unwrap();h.ready=true;h.bound=true;h.acknowledged=true;h.failed.insert((303,3003));}
            relay.shutdown().await.unwrap();
            // This old record must not be sent to a fresh Relay with a new receive watermark.
            network.writer.session.window.lock().unwrap().retain(encode(&Message::Bind {steam_id:999,epoch:9999}).unwrap()).unwrap();
            let relay=spawn(Config {bind:address,..config}).await.unwrap();
            let (_stop,stopped)=watch::channel(false);
            let recovery=network.begin_resume(address.to_string(),stopped).await.unwrap();
            let recovery=timeout(Duration::from_secs(3),recovery).await.unwrap().unwrap().unwrap();
            assert!(network.finish_recovery(recovery,&mut hook).await.unwrap());
            assert_eq!(network.writer.session.window.lock().unwrap().pending_len(),0);
            let h=hook.as_ref().unwrap();
            assert_eq!((h.pid,h.steam_id,h.epoch),(42,101,1001));
            assert!(h.ready && !h.bound && !h.acknowledged);
            assert!(h.failed.contains(&(303,3003)));
            assert_eq!(network.writer.queue.post(Message::Data(packet(101,303,1001,3003,2))).unwrap(),netburrow_protocol::local::Admission::Dropped);
            wait_member(&mut network,101,1001).await;
            let mut peer=Network::connect(&address.to_string(),[9;32],Transport::Tcp).await.unwrap();
            peer.send(&Message::Bind {steam_id:202,epoch:2002}).await.unwrap();
            wait_member(&mut network,202,2002).await;
            wait_member(&mut peer,101,1001).await;
            network.packet(packet(101,202,1001,2002,2)).await.unwrap();
            assert_eq!(wait_packet(&mut peer,false).await.from,101);
            // The same local socket remains usable; no Stop or new injection occurred.
            hook.as_mut().unwrap().send(&Message::Pong(42)).await.unwrap();
            assert_eq!(read(&mut game).await.unwrap(),Message::Pong(42));
            drop(network);drop(peer);drop(hook);relay.shutdown().await.unwrap();
        }

        #[tokio::test]
        async fn relay_fresh_join_restarts_member_status_timeout() {
            for sends_status in [true, false] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = listener.local_addr().unwrap().to_string();
                let (stop, mut stopped) = watch::channel(false);
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    assert!(matches!(read(&mut socket).await.unwrap(), Message::Join { .. }));
                    write(&mut socket, &Message::Welcome { client_id: 7, udp_token: [0; 16] }).await.unwrap();
                    write(&mut socket, &Message::Statuses(vec![])).await.unwrap();
                    write(&mut socket, &Message::RecoveryOffer([7; 16])).await.unwrap();
                    // Keep the original connection alive beyond its ten-second handshake budget.
                    let disconnect_at = Instant::now() + Duration::from_secs(11);
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep_until(disconnect_at) => break,
                            message = read(&mut socket) => {
                                if let Message::Ping(n) = message.unwrap() {
                                    write(&mut socket, &Message::Pong(n)).await.unwrap();
                                }
                            }
                        }
                    }
                    drop(socket);
                    let (mut retry, _) = listener.accept().await.unwrap();
                    assert!(matches!(read(&mut retry).await.unwrap(), Message::Resume { .. }));
                    write(&mut retry, &Message::Error(netburrow_protocol::RESUME_REJOIN_ALLOWED.into())).await.unwrap();
                    drop(retry);
                    let (mut socket, _) = listener.accept().await.unwrap();
                    assert!(matches!(read(&mut socket).await.unwrap(), Message::Join { .. }));
                    write(&mut socket, &Message::Welcome { client_id: 8, udp_token: [0; 16] }).await.unwrap();
                    let rejoined_at = Instant::now();
                    let mut status_sent = false;
                    loop {
                        match read(&mut socket).await.unwrap() {
                            Message::Ping(n) => {
                                if sends_status && rejoined_at.elapsed() >= Duration::from_secs(1) {
                                    if status_sent {
                                        stop.send(true).unwrap();
                                        std::future::pending::<()>().await;
                                    }
                                    // Delay status across several client timer ticks after rejoining.
                                    write(&mut socket, &Message::Statuses(vec![])).await.unwrap();
                                    status_sent = true;
                                }
                                write(&mut socket, &Message::Pong(n)).await.unwrap();
                            }
                            Message::Leave => return,
                            _ => {}
                        }
                    }
                });
                let mut network = Network::connect(&endpoint, [9; 32], Transport::Tcp).await.unwrap();
                let ipc = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let state = Arc::new(Mutex::new(Snapshot::default()));
                let settings = Settings { server: endpoint, ..Settings::default() };
                let started = Instant::now();
                let result = timeout(Duration::from_secs(26), connected(
                    &settings, &GameSource::NoGame,
                    &ipc, ipc.local_addr().unwrap().port(), &mut HashSet::new(),
                    &mut network, &mut stopped, &state,
                )).await.unwrap();
                server.abort();
                let _ = server.await;
                assert_eq!(state.lock().unwrap().relay_recoveries, 1);
                if sends_status {
                    result.expect("fresh join must allow time for delayed member status");
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
                    assert_eq!(error.to_string(), "Relay member status handshake timed out");
                    assert!(started.elapsed() >= Duration::from_secs(21), "fresh join must receive a new ten-second timeout");
                }
            }
        }

        #[tokio::test]
        async fn hook_resume_keeps_pending_frames_and_rejects_changed_identity() {
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut game=TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (server,_) = listener.accept().await.unwrap();
            write(&mut game,&Message::IpcHelloV2{nonce:[7;16],pid:42,steam_id:101,epoch:1001,capabilities:IPC_CAPABILITIES}).await.unwrap();
            let mut hook=Hook::accept(server,42,[7;16],1001,Budget::default(),Budget::default()).await.unwrap();
            assert_eq!(read(&mut game).await.unwrap(),Message::IpcAccepted(IPC_CAPABILITIES));
            let expected=Message::Data(packet(202,101,2002,1001,2));
            hook.send(&expected).await.unwrap();
            let Message::SessionFrame{sequence,body}=read(&mut game).await.unwrap() else{panic!("expected reliable IPC envelope");};
            assert_eq!(netburrow_protocol::decode_session_body(&body).unwrap(),expected);
            hook.begin_resume().await;drop(game);
            let mut bad=TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();let(server,_)=listener.accept().await.unwrap();
            write(&mut bad,&Message::IpcResume{nonce:[8;16],pid:42,steam_id:101,epoch:1001,received:0}).await.unwrap();
            assert!(Hook::resume_candidate(server,42,[7;16],101,1001,hook.writer.session.clone()).await.is_err());
            let mut game=TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();let(server,_)=listener.accept().await.unwrap();
            write(&mut game,&Message::IpcResume{nonce:[7;16],pid:42,steam_id:101,epoch:1001,received:0}).await.unwrap();
            let server=Hook::resume_candidate(server,42,[7;16],101,1001,hook.writer.session.clone()).await.unwrap();
            assert_eq!(read(&mut game).await.unwrap(),Message::SessionAck(0));hook.finish_resume(server);
            assert_eq!(read(&mut game).await.unwrap(),Message::SessionFrame{sequence,body});
            write(&mut game,&Message::SessionAck(sequence)).await.unwrap();
            timeout(Duration::from_secs(1),async{while hook.writer.session.window.lock().unwrap().pending_len()!=0 {tokio::task::yield_now().await;}}).await.unwrap();
            assert!(hook.recovering_since.is_none());
        }

        #[tokio::test]
        async fn relay_resume_trims_address_and_preserves_identity_and_reliable_data() {
            let relay=spawn(Config{bind:"127.0.0.1:0".parse().unwrap(),allowed_groups:AllowedGroups::parse(&format!("NB1-{}", "09".repeat(32))).unwrap(),..Config::default()}).await.unwrap();
            let address=relay.local_addr().to_string();
            let mut a=Network::connect(&address,[9;32],Transport::Tcp).await.unwrap();
            let mut b=Network::connect(&address,[9;32],Transport::Tcp).await.unwrap();
            a.send(&Message::Bind{steam_id:101,epoch:1001}).await.unwrap();
            b.send(&Message::Bind{steam_id:202,epoch:2002}).await.unwrap();
            wait_member(&mut a,202,2002).await;wait_member(&mut b,101,1001).await;
            for n in [&mut a,&mut b] {
                // Startup queues both negotiations and a heartbeat without yielding.
                n.send(&Message::Ping(netburrow_protocol::DIAGNOSTICS_PING)).await.unwrap();
                n.send(&Message::Ping(netburrow_protocol::RECOVERY_PING)).await.unwrap();
                n.send(&Message::Ping(123)).await.unwrap();
                let mut diagnostics = false;
                let mut heartbeat = false;
                timeout(Duration::from_secs(2), async {
                    while !diagnostics || !heartbeat || n.resume_key.is_none() {
                        match n.events.recv().await {
                            Some(NetworkEvent::Tcp(Message::RecoveryOffer(key))) => n.resume_key = Some(key),
                            Some(NetworkEvent::Tcp(Message::DiagnosticsPeers(peers))) => diagnostics = peers.contains(&n.client_id),
                            Some(NetworkEvent::Tcp(Message::Pong(123))) => heartbeat = true,
                            _ => {}
                        }
                    }
                }).await.expect("startup lost a capability negotiation or heartbeat");
            }
            let original_id=a.client_id;
            // Lose ACKs without losing the application's outbound reliable frames.
            a.tasks[0].abort();
            for i in 0..8 {let mut p=packet(101,202,1001,2002,2);p.payload=vec![i];a.packet(p).await.unwrap();}
            for i in 0..8 {assert_eq!(wait_packet(&mut b,false).await.payload,vec![i]);}
            assert!(a.writer.session.window.lock().unwrap().pending_len()>0);
            let (_stop,stopped)=watch::channel(false);
            // Settings validation and the initial connection accept surrounding whitespace.
            let recovery=a.begin_resume(format!(" \t{address}\r\n"),stopped).await.unwrap();
            for _ in 0..256 {a.send(&Message::Ping(123)).await.unwrap();}
            // The source can keep accepting game data while its connection is being restored.
            for i in 8..16 {let mut p=packet(101,202,1001,2002,3);p.payload=vec![i];a.packet(p).await.unwrap();}
            let mut incoming=packet(202,101,2002,1001,2);incoming.payload=b"during recovery".to_vec();
            b.packet(incoming.clone()).await.unwrap();
            let RelayRecovery::Resumed(socket,received)=timeout(Duration::from_secs(3),recovery).await.unwrap().unwrap().unwrap() else {panic!("expected original session");};
            a.finish_resume(socket,received).unwrap();
            assert_eq!(a.client_id,original_id);
            for i in 8..16 {assert_eq!(wait_packet(&mut b,false).await.payload,vec![i]);}
            assert_eq!(wait_packet(&mut a,false).await,incoming);
            // A control reply after all frames proves no replay duplicate is left in the data queue.
            b.send(&Message::Ping(987654)).await.unwrap();
            timeout(Duration::from_secs(2),async{loop{match b.events.recv().await{Some(NetworkEvent::Tcp(Message::Data(_)))=>panic!("duplicate delivered"),Some(NetworkEvent::Tcp(Message::Pong(987654)))=>break,_=>{}}}}).await.unwrap();
            drop(a);drop(b);relay.shutdown().await.unwrap();
        }

        use tokio::time::{Duration, timeout};

        #[tokio::test]
        async fn game_restart_clears_isolation_but_session_resume_preserves_it() {
            use netburrow_protocol::local::Admission;

            let relay = spawn(Config {
                bind: "127.0.0.1:0".parse().unwrap(),
                allowed_groups: AllowedGroups::parse(&format!("NB1-{}", "06".repeat(32))).unwrap(),
                ..Config::default()
            }).await.unwrap();
            let address = relay.local_addr().to_string();
            let mut a = Network::connect(&address, [6; 32], Transport::Tcp).await.unwrap();
            let mut b = Network::connect(&address, [6; 32], Transport::Tcp).await.unwrap();
            a.send(&Message::Bind { steam_id: 101, epoch: 1001 }).await.unwrap();
            b.send(&Message::Bind { steam_id: 202, epoch: 2002 }).await.unwrap();
            wait_member(&mut a, 202, 2002).await;
            wait_member(&mut b, 101, 1001).await;
            a.send(&Message::Ping(netburrow_protocol::RECOVERY_PING)).await.unwrap();
            timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(NetworkEvent::Tcp(Message::RecoveryOffer(key))) = a.events.recv().await {
                        a.resume_key = Some(key);
                        break;
                    }
                }
            }).await.unwrap();

            let outgoing = Message::Data(packet(101, 202, 1001, 2002, 2));
            let incoming = Message::Data(packet(202, 101, 2002, 1001, 2));
            for (queue, message) in [
                (&a.writer.queue, &outgoing),
                (&a.events.tcp, &incoming),
                (&a.events.udp, &incoming),
            ] {
                queue.fail_peer(202, 2002);
                assert_eq!(queue.post(message.clone()).unwrap(), Admission::Dropped);
            }
            let original_id = a.client_id;
            let (_stop, stopped) = watch::channel(false);
            let recovery = a.begin_resume(address, stopped).await.unwrap();
            let RelayRecovery::Resumed(socket, received) = timeout(Duration::from_secs(3), recovery).await.unwrap().unwrap().unwrap() else {panic!("expected original session");};
            a.finish_resume(socket, received).unwrap();
            // Rebinding the same game must not undo its terminal peer fault either.
            a.send(&Message::Bind { steam_id: 101, epoch: 1001 }).await.unwrap();
            for (queue, message) in [
                (&a.writer.queue, &outgoing),
                (&a.events.tcp, &incoming),
                (&a.events.udp, &incoming),
            ] {
                assert_eq!(queue.post(message.clone()).unwrap(), Admission::Dropped);
            }

            disconnect_hook(&mut None, &mut None, &mut a).await;
            a.send(&Message::Bind { steam_id: 101, epoch: 1002 }).await.unwrap();
            for (queue, old) in [
                (&a.writer.queue, &outgoing),
                (&a.events.tcp, &incoming),
                (&a.events.udp, &incoming),
            ] {
                assert_eq!(queue.fault(), None, "old faults leaked into the new game");
                assert_eq!(queue.post(old.clone()).unwrap(), Admission::Dropped, "late old-game data must not refill the new queue");
            }
            wait_member(&mut a, 101, 1002).await;
            wait_member(&mut b, 101, 1002).await;
            let outgoing = packet(101, 202, 1002, 2002, 2);
            let incoming = packet(202, 101, 2002, 1002, 2);
            a.packet(outgoing.clone()).await.unwrap();
            assert_eq!(wait_packet(&mut b, false).await, outgoing);
            b.packet(incoming.clone()).await.unwrap();
            assert_eq!(wait_packet(&mut a, false).await, incoming);
            let udp = Message::Data(packet(202, 101, 2002, 1002, 0));
            assert_eq!(a.events.udp.post(udp.clone()).unwrap(), Admission::Queued);
            assert_eq!(a.events.udp.recv().await.unwrap().unwrap(), udp);
            assert_eq!(a.client_id, original_id);
            drop(a);
            drop(b);
            relay.shutdown().await.unwrap();
        }

        #[tokio::test]
        async fn unauthorized_group_fails_probe_and_finishes_without_retry() {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut settings = Settings {
                server: server.local_addr().unwrap().to_string(),
                group: crate::new_group().unwrap(),
                game_path: "netburrow-authorization-test-no-game.exe".into(),
                ..Settings::default()
            };
            let task = tokio::spawn(async move {
                for _ in 0..2 {
                    let (mut socket, _) = server.accept().await.unwrap();
                    assert!(matches!(
                        read(&mut socket).await.unwrap(),
                        Message::Join { .. }
                    ));
                    write(&mut socket, &Message::Error("group is not allowed".into()))
                        .await
                        .unwrap();
                }
                // A fresh manual attempt can still use the same server after rejection.
                let (mut socket, _) = server.accept().await.unwrap();
                assert!(matches!(
                    read(&mut socket).await.unwrap(),
                    Message::Join { .. }
                ));
                write(
                    &mut socket,
                    &Message::Welcome {
                        client_id: 1,
                        udp_token: [8; 16],
                    },
                )
                .await
                .unwrap();
                assert!(matches!(
                    read(&mut socket).await.unwrap(),
                    Message::Status(_)
                ));
                write(&mut socket, &Message::Statuses(vec![]))
                    .await
                    .unwrap();
                assert!(matches!(read(&mut socket).await.unwrap(), Message::Leave));
            });
            assert_eq!(
                timeout(Duration::from_secs(2), probe(&settings))
                    .await
                    .unwrap()
                    .unwrap_err(),
                group_not_allowed_hint()
            );
            let state = Arc::new(Mutex::new(Snapshot {
                ping_ms: Some(42),
                last_pong_at: Some(std::time::Instant::now()),
                rtt_samples: [42].into(),
                peers: vec![PeerInfo {
                    client_id: 2,
                    game_epoch: 1,
                    steam_id: 2,
                    ready: true,
                    is_self: false,
                    status: None,
                    status_updated: None,
                }],
                ..Snapshot::default()
            }));
            let (_stop, stopped) = watch::channel(false);
            // Finishing before the existing three-second retry proves this is terminal.
            timeout(
                Duration::from_secs(2),
                run_session(settings.clone(), GameSource::NoGame, stopped, state.clone()),
            )
            .await
            .unwrap();
            {
                let snapshot = state.lock().unwrap();
                assert_eq!(snapshot.phase, Phase::Failed);
                assert_eq!(snapshot.detail, group_not_allowed_hint());
                assert!(snapshot.peers.is_empty());
                assert!(snapshot.ping_ms.is_none());
                assert!(snapshot.rtt_samples.is_empty());
                assert!(snapshot.last_pong_at.is_none());
            }
            settings.group = crate::new_group().unwrap();
            timeout(Duration::from_secs(2), probe(&settings))
                .await
                .unwrap()
                .unwrap();
            task.await.unwrap();
        }

        fn packet(
            from: u64,
            to: u64,
            source_epoch: u64,
            target_epoch: u64,
            send_type: u8,
        ) -> Packet {
            Packet {
                delivery: None,
                from,
                to,
                source_epoch,
                target_epoch,
                channel: 0,
                send_type,
                payload: vec![7, 8, 9],
            }
        }

        async fn wait_udp_bound(network: &mut Network) {
            timeout(Duration::from_secs(2), async {
                loop {
                    if matches!(network.events.recv().await, Some(NetworkEvent::UdpBound)) {
                        network.udp_bound = true;
                        return;
                    }
                }
            })
            .await
            .expect("Relay did not bind UDP");
        }

        async fn wait_member(network: &mut Network, steam_id: u64, epoch: u64) {
            timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(NetworkEvent::Tcp(Message::Members(value))) =
                        network.events.recv().await
                        && value
                            .iter()
                            .any(|peer| peer.steam_id == steam_id && peer.epoch == epoch)
                    {
                        return;
                    }
                }
            })
            .await
            .expect("Relay did not publish bound member");
        }

        async fn wait_statuses(network: &mut Network, count: usize) -> Vec<PeerStatus> {
            timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(NetworkEvent::Tcp(Message::Statuses(reports))) =
                        network.events.recv().await
                    {
                        if reports.len() == count {
                            return reports;
                        }
                    }
                }
            })
            .await
            .expect("member statuses did not arrive")
        }

        #[tokio::test]
        async fn old_relay_is_rejected_before_process_detection_or_injection() {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = server.local_addr().unwrap().to_string();
            let task = tokio::spawn(async move {
                let (mut socket, _) = server.accept().await.unwrap();
                assert!(matches!(
                    read(&mut socket).await.unwrap(),
                    Message::Join { .. }
                ));
                write(
                    &mut socket,
                    &Message::Welcome {
                        client_id: 1,
                        udp_token: [8; 16],
                    },
                )
                .await
                .unwrap();
                loop {
                    let Ok(message) = read(&mut socket).await else {
                        break;
                    };
                    match message {
                        Message::Status(_) => {
                            write(
                                &mut socket,
                                &Message::Error("message is not accepted from a client".into()),
                            )
                            .await
                            .unwrap();
                        }
                        Message::Ping(n) => write(&mut socket, &Message::Pong(n)).await.unwrap(),
                        Message::Bind { .. } => {}
                        Message::Leave => break,
                        _ => panic!("unexpected request to old Relay"),
                    }
                }
            });
            let mut network = Network::connect(&endpoint, [5; 32], Transport::Tcp)
                .await
                .unwrap();
            let ipc = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (_stop, mut stopped) = watch::channel(false);
            let state = Arc::new(Mutex::new(Snapshot::default()));
            let settings = Settings {
                allow_late_hook: true,
                ..Settings::default()
            };
            let result = timeout(
                Duration::from_secs(2),
                connected(
                    &settings,
                    &GameSource::NoGame,
                    &ipc,
                    ipc.local_addr().unwrap().port(),
                    &mut HashSet::new(),
                    &mut network,
                    &mut stopped,
                    &state,
                ),
            )
            .await
            .unwrap();
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Unsupported);
            drop(network);
            task.await.unwrap();
        }

        async fn wait_packet(network: &mut Network, udp: bool) -> Packet {
            timeout(Duration::from_secs(2), async {
                loop {
                    match network.events.recv().await {
                        Some(NetworkEvent::Udp(value)) if udp => return value,
                        Some(NetworkEvent::Tcp(Message::Data(value))) if !udp => return value,
                        Some(_) => continue,
                        None => panic!("Relay connection closed"),
                    }
                }
            })
            .await
            .expect("Relay did not forward packet")
        }

        #[tokio::test]
        async fn loopback_relay_keeps_reliable_packets_on_tcp_and_releases_old_connection() {
            let relay = spawn(Config {
                bind: "127.0.0.1:0".parse().unwrap(),
                allowed_groups: AllowedGroups::parse(&format!("NB1-{}", "05".repeat(32))).unwrap(),
                ..Config::default()
            })
            .await
            .unwrap();
            let group = [5; 32];
            let address = relay.local_addr().to_string();
            let mut one = Network::connect(&address, group, Transport::Udp)
                .await
                .unwrap();
            let mut two = Network::connect(&address, group, Transport::Udp)
                .await
                .unwrap();
            one.bind_udp().await.unwrap();
            wait_udp_bound(&mut one).await;
            assert!(one.udp_bound);
            one.send(&Message::Bind {
                steam_id: 101,
                epoch: 1001,
            })
            .await
            .unwrap();
            assert!(
                !one.udp_bound,
                "new game binding invalidates the previous UDP qualification"
            );
            two.send(&Message::Bind {
                steam_id: 202,
                epoch: 2002,
            })
            .await
            .unwrap();
            wait_member(&mut one, 202, 2002).await;
            wait_member(&mut two, 101, 1001).await;
            one.bind_udp().await.unwrap();
            two.bind_udp().await.unwrap();
            wait_udp_bound(&mut one).await;
            wait_udp_bound(&mut two).await;

            for (network, name, ping) in [(&mut one, "甲", 27), (&mut two, "乙", 52)] {
                network
                    .send(&Message::Status(MemberStatus {
                        name: name.into(),
                        phase: 3,
                        ping_ms: Some(ping),
                        transport: 2,
                        sent: 20,
                        received: 18,
                    }))
                    .await
                    .unwrap();
            }
            let reports_one = wait_statuses(&mut one, 2).await;
            let reports_two = wait_statuses(&mut two, 2).await;
            assert_eq!(
                reports_one
                    .iter()
                    .map(|p| (p.client_id, &p.status))
                    .collect::<Vec<_>>(),
                reports_two
                    .iter()
                    .map(|p| (p.client_id, &p.status))
                    .collect::<Vec<_>>()
            );
            assert_eq!(reports_one[0].status.ping_ms, Some(27));
            assert_eq!(reports_one[1].status.ping_ms, Some(52));
            assert!(reports_one.iter().all(|r| r.status.transport == 2));

            let unreliable = packet(101, 202, 1001, 2002, 0);
            assert!(one.packet(unreliable.clone()).await.unwrap());
            assert_eq!(wait_packet(&mut two, true).await, unreliable);

            let reliable = packet(101, 202, 1001, 2002, 2);
            assert!(!one.packet(reliable.clone()).await.unwrap());
            assert_eq!(wait_packet(&mut two, false).await, reliable);

            drop(one);
            tokio::time::sleep(Duration::from_millis(80)).await;
            let mut restarted = Network::connect(&address, group, Transport::Tcp)
                .await
                .unwrap();
            restarted
                .send(&Message::Bind {
                    steam_id: 101,
                    epoch: 3003,
                })
                .await
                .unwrap();
            let members = timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(NetworkEvent::Tcp(Message::Members(value))) =
                        restarted.events.recv().await
                    {
                        if value
                            .iter()
                            .any(|peer| peer.steam_id == 101 && peer.epoch == 3003)
                        {
                            return value;
                        }
                    }
                }
            })
            .await
            .expect("restarted client did not receive members");
            assert!(
                !members
                    .iter()
                    .any(|peer| peer.steam_id == 101 && peer.epoch == 1001)
            );
            relay.shutdown().await.unwrap();
        }
    }
}
