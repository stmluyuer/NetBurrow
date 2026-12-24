use crate::lan_settings::{ConnectionMode, DEFAULT_GAME_PORT, LanServerConfig, valid_name};
use netburrow_protocol::Group;
pub use netburrow_protocol::lan::{ConnectionId, Member, MemberId, Observation, Role, Room, RoomId, RoomState, Route};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::{mpsc, watch};

#[cfg(test)]
#[path = "lan_tests.rs"]
mod tests;

#[derive(Clone)]
pub struct LanStartRequest {
    server: LanServerConfig,
    group: Group,
    name: String,
    preferred_port: u16,
    direct: bool,
}

impl LanStartRequest {
    pub fn new(
        server: LanServerConfig,
        group: &str,
        display_name: &str,
        preferred_port: u16,
    ) -> Result<Self, String> {
        server.roots()?;
        if preferred_port == 0 {
            return Err(crate::text!("游戏端口应为 1–65535", "Use a game port from 1 to 65535").into());
        }
        if !valid_name(display_name) {
            return Err(crate::text!("显示名最多 24 个字符，不支持换行或控制字符", "Use up to 24 characters, without line breaks or control characters").into());
        }
        Ok(Self {
            server,
            group: crate::settings::parse_group(group)?,
            name: display_name.trim().to_owned(),
            preferred_port,
            direct: false,
        })
    }

    pub fn new_direct(
        server: LanServerConfig,
        group: &str,
        display_name: &str,
        preferred_port: u16,
    ) -> Result<Self, String> {
        let mut request = Self::new(server, group, display_name, preferred_port)?;
        request.direct = true;
        Ok(request)
    }

    pub fn is_direct(&self) -> bool {
        self.direct
    }

    pub fn preferred_port(&self) -> u16 {
        self.preferred_port
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LanCommand {
    pub session: u64,
    pub expected_room: Option<RoomId>,
    pub action: LanAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanAction {
    OpenRoom,
    CloseRoom,
    RestartRoom,
    ChangeHostPort(u16),
    ReacquireGuestPort,
    Reconnect,
    Stop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LanPhase {
    #[default]
    Stopped,
    Connecting,
    Connected,
    Recovering,
    Failed,
    Stopping,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LanRole {
    #[default]
    Pending,
    Guest,
    PreparingHost,
    Host,
    WaitingGuestPort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanError {
    Network,
    Certificate,
    Unauthorized,
    Version,
    GroupFull,
    ResumeUnavailable,
    GuestPortUnavailable,
    GuestPortHeld,
    DatagramUnavailable,
    RoomTaken,
    Stale,
    Capacity,
    Protocol,
    PublicUnavailable,
    PublicBusy,
    DirectRequestFailed,
}

impl LanError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Network => crate::text!("连不上 LAN 服务器，请检查网络或联系管理员", "Cannot reach the LAN server. Check your network or contact the administrator."),
            Self::Certificate => crate::text!("无法确认服务器身份，请向管理员索取新邀请", "Cannot verify the server identity. Ask the administrator for a new invitation."),
            Self::Unauthorized => crate::text!("服务器未授权这个 LAN 组，请核对服务器和授权码，或向管理员索取新邀请", "The server denied access to this LAN group. Check the server and access code, or ask the administrator for a new invitation."),
            Self::Version => crate::text!("此入口与当前 LAN 协议不兼容，请向管理员核对 LAN 通道端口和支持的版本", "This endpoint is incompatible with the LAN protocol. Ask the administrator to confirm the LAN tunnel port and supported version."),
            Self::GroupFull => crate::text!("联机组已满（最多 4 人，含恢复中的成员）", "The group is full (up to four members, including those recovering)."),
            Self::ResumeUnavailable => crate::text!("原会话已失效，需要重新入组", "The previous session has expired. Rejoin the group."),
            Self::GuestPortUnavailable => crate::text!("本地端口不可用，请更换端口后重新启用", "No local port is available. Choose a different port before enabling again."),
            Self::GuestPortHeld => crate::text!("请先在游戏中关闭房间，再恢复客机端口", "Close the room in the game before reclaiming the guest port."),
            Self::DatagramUnavailable => crate::text!("当前网络路径无法传送 LAN 游戏数据，请检查网络", "The current network path cannot carry LAN game datagrams. Check your network."),
            Self::RoomTaken => crate::text!("该组暂不能开房，请核对是否已有房主或其他客户端占用此组", "This group cannot open a room now. Check whether a host or another client is already using it."),
            Self::Stale => crate::text!("房间或连接已变化，请重试", "The room or connection changed. Try again."),
            Self::Capacity => crate::text!("当前网络或本机资源无法准备游戏通道", "The current network or local resources cannot prepare the game route."),
            Self::Protocol => crate::text!("LAN 服务器响应无效", "The LAN server returned an invalid response."),
            Self::PublicUnavailable => crate::text!("服务器未启用公网直连入口，请联系管理员开启后再申请", "Public forwarding is disabled on this server. Ask the administrator to enable it before trying again."),
            Self::PublicBusy => crate::text!("公网端口正由其他房间使用，请等该房间停止转发后再申请", "Another room is using the public port. Request it again after that room stops forwarding."),
            Self::DirectRequestFailed => crate::text!("未收到有效的公网转发确认，原因尚不确定。请检查网络后重试；若反复失败，请管理员确认该入口是否支持直连。", "Public forwarding was not confirmed. The cause is unknown. Check your connection and retry. If this persists, ask the administrator whether this endpoint supports direct forwarding."),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct LanStats {
    pub sent: u64,
    pub received: u64,
    pub dropped_oversize: u64,
    pub dropped_congestion: u64,
    pub dropped_stale: u64,
    pub dropped_unready: u64,
    pub recovery_attempts: u64,
    pub recoveries: u64,
}

#[derive(Clone, Debug)]
pub struct LanSnapshot {
    pub mode: ConnectionMode,
    pub direct: bool,
    pub session: u64,
    pub phase: LanPhase,
    pub role: LanRole,
    pub room: Option<Room>,
    pub member: Option<MemberId>,
    pub connection: Option<ConnectionId>,
    pub members: Vec<Member>,
    pub preferred_port: u16,
    pub guest_port: Option<u16>,
    pub host_port: Option<u16>,
    pub public_endpoint: Option<SocketAddr>,
    pub guest_listening: bool,
    pub route_ready: bool,
    pub routes: Vec<Route>,
    pub game_port_observed: bool,
    /// macOS 可能只能看到兼容环境持有端口，不能推断具体游戏。
    pub compatibility_port_observed: bool,
    pub host_port_candidates: Vec<u16>,
    pub observation: Observation,
    /// 仅房主当前就绪的映射。序号只用于本次运行的本机显示，不是成员编号。
    pub sources: Vec<(u64, Observation)>,
    pub historical: bool,
    pub room_has_bidirectional: bool,
    pub recovered: bool,
    pub recovery_attempt: u8,
    pub recovery_remaining: Option<Duration>,
    pub error: Option<LanError>,
    pub rtt_ms: Option<u32>,
    pub stats: LanStats,
    pub logs: Vec<String>,
}

impl Default for LanSnapshot {
    fn default() -> Self {
        Self {
            mode: ConnectionMode::Lan,
            direct: false,
            session: 0,
            phase: LanPhase::Stopped,
            role: LanRole::Pending,
            room: None,
            member: None,
            connection: None,
            members: Vec::new(),
            preferred_port: DEFAULT_GAME_PORT,
            guest_port: None,
            host_port: None,
            public_endpoint: None,
            guest_listening: false,
            route_ready: false,
            routes: Vec::new(),
            game_port_observed: false,
            compatibility_port_observed: false,
            host_port_candidates: Vec::new(),
            observation: Observation::default(),
            sources: Vec::new(),
            historical: false,
            room_has_bidirectional: false,
            recovered: false,
            recovery_attempt: 0,
            recovery_remaining: None,
            error: None,
            rtt_ms: None,
            stats: LanStats::default(),
            logs: Vec::new(),
        }
    }
}

impl LanSnapshot {
    /// 界面和报告都从同一份发布快照生成。首行是结论，后接建议和匿名路径。
    pub fn source_summary(&self) -> Vec<String> {
        use crate::{text as tr, text_format as trf};

        if self.session == 0 {
            return vec![tr!("暂无 LAN 运行记录", "No LAN session recorded").into()];
        }
        let mut lines = match self.phase {
            LanPhase::Stopped | LanPhase::Stopping => vec![
                tr!("转发已停止或正在停止，暂无实时数据。", "Forwarding has stopped or is stopping. No live traffic data.").into(),
            ],
            LanPhase::Connecting => vec![
                tr!("正在连接 LAN 服务器，尚不能观察游戏数据。", "Connecting to the LAN server. Game traffic is not visible yet.").into(),
            ],
            LanPhase::Recovering => vec![
                tr!("通道中断，正在尝试恢复。恢复后将重新观察各条路径。", "The tunnel was interrupted. Waiting for recovery before observing traffic again.").into(),
            ],
            LanPhase::Failed if self.error == Some(LanError::Network) && self.recovery_remaining.is_some() => vec![
                tr!("自动恢复已暂停。请检查网络，在恢复窗口内点击「继续恢复」。", "Automatic recovery paused. Check your connection and select Resume forwarding before the recovery window closes.").into(),
            ],
            LanPhase::Failed => vec![
                self.error.map_or(tr!("LAN 连接已结束。", "The LAN connection ended."), LanError::message).into(),
            ],
            LanPhase::Connected => self.connected_source_summary(),
        };
        if self.historical {
            lines[0] = trf!("上次运行快照（非实时）· {}", "Previous session snapshot (not live) · {}", lines[0]);
        }
        lines
    }

    fn connected_source_summary(&self) -> Vec<String> {
        use crate::{text as tr, text_format as trf};

        if self.room.is_some_and(|room| room.state == RoomState::Suspended) {
            return vec![tr!("房间已暂停，请等待房主恢复连接。", "The room is suspended. Wait for the host to reconnect.").into()];
        }
        if self.role != LanRole::Host {
            if let Some(error) = self.error {
                return vec![error.message().into()];
            }
            if !self.direct && self.role == LanRole::Guest {
                let facts = self.observation;
                let status = if facts.unreachable {
                    tr!("房主报告游戏端口不可达，请房主核对开房端口。", "The host reported an unreachable game port. Ask them to check the hosting port.")
                } else if !self.route_ready {
                    tr!("客机通道未就绪，请等待房主和本机通道就绪。", "Guest route not ready. Wait for both the host and local routes.")
                } else {
                    match (facts.sent, facts.received) {
                        (true, true) => tr!("客机侧最近 3 秒有双向数据，请在游戏中确认是否加入。", "Guest: two-way traffic in the last 3 seconds. Check in the game whether you joined."),
                        (true, false) => tr!("客机侧最近 3 秒仅有发出数据，请房主核对开房端口。", "Guest: only outgoing traffic in the last 3 seconds. Ask the host to check the hosting port."),
                        (false, true) => tr!("客机侧最近 3 秒仅有传回数据，请确认本机游戏连接。", "Guest: only incoming traffic in the last 3 seconds. Check your game connection."),
                        (false, false) => tr!("客机侧最近 3 秒无数据，请核对游戏连接的本地端口。", "Guest: no traffic in the last 3 seconds. Check the local port used by the game."),
                    }
                };
                return vec![status.into()];
            }
            return vec![if self.direct || self.role == LanRole::PreparingHost {
                tr!("房主转发尚未就绪，请等待开房确认。", "Host forwarding is not ready. Wait for room confirmation.")
            } else {
                tr!("尚无可用房间，请等待房主开房。", "No room is available yet. Wait for the host to open one.")
            }.into()];
        }

        if self.direct && self.public_endpoint.is_none() && self.sources.is_empty() {
            return vec![self.error.map_or(
                tr!("尚未确认公网入口，请等待服务器返回转发地址。", "The public endpoint is not confirmed. Wait for the server to return the forwarding address."),
                LanError::message,
            ).into()];
        }

        let total = self.sources.len();
        let both = self.sources.iter().filter(|(_, facts)| facts.sent && facts.received).count();
        let headline = if total == 0 {
            tr!("房主侧暂无就绪来源", "Host: no sources ready").into()
        } else {
            trf!("房主侧最近 3 秒：{total} 个就绪来源中，{both} 个有双向数据", "Host, last 3 seconds: two-way traffic on {both} of {total} ready sources")
        };
        let advice = if self.observation.unreachable {
            tr!("本机游戏端口曾不可达，请核对游戏是否开房、开房端口是否与转发目标一致。", "The local game port was unreachable. Confirm the room is open and the game's port matches the forwarding target.")
        } else if let Some(error) = self.error {
            error.message()
        } else if total == 0 && self.direct {
            tr!("请先在游戏中开房，再让朋友按当前公网地址和端口尝试加入。", "Open a room in the game, then ask friends to join using the current public address and port.")
        } else if total == 0 {
            tr!("请确认游戏已开房，并等待客机通道就绪。", "Confirm the game room is open and wait for guest routes to become ready.")
        } else if both == total {
            tr!("来源不等于玩家。握手或拒绝也可能产生回包，请在游戏内确认谁已加入。", "Sources are not players. Handshakes and rejections can also produce replies. Check who joined in the game.")
        } else if both == 0 && self.sources.iter().any(|(_, facts)| facts.sent) {
            tr!("请核对本机开房端口，确认游戏仍在等待加入。", "Check the local hosting port and confirm that the game still accepts new players.")
        } else {
            tr!("请让未加入的朋友逐个重试，对照来源变化。来源不代表玩家，回包不能确认入局。", "Ask friends who could not join to retry one at a time and watch for changes. Sources are not players, and replies do not confirm entry.")
        };
        let mut lines = vec![headline, advice.into()];
        for (number, facts) in &self.sources {
            let direction = match (facts.sent, facts.received) {
                (true, true) => tr!("双向 · 已向本机转发，也有回包", "Two-way · forwarded to the local game and saw replies"),
                (true, false) => tr!("仅向本机转发 · 未见回包", "Forwarded to the local game only · no replies seen"),
                (false, true) => tr!("仅见本机回包", "Only local game replies seen"),
                (false, false) => tr!("无近期数据", "No recent traffic"),
            };
            let warning = if facts.unreachable {
                tr!(" · 本机游戏端口曾不可达", " · Local game port was unreachable")
            } else {
                ""
            };
            lines.push(trf!("来源 {number}　{direction}{warning}", "Source {number} · {direction}{warning}"));
        }
        lines
    }
}

type Shared = Arc<Mutex<LanSnapshot>>;

pub struct LanClient {
    state: Shared,
    commands: mpsc::Sender<LanCommand>,
    stop: watch::Sender<bool>,
    worker: Option<JoinHandle<()>>,
}

impl LanClient {
    pub fn start(request: LanStartRequest) -> Result<Self, String> {
        if crate::Client::steam_hooked_game_running() {
            return Err(crate::preflight::steam_hook_lan_error().into());
        }
        let session = netburrow_protocol::random_epoch().map_err(|_| LanError::Capacity.message())?.max(1);
        let state = Arc::new(Mutex::new(LanSnapshot {
            session,
            phase: LanPhase::Connecting,
            preferred_port: request.preferred_port,
            direct: request.is_direct(),
            ..LanSnapshot::default()
        }));
        let shared = state.clone();
        let (commands, inbox) = mpsc::channel(8);
        let (stop, stopped) = watch::channel(false);
        let worker = std::thread::Builder::new()
            .name("netburrow-lan".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime.block_on(runtime::run(request, session, shared, inbox, stopped)),
                    Err(_) => {
                        let mut snapshot = shared.lock().unwrap_or_else(|error| error.into_inner());
                        snapshot.phase = LanPhase::Failed;
                        snapshot.error = Some(LanError::Capacity);
                    }
                }
            })
            .map_err(|_| LanError::Capacity.message())?;
        Ok(Self { state, commands, stop, worker: Some(worker) })
    }

    pub fn snapshot(&self) -> LanSnapshot {
        self.state.lock().unwrap_or_else(|error| error.into_inner()).clone()
    }

    pub fn command(&self, command: LanCommand) -> Result<(), String> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if command.session != state.session {
            return Err(LanError::Stale.message().into());
        }
        if command.action == LanAction::Stop {
            self.request_stop();
            return Ok(());
        }
        self.commands.try_send(command).map_err(|error| {
            match error {
                mpsc::error::TrySendError::Full(_) => LanError::Capacity,
                mpsc::error::TrySendError::Closed(_) => LanError::Stale,
            }.message().into()
        })
    }

    pub fn request_stop(&self) {
        let _ = self.stop.send(true);
    }

    pub fn stop(&mut self) {
        self.request_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for LanClient {
    fn drop(&mut self) {
        self.stop();
    }
}

mod runtime {
    use super::*;
    use bytes::Bytes;
    use netburrow_protocol::lan::{
        self as wire, Assembler, ErrorCode, Flow, Fragment, Message, Packet, RequestId, ResumeToken,
    };
    use quinn::{Connection, Endpoint, RecvStream, SendStream};
    use rustls::pki_types::CertificateDer;
    use std::{
        collections::VecDeque,
        io,
        net::{Ipv4Addr, Ipv6Addr},
        time::Instant,
    };
    use tokio::{
        io::AsyncReadExt,
        net::UdpSocket,
        task::JoinHandle as Task,
        time::{interval, timeout, MissedTickBehavior},
    };

    const CONTROL_TIMEOUT: Duration = Duration::from_millis(700);
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
    const RECOVERY_ATTEMPTS: u8 = 3;
    const LOCAL_SOURCE_IDLE: Duration = Duration::from_secs(1);
    const OBSERVATION_WINDOW: Duration = Duration::from_secs(3);
    const RETIRE_WINDOW: Duration = Duration::from_secs(1);
    const GAME_BUFFER: usize = u16::MAX as usize + 1;
    const MAX_DRAIN: usize = 64;
    const TICK: Duration = Duration::from_millis(100);

    #[derive(Clone, Copy)]
    struct Identity {
        member: MemberId,
        token: ResumeToken,
    }

    fn remote_error(code: ErrorCode) -> LanError {
        match code {
            ErrorCode::Version => LanError::Version,
            ErrorCode::DatagramUnavailable => LanError::DatagramUnavailable,
            ErrorCode::Unauthorized => LanError::Unauthorized,
            ErrorCode::GroupFull => LanError::GroupFull,
            ErrorCode::ResumeUnavailable => LanError::ResumeUnavailable,
            ErrorCode::RoomTaken => LanError::RoomTaken,
            ErrorCode::Stale | ErrorCode::InvalidState => LanError::Stale,
            ErrorCode::Capacity => LanError::Capacity,
            ErrorCode::Protocol => LanError::Protocol,
            ErrorCode::PublicUnavailable => LanError::PublicUnavailable,
            ErrorCode::PublicBusy => LanError::PublicBusy,
        }
    }

    fn tls_error(error: quinn::ConnectionError) -> LanError {
        match error {
            quinn::ConnectionError::VersionMismatch => LanError::Version,
            quinn::ConnectionError::TransportError(error) => match u64::from(error.code) {
                0x178 => LanError::Version, // TLS no_application_protocol
                0x12a..=0x12e | 0x130 | 0x173 | 0x174 => LanError::Certificate,
                _ => LanError::Network,
            },
            _ => LanError::Network,
        }
    }

    struct Transport {
        endpoint: Endpoint,
        config: quinn::ClientConfig,
        certificate: Vec<u8>,
    }

    impl Transport {
        fn new(server: &LanServerConfig) -> Result<Self, LanError> {
            let roots = server.roots().map_err(|_| LanError::Certificate)?;
            let mut tls = rustls::ClientConfig::builder_with_provider(
                Arc::new(rustls::crypto::ring::default_provider()),
            )
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| LanError::Certificate)?
            .with_root_certificates(roots)
            .with_no_client_auth();
            tls.alpn_protocols = vec![wire::ALPN.to_vec()];
            tls.enable_early_data = false;
            // 每次恢复都完整验证本次服务器证书，恢复凭据只由应用协议处理。
            tls.resumption = rustls::client::Resumption::disabled();
            let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
                .map_err(|_| LanError::Certificate)?;
            let mut config = quinn::ClientConfig::new(Arc::new(crypto));
            let mut transport = quinn::TransportConfig::default();
            transport
                .max_concurrent_bidi_streams(0u8.into())
                .max_concurrent_uni_streams(0u8.into())
                .max_idle_timeout(Some(quinn::VarInt::from_u32(8_000).into()))
                .keep_alive_interval(Some(Duration::from_secs(2)))
                .datagram_receive_buffer_size(Some(wire::MAX_GUESTS * wire::MAX_PENDING_BYTES))
                .datagram_send_buffer_size(wire::MAX_PENDING_BYTES);
            config.transport_config(Arc::new(transport));
            let endpoint = Endpoint::client((Ipv6Addr::UNSPECIFIED, 0).into())
                .or_else(|_| Endpoint::client((Ipv4Addr::UNSPECIFIED, 0).into()))
                .map_err(|_| LanError::Network)?;
            Ok(Self {
                endpoint,
                config,
                certificate: server.certificate_der().map_err(|_| LanError::Certificate)?,
            })
        }

        async fn connect(
            &self,
            request: &LanStartRequest,
            identity: Option<Identity>,
        ) -> Result<Handshake, LanError> {
            let address = request.server.endpoint().ok_or(LanError::Network)?;
            let addresses = tokio::net::lookup_host(address).await.map_err(|_| LanError::Network)?;
            let mut connection = None;
            for address in addresses.take(8) {
                let Ok(dial) = self.endpoint.connect_with(
                    self.config.clone(), address, &request.server.tls_name,
                ) else {
                    continue;
                };
                match timeout(Duration::from_secs(2), dial).await {
                    Ok(Ok(connected)) => {
                        connection = Some(connected);
                        break;
                    }
                    Ok(Err(error)) => {
                        let error = tls_error(error);
                        if error != LanError::Network {
                            return Err(error);
                        }
                    }
                    Err(_) => {}
                }
            }
            let conn = connection.ok_or(LanError::Network)?;
            let certificate_matches = conn.peer_identity()
                .and_then(|identity| identity.downcast::<Vec<CertificateDer<'static>>>().ok())
                .and_then(|chain| chain.first().map(|der| der.as_ref() == self.certificate.as_slice()))
                == Some(true);
            if !certificate_matches {
                return Err(LanError::Certificate);
            }
            if conn.max_datagram_size().unwrap_or_default() < wire::MIN_DATAGRAM_CAPACITY {
                return Err(LanError::DatagramUnavailable);
            }
            let (mut send, mut recv) = conn.open_bi().await.map_err(|_| LanError::Network)?;
            let request = match identity {
                Some(Identity { member, token }) => Message::Resume {
                    version: wire::VERSION, group: request.group, member, token,
                },
                None => Message::Join {
                    version: wire::VERSION, group: request.group, name: request.name.clone(),
                },
            };
            write_message(&mut send, &request).await?;
            let (identity, connection, snapshot) = match (identity, read_message(&mut recv).await?) {
                (None, Message::Welcome { member, token, connection, snapshot }) => {
                    (Identity { member, token }, connection, snapshot)
                }
                (Some(identity), Message::Resumed { member, connection, snapshot }) if member == identity.member => {
                    (identity, connection, snapshot)
                }
                (_, Message::Error { code, .. }) => return Err(remote_error(code)),
                _ => return Err(LanError::Protocol),
            };
            Ok(Handshake { conn, send, recv, identity, connection, snapshot })
        }
    }

    struct Handshake {
        conn: Connection,
        send: SendStream,
        recv: RecvStream,
        identity: Identity,
        connection: ConnectionId,
        snapshot: wire::Snapshot,
    }

    impl Handshake {
        async fn confirm_resume(&mut self) -> Result<wire::Snapshot, LanError> {
            write_message(&mut self.send, &Message::ResumeAck { connection: self.connection }).await?;
            loop {
                match read_message(&mut self.recv).await? {
                    Message::Members(snapshot) if snapshot.members.iter().any(|member| {
                        member.id == self.identity.member && !member.recovering
                    }) => return Ok(snapshot),
                    Message::Members(_) => {}
                    Message::Error { code, .. } => return Err(remote_error(code)),
                    _ => return Err(LanError::Protocol),
                }
            }
        }
    }

    async fn write_message(send: &mut SendStream, message: &Message) -> Result<(), LanError> {
        let body = wire::encode(message).map_err(|_| LanError::Protocol)?;
        let mut frame = Vec::with_capacity(body.len() + 4);
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        send.write_all(&frame).await.map_err(|_| LanError::Network)
    }

    async fn read_message(recv: &mut RecvStream) -> Result<Message, LanError> {
        let size = recv.read_u32().await.map_err(|_| LanError::Network)? as usize;
        if size == 0 || size > wire::MAX_CONTROL_FRAME {
            return Err(LanError::Protocol);
        }
        let mut body = vec![0; size];
        recv.read_exact(&mut body).await.map_err(|_| LanError::Network)?;
        wire::decode(&body).map_err(|_| LanError::Protocol)
    }

    struct Link {
        conn: Connection,
        send: SendStream,
        control: mpsc::Receiver<Result<Message, LanError>>,
        reader: Task<()>,
    }

    impl Link {
        fn new(handshake: Handshake) -> Self {
            let Handshake { conn, send, mut recv, .. } = handshake;
            let (queue, control) = mpsc::channel(16);
            let reader = tokio::spawn(async move {
                loop {
                    let message = read_message(&mut recv).await;
                    let failed = message.is_err();
                    if queue.send(message).await.is_err() || failed {
                        break;
                    }
                }
            });
            Self { conn, send, control, reader }
        }

        async fn write(&mut self, message: &Message) -> Result<(), LanError> {
            timeout(CONTROL_TIMEOUT, write_message(&mut self.send, message))
                .await.map_err(|_| LanError::Network)?
        }

        async fn close(mut self, leave: bool) {
            if leave {
                let _ = timeout(CONTROL_TIMEOUT, async {
                    write_message(&mut self.send, &Message::Leave).await.ok()?;
                    self.send.finish().ok()?;
                    self.send.stopped().await.ok()
                }).await;
            }
            self.reader.abort();
            let _ = self.reader.await;
            self.conn.close(0u8.into(), b"");
        }
    }

    fn loopback(port: u16) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, port).into()
    }

    fn bind_udp(port: u16) -> io::Result<std::net::UdpSocket> {
        use socket2::{Domain, Protocol, Socket, Type};
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;
            use windows_sys::Win32::Networking::WinSock::{SOL_SOCKET, SO_EXCLUSIVEADDRUSE, setsockopt};
            let enabled = 1i32;
            let result = unsafe {
                setsockopt(socket.as_raw_socket() as usize, SOL_SOCKET, SO_EXCLUSIVEADDRUSE,
                    (&enabled as *const i32).cast(), size_of::<i32>() as i32)
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        socket.bind(&loopback(port).into())?;
        socket.set_nonblocking(true)?;
        Ok(socket.into())
    }

    fn host_socket(port: u16) -> io::Result<UdpSocket> {
        // 目标端口可能在动态范围内，保留第一次冲突 socket 直到完成重新分配。
        let mut _collision = None;
        for _ in 0..4 {
            let socket = bind_udp(0)?;
            if socket.local_addr()?.port() == port {
                _collision = Some(socket);
                continue;
            }
            // UDP connect 不探测远端，不需要等待游戏已经绑定。
            socket.connect(loopback(port))?;
            return UdpSocket::from_std(socket);
        }
        Err(io::Error::new(io::ErrorKind::AddrInUse, "game target port"))
    }

    async fn readable(socket: Option<&UdpSocket>) {
        match socket {
            Some(socket) => { let _ = socket.readable().await; }
            None => std::future::pending::<()>().await,
        }
    }

    fn port_unreachable(error: &io::Error) -> bool {
        // macOS 对已 connect 的 UDP 回报 ECONNREFUSED，Windows 则为连接重置。
        error.kind() == io::ErrorKind::ConnectionReset
            || (cfg!(target_os = "macos") && error.kind() == io::ErrorKind::ConnectionRefused)
    }

    fn drain(socket: &UdpSocket, buffer: &mut [u8], connected: bool) -> u64 {
        let mut discarded = 0;
        for _ in 0..MAX_DRAIN {
            let received = if connected {
                socket.try_recv(buffer)
            } else {
                socket.try_recv_from(buffer).map(|(count, _)| count)
            };
            match received {
                Ok(_) => discarded += 1,
                Err(error) if port_unreachable(&error) => discarded += 1,
                Err(_) => break,
            }
        }
        discarded
    }

    #[cfg(windows)]
    fn observed_game_ports() -> Vec<u16> {
        use std::{collections::HashSet, net::IpAddr};
        use windows_sys::Win32::{
            Foundation::ERROR_INSUFFICIENT_BUFFER,
            NetworkManagement::IpHelper::{
                GetExtendedUdpTable, MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID, UDP_TABLE_OWNER_PID,
            },
            Networking::WinSock::{AF_INET, AF_INET6},
            System::Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
        };

        fn read_table<T: Copy>(family: u16) -> Vec<T> {
            let mut len = 0;
            let result = unsafe {
                GetExtendedUdpTable(std::ptr::null_mut(), &mut len, 0, u32::from(family), UDP_TABLE_OWNER_PID, 0)
            };
            if result != ERROR_INSUFFICIENT_BUFFER {
                return Vec::new();
            }
            for _ in 0..3 {
                if len < 4 || len > 4 * 1024 * 1024 {
                    return Vec::new();
                }
                let mut table = vec![0u32; (len as usize).div_ceil(size_of::<u32>())];
                let result = unsafe {
                    GetExtendedUdpTable(table.as_mut_ptr().cast(), &mut len, 0, u32::from(family), UDP_TABLE_OWNER_PID, 0)
                };
                if result == ERROR_INSUFFICIENT_BUFFER {
                    continue;
                }
                if result != 0 {
                    return Vec::new();
                }
                let count = table[0] as usize;
                let capacity = (len as usize).min(table.len() * size_of::<u32>())
                    .saturating_sub(size_of::<u32>()) / size_of::<T>();
                if count > capacity {
                    return Vec::new();
                }
                let rows = unsafe { table.as_ptr().add(1).cast::<T>() };
                return (0..count).map(|index| unsafe { rows.add(index).read_unaligned() }).collect();
            }
            Vec::new()
        }

        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        let Ok(snapshot) = crate::process::Handle::new(snapshot) else { return Vec::new(); };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..PROCESSENTRY32W::default()
        };
        let mut has_process = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
        let mut game_pids = HashSet::new();
        while has_process {
            let end = entry.szExeFile.iter().position(|value| *value == 0).unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..end]).eq_ignore_ascii_case("isaac-ng.exe")
                && let Ok(game) = crate::process::describe_process(entry.th32ProcessID)
                && game.path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.eq_ignore_ascii_case("isaac-ng.exe"))
            {
                game_pids.insert(game.pid);
            }
            has_process = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
        }
        if game_pids.is_empty() {
            return Vec::new();
        }
        let mut ports = Vec::new();
        let endpoints = read_table::<MIB_UDPROW_OWNER_PID>(AF_INET).into_iter()
            .map(|row| (row.dwOwningPid, IpAddr::from(Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes())), row.dwLocalPort))
            .chain(read_table::<MIB_UDP6ROW_OWNER_PID>(AF_INET6).into_iter()
                .map(|row| (row.dwOwningPid, IpAddr::from(Ipv6Addr::from(row.ucLocalAddr)), row.dwLocalPort)));
        for (pid, address, port) in endpoints {
            if !address.is_unspecified() && !address.is_loopback()
                && !matches!(address, IpAddr::V6(address) if address.to_ipv4_mapped().is_some_and(|address| address.is_loopback()))
            {
                continue;
            }
            let port = u16::from_be(port as u16);
            if game_pids.contains(&pid) && port != 0 {
                ports.push(port);
            }
        }
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn observed_game_ports() -> Vec<u16> {
        Vec::new()
    }

    #[cfg(target_os = "macos")]
    mod mac_ports {
        use super::*;
        use std::mem::{offset_of, size_of_val};

        // libproc 的公开 socket_fdinfo 布局见 XNU bsd/sys/proc_info.h。
        // libc 已提供 vinfo_stat / proc_fdinfo；这里只读 UDP 地址、协议与端口，
        // 不读取命令行、账户或连接对端，也不为探测而抢占游戏端口。
        const PROC_UID_ONLY: u32 = 4;
        const PROC_PIDFDSOCKETINFO: i32 = 3;
        const SOCKINFO_IN: i32 = 1;

        #[repr(C)]
        struct SocketFdInfo {
            file_info: [u64; 3],
            stat: libc::vinfo_stat,
            handles: [u64; 2],
            socket_type: i32,
            protocol: i32,
            family: i32,
            options_and_state: [u16; 8],
            oobmark: u32,
            buffers: [u32; 12],
            kind: i32,
            reserved: u32,
            // soi_proto.pri_in
            foreign_port: i32,
            local_port: i32,
            generation: u64,
            flags: u32,
            flow: u32,
            version_ttl_and_reserved: [u8; 8],
            foreign: [u8; 16],
            local: [u8; 16],
            // union 中的本地套接字信息比 in_sockinfo 大，给系统留足输出空间。
            unused: [u64; 64],
        }

        fn local_udp_port(pid: i32, fd: i32) -> Option<u16> {
            // 结构只包含整数和字节数组，零初始化有效；内核写入量不超过传入长度。
            let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
            let count = unsafe {
                libc::proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO,
                    (&raw mut info).cast(), size_of::<SocketFdInfo>() as i32)
            };
            if count < offset_of!(SocketFdInfo, unused) as i32
                || info.kind != SOCKINFO_IN || info.socket_type != libc::SOCK_DGRAM
                || info.protocol != libc::IPPROTO_UDP || info.family != libc::AF_INET
                || info.foreign_port != 0
            {
                return None;
            }
            // Darwin 的 in4in6_addr 把 IPv4 放在最后四个字节。
            let address = Ipv4Addr::from(<[u8; 4]>::try_from(&info.local[12..]).ok()?);
            let port = u16::from_be(info.local_port as u16);
            (port != 0 && (address.is_unspecified() || address == Ipv4Addr::LOCALHOST)).then_some(port)
        }

        #[test]
        fn reads_local_udp_binding_on_darwin() {
            use std::os::fd::AsRawFd;

            let game = std::net::UdpSocket::bind(loopback(0)).unwrap();
            let port = game.local_addr().unwrap().port();
            let observed = || local_udp_port(std::process::id() as i32, game.as_raw_fd());
            assert_eq!(observed(), Some(port), "libproc must report the bound port in host byte order");

            // 逐客机转发 socket 也使用回环地址；连接对端后不能再作为房主监听候选。
            let peer = std::net::UdpSocket::bind(loopback(0)).unwrap();
            game.connect(peer.local_addr().unwrap()).unwrap();
            assert_eq!(observed(), None);
        }

        pub(super) fn observe(target: u16) -> (Vec<u16>, bool) {
            let mut games = Vec::new();
            let mut compatibility = false;
            let mut pids = vec![0i32; 4096];
            let count = unsafe {
                libc::proc_listpids(PROC_UID_ONLY, libc::geteuid(), pids.as_mut_ptr().cast(),
                    size_of_val(pids.as_slice()) as i32)
            };
            let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 4096];
            for &pid in pids.iter().take(count.max(0) as usize / size_of::<i32>()) {
                let mut name = [0u8; 64];
                let len = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
                let Some(name) = name.get(..len as usize) else { continue; };
                let game = name.eq_ignore_ascii_case(b"isaac-ng.exe");
                if !game && (compatibility || !name.get(..4).is_some_and(|n| n.eq_ignore_ascii_case(b"wine"))) {
                    continue;
                }
                let bytes = unsafe {
                    libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(),
                        size_of_val(fds.as_slice()) as i32)
                };
                for fd in fds.iter().take(bytes.max(0) as usize / size_of::<libc::proc_fdinfo>()) {
                    if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 { continue; }
                    let Some(port) = local_udp_port(pid, fd.proc_fd) else { continue; };
                    if game {
                        games.push(port);
                    } else if port == target {
                        // 兼容层可能为多个程序持有端口，不能据此建议切换游戏端口。
                        compatibility = true;
                        break;
                    }
                }
            }
            games.sort_unstable();
            games.dedup();
            (games, compatibility)
        }
    }

    #[derive(Default)]
    struct Traffic {
        sent: Option<Instant>,
        received: Option<Instant>,
        unreachable: Option<Instant>,
    }

    impl Traffic {
        fn observation(&self, now: Instant) -> Observation {
            let fresh = |time: Option<Instant>| {
                time.is_some_and(|time| now.duration_since(time) < OBSERVATION_WINDOW)
            };
            Observation {
                sent: fresh(self.sent),
                received: fresh(self.received),
                unreachable: fresh(self.unreachable),
            }
        }
    }

    struct RouteState {
        route: Route,
        ready: bool,
        awaiting_drain: bool,
        traffic: Traffic,
        reported: Observation,
        assembler: Assembler,
    }

    impl RouteState {
        fn new(route: Route) -> Self {
            Self {
                route,
                ready: false,
                awaiting_drain: false,
                traffic: Traffic::default(),
                reported: Observation::default(),
                assembler: Assembler::default(),
            }
        }

        fn pause(&mut self) {
            self.ready = false;
            self.awaiting_drain = false;
            self.traffic = Traffic::default();
            self.reported = Observation::default();
            self.assembler.clear();
        }

        fn report(&mut self, now: Instant, stats: &mut LanStats) -> Option<Message> {
            let before = self.assembler.pending_len();
            self.assembler.expire(now);
            stats.dropped_stale += before.saturating_sub(self.assembler.pending_len()) as u64;
            if !self.ready {
                return None;
            }
            let observation = self.traffic.observation(now);
            if observation == self.reported {
                return None;
            }
            self.reported = observation;
            Some(Message::FlowStatus { route: self.route, observation, rtt_ms: None })
        }

        fn resume_after_drain(&mut self, socket: &UdpSocket, buffer: &mut [u8], connected: bool, stats: &mut LanStats) {
            if self.ready || !self.awaiting_drain {
                return;
            }
            let discarded = drain(socket, buffer, connected);
            stats.dropped_stale += discarded;
            if discarded < MAX_DRAIN as u64 {
                self.awaiting_drain = false;
                self.ready = true;
            }
        }
    }

    struct HostMapping {
        number: u64,
        route: RouteState,
        socket: UdpSocket,
    }

    struct Retired {
        guest: MemberId,
        socket: UdpSocket,
        expires: Instant,
    }

    #[derive(Clone, Copy)]
    struct Source {
        address: SocketAddr,
        last_seen: Instant,
    }

    struct Replacement {
        request: RequestId,
        previous: Flow,
        source: Source,
        started: Instant,
    }

    #[derive(Clone, Copy)]
    struct RoomCommand {
        request: RequestId,
        action: LanAction,
        previous_room: Option<RoomId>,
        started: Instant,
    }

    struct Local {
        view: LanSnapshot,
        guest: Option<UdpSocket>,
        guest_flow: Option<RouteState>,
        guest_source: Option<Source>,
        replacement: Option<Replacement>,
        last_replacement_attempt: Option<Instant>,
        host: [Option<HostMapping>; wire::MAX_GUESTS],
        next_source: u64,
        retired: Vec<Retired>,
        command: Option<RoomCommand>,
        announced_local_ready: Option<(RoomId, bool)>,
        waiting_for_room_traffic: Option<Instant>,
        host_ready_pending: bool,
        guest_bind_after_host: bool,
        sequence: u64,
        send_budget: SendBudget,
        next_request: RequestId,
        recv_buffer: Box<[u8]>,
        read_cursor: usize,
    }

    impl Local {
        fn new(session: u64, preferred_port: u16, direct: bool) -> Self {
            let mut local = Self {
                view: LanSnapshot {
                    session, preferred_port, direct, phase: LanPhase::Connecting, ..LanSnapshot::default()
                },
                guest: None,
                guest_flow: None,
                guest_source: None,
                replacement: None,
                last_replacement_attempt: None,
                host: std::array::from_fn(|_| None),
                next_source: 0,
                retired: Vec::new(),
                command: None,
                announced_local_ready: None,
                waiting_for_room_traffic: None,
                host_ready_pending: false,
                guest_bind_after_host: false,
                sequence: 0,
                send_budget: SendBudget::default(),
                next_request: 0,
                recv_buffer: vec![0; GAME_BUFFER].into_boxed_slice(),
                read_cursor: 0,
            };
            local.log(crate::text!("正在连接 LAN 服务器", "Connecting to the LAN server"));
            local.bind_guest();
            local
        }

        fn phase(&mut self, phase: LanPhase) {
            if self.view.phase == phase {
                return;
            }
            self.view.phase = phase;
            let message = match phase {
                LanPhase::Stopped => crate::text!("LAN 已断开", "LAN disconnected"),
                LanPhase::Connecting => crate::text!("正在连接 LAN 服务器", "Connecting to the LAN server"),
                LanPhase::Connected => crate::text!("已连接 LAN 服务器", "Connected to the LAN server"),
                LanPhase::Recovering => crate::text!("正在恢复 LAN 连接", "Recovering the LAN connection"),
                LanPhase::Failed => crate::text!("LAN 连接失败", "LAN connection failed"),
                LanPhase::Stopping => crate::text!("正在关闭 LAN 连接", "Closing the LAN connection"),
            };
            self.log(message);
        }

        fn log(&mut self, message: &'static str) {
            crate::diagnostics::record("INFO", "lan", message);
            if self.view.logs.len() == 64 {
                self.view.logs.remove(0);
            }
            self.view.logs.push(message.into());
        }

        fn error(&mut self, error: LanError) {
            if self.view.error != Some(error) {
                self.view.error = Some(error);
                self.log(error.message());
            }
        }

        fn clear_error(&mut self) {
            self.view.error = None;
        }

        fn request_id(&mut self) -> RequestId {
            self.next_request = self.next_request.wrapping_add(1).max(1);
            self.next_request
        }

        fn bind_guest(&mut self) {
            if self.view.direct || self.guest.is_some() {
                return;
            }
            let (start, end) = match self.view.guest_port {
                Some(port) => (u32::from(port), u32::from(port)),
                None => {
                    let preferred = u32::from(self.view.preferred_port);
                    (preferred, (preferred + 9).min(u32::from(u16::MAX)))
                }
            };
            for port in start..=end {
                if let Ok(socket) = bind_udp(port as u16).and_then(UdpSocket::from_std) {
                    self.guest = Some(socket);
                    self.view.guest_port = Some(port as u16);
                    self.guest_bind_after_host = false;
                    self.clear_error();
                    return;
                }
            }
            self.guest_bind_error();
        }

        fn guest_bind_error(&mut self) {
            if !self.view.direct && self.guest.is_none() && self.view.host_port.is_none() {
                self.error(if self.guest_bind_after_host {
                    LanError::GuestPortHeld
                } else {
                    LanError::GuestPortUnavailable
                });
            }
        }

        fn game_source_reset(&mut self) {
            self.guest_flow = None;
            self.guest_source = None;
            self.replacement = None;
            self.last_replacement_attempt = None;
            self.waiting_for_room_traffic = None;
            if let Some(socket) = self.guest.as_ref() {
                self.view.stats.dropped_stale += drain(socket, &mut self.recv_buffer, false);
            }
        }

        fn pause_routes(&mut self) {
            if let Some(route) = self.guest_flow.as_mut() {
                route.pause();
            }
            for mapping in self.host.iter_mut().flatten() {
                mapping.route.pause();
            }
            self.waiting_for_room_traffic = None;
            self.announced_local_ready = None;
        }

        fn retire(&mut self, mapping: HostMapping, now: Instant) {
            let guest = mapping.route.route.flow.guest;
            self.retired.retain(|retired| retired.guest != guest);
            if self.retired.len() == wire::MAX_GUESTS {
                self.retired.remove(0);
            }
            self.retired.push(Retired { guest, socket: mapping.socket, expires: now + RETIRE_WINDOW });
        }

        fn retire_host(&mut self, now: Instant) {
            for index in 0..self.host.len() {
                if let Some(mapping) = self.host[index].take() {
                    self.retire(mapping, now);
                }
            }
        }

        fn forget_identity(&mut self) {
            self.view.member = None;
            self.view.connection = None;
            self.view.members.clear();
            self.command = None;
            self.host_ready_pending = false;
            self.retired.clear();
            for mapping in &mut self.host {
                *mapping = None;
            }
            self.apply_room(None);
        }

        fn disconnect(&mut self) {
            self.view.connection = None;
            self.view.public_endpoint = None;
            self.view.rtt_ms = None;
            self.view.recovered = false;
            self.pause_routes();
            for member in &mut self.view.members {
                if Some(member.id) == self.view.member {
                    member.recovering = true;
                }
                member.rtt_ms = None;
                member.observation = Observation::default();
                member.route_ready = false;
            }
        }

        fn role_for_guest(&mut self) {
            self.view.role = if self.view.direct {
                LanRole::Pending
            } else if self.guest.is_none() && self.guest_bind_after_host {
                LanRole::WaitingGuestPort
            } else if self.view.room.is_some() {
                LanRole::Guest
            } else {
                LanRole::Pending
            };
        }

        fn apply_room(&mut self, room: Option<Room>) {
            let now = Instant::now();
            let old_room = self.view.room;
            let was_host = self.view.host_port.is_some();
            let own_room = room.is_some_and(|room| Some(room.host) == self.view.member);
            if !own_room || old_room != room {
                self.view.public_endpoint = None;
            }
            if old_room.map(|room| room.id) != room.map(|room| room.id) {
                self.pause_routes();
                self.game_source_reset();
                self.retire_host(now);
                self.view.recovered = false;
                self.view.room_has_bidirectional = false;
                self.view.game_port_observed = false;
                self.view.compatibility_port_observed = false;
                self.view.host_port_candidates.clear();
            } else if old_room.map(|room| room.state) != room.map(|room| room.state) {
                self.pause_routes();
            }
            self.view.room = room;
            if own_room {
                if self.view.host_port.is_some() && room.is_some_and(|room| room.state == RoomState::Preparing)
                    && old_room != room
                {
                    self.host_ready_pending = true;
                }
                self.view.role = if room.is_some_and(|room| room.state == RoomState::Preparing) {
                    LanRole::PreparingHost
                } else {
                    LanRole::Host
                };
            } else {
                self.host_ready_pending = false;
                self.view.host_port = None;
                if was_host {
                    self.retired.clear();
                    if !self.view.direct {
                        self.guest_bind_after_host = true;
                        self.bind_guest();
                    }
                }
                self.role_for_guest();
            }
        }

        fn prepare_host(&mut self, room: Room, target: u16) {
            self.apply_room(Some(room));
            self.guest = None;
            self.game_source_reset();
            if self.view.host_port != Some(target) {
                // 退役 socket 的源端口可能是新目标端口，换代时立即归还给游戏。
                self.retired.retain(|mapping| mapping.socket.local_addr().is_ok_and(|addr| addr.port() != target));
                self.view.game_port_observed = false;
                self.view.compatibility_port_observed = false;
                self.view.host_port_candidates.clear();
            }
            self.view.host_port = Some(target);
            self.host_ready_pending = room.state == RoomState::Preparing;
            self.clear_error();
        }

        fn apply_ports(&mut self, port: u16, ports: Vec<u16>) {
            self.view.game_port_observed = ports.binary_search(&port).is_ok();
            self.view.host_port_candidates = if self.own_open_room().is_some()
                && !self.view.room_has_bidirectional
            {
                ports.into_iter().filter(|candidate| *candidate != port).take(16).collect()
            } else {
                Vec::new()
            };
        }

        fn own_open_room(&self) -> Option<Room> {
            self.view.room.filter(|room| room.state == RoomState::Open
                && Some(room.host) == self.view.member
                && self.view.host_port.is_some()
                && self.command.is_none())
        }

        fn guest_open_room(&self) -> Option<Room> {
            self.view.room.filter(|room| room.state == RoomState::Open
                && Some(room.host) != self.view.member
                && self.guest.is_some())
        }

        fn next_ready_message(&mut self) -> Option<Message> {
            let room = self.view.room?;
            if self.host_ready_pending && self.view.host_port.is_some()
                && Some(room.host) == self.view.member && room.state == RoomState::Preparing
            {
                self.host_ready_pending = false;
                return Some(Message::HostReady { room: room.id });
            }
            if self.view.direct || room.state != RoomState::Open || Some(room.host) == self.view.member {
                return None;
            }
            let ready = self.guest.is_some();
            if self.announced_local_ready == Some((room.id, ready)) {
                return None;
            }
            self.announced_local_ready = Some((room.id, ready));
            Some(Message::LocalReady { room: room.id, ready })
        }

        fn apply_members(&mut self, snapshot: wire::Snapshot) {
            self.apply_room(snapshot.room);
            let mut members = snapshot.members;
            if let Some(room) = self.view.room.filter(|room| !self.view.direct && Some(room.host) != self.view.member) {
                if let Some(member) = members.iter().find(|member| Some(member.id) == self.view.member) {
                    if let Some(route) = member.route.filter(|route| route.flow.room == room.id && route.flow.guest == member.id) {
                        self.set_guest_route(route, member.route_ready);
                    } else {
                        self.guest_flow = None;
                        self.replacement = None;
                    }
                }
            }
            for index in 0..self.host.len() {
                let Some(mapping) = self.host[index].as_mut() else { continue; };
                let guest = mapping.route.route.flow.guest;
                let member = members.iter().find(|member| member.id == guest);
                if let Some(member) = member {
                    if member.recovering || member.route != Some(mapping.route.route)
                        || (!self.view.direct && !member.route_ready)
                    {
                        mapping.route.pause();
                    }
                } else if let Some(mapping) = self.host[index].take() {
                    self.retire(mapping, Instant::now());
                }
            }
            for member in &mut members {
                if member.recovering {
                    member.rtt_ms = None;
                }
            }
            self.view.members = members;
        }

        fn set_guest_route(&mut self, route: Route, ready: bool) {
            if let Some(replacement) = self.replacement.as_ref() {
                if route.flow != replacement.previous {
                    self.guest_source = self.replacement.take().map(|replacement| replacement.source);
                }
            }
            match self.guest_flow.as_mut() {
                Some(existing) if existing.route == route => {
                    if !ready {
                        existing.pause();
                    }
                }
                _ => self.guest_flow = Some(RouteState::new(route)),
            }
        }

        fn set_route_ready(&mut self, route: Route) {
            if self.own_open_room().is_some_and(|room| room.id == route.flow.room) {
                if let Some(mapping) = self.host.iter_mut().flatten().find(|mapping| mapping.route.route == route) {
                    if !mapping.route.ready {
                        mapping.route.awaiting_drain = true;
                        mapping.route.resume_after_drain(&mapping.socket, &mut self.recv_buffer, true, &mut self.view.stats);
                    }
                }
            } else if self.guest_open_room().is_some_and(|room| room.id == route.flow.room)
                && Some(route.flow.guest) == self.view.member
            {
                self.set_guest_route(route, true);
                if self.replacement.is_none()
                    && let Some(route) = self.guest_flow.as_mut()
                    && !route.ready
                {
                    if let Some(socket) = self.guest.as_ref() {
                        route.awaiting_drain = true;
                        route.resume_after_drain(socket, &mut self.recv_buffer, false, &mut self.view.stats);
                    }
                }
            }
        }

        fn prepare_mapping(&mut self, route: Route) -> bool {
            let Some(room) = self.own_open_room() else { return false; };
            let Some(port) = self.view.host_port else { return false; };
            if route.flow.room != room.id {
                return false;
            }
            let guest = route.flow.guest;
            let index = self.host.iter().position(|mapping| {
                mapping.as_ref().is_some_and(|mapping| mapping.route.route.flow.guest == guest)
            }).or_else(|| self.host.iter().position(Option::is_none));
            let Some(index) = index else { return false; };
            if let Some(mapping) = self.host[index].as_mut() {
                if mapping.route.route.flow == route.flow {
                    if mapping.route.route != route {
                        mapping.route = RouteState::new(route);
                    }
                    return true;
                }
                let old = self.host[index].take().expect("mapping exists in this slot");
                self.retire(old, Instant::now());
            }
            match host_socket(port) {
                Ok(socket) => {
                    // 同一映射恢复时沿用序号；换房或换源会新建映射，不复用已退休的槽位编号。
                    self.next_source += 1;
                    self.host[index] = Some(HostMapping {
                        number: self.next_source,
                        route: RouteState::new(route),
                        socket,
                    });
                    if self.view.error == Some(LanError::Capacity) {
                        self.clear_error();
                    }
                    true
                }
                Err(_) => {
                    self.error(LanError::Capacity);
                    false
                }
            }
        }

        fn apply_handshake(&mut self, handshake: &Handshake, resume: bool) -> Result<(), LanError> {
            if !handshake.snapshot.members.iter().any(|member| member.id == handshake.identity.member) {
                return Err(LanError::Protocol);
            }
            let old_room = self.view.room;
            self.view.member = Some(handshake.identity.member);
            self.apply_members(handshake.snapshot.clone());
            if let Some(room) = self.view.room.filter(|room| room.host == handshake.identity.member) {
                let requested_target = self.command
                    .filter(|command| command.previous_room != Some(room.id))
                    .and_then(|command| match command.action {
                        LanAction::ChangeHostPort(port) => Some(port),
                        _ => None,
                    });
                let target = requested_target.or(self.view.host_port).unwrap_or(self.view.preferred_port);
                if room.state == RoomState::Preparing
                    || old_room.map(|room| room.id) != Some(room.id)
                    || self.guest.is_some()
                {
                    self.prepare_host(room, target);
                }
            }
            self.command = None;
            if !resume {
                self.view.connection = Some(handshake.connection);
            }
            Ok(())
        }

        fn command(&mut self, command: LanCommand) -> Option<Message> {
            let LanCommand { session, expected_room, action } = command;
            let room = self.view.room;
            if session != self.view.session || expected_room != room.map(|room| room.id) {
                self.error(LanError::Stale);
                return None;
            }
            if action == LanAction::ReacquireGuestPort {
                if self.view.role == LanRole::WaitingGuestPort {
                    self.bind_guest();
                    self.role_for_guest();
                }
                return None;
            }
            if action == LanAction::Reconnect || action == LanAction::Stop {
                return None;
            }
            if self.command.is_some() {
                return None;
            }
            let request = self.request_id();
            let own_room = room.filter(|room| Some(room.host) == self.view.member && self.view.host_port.is_some());
            let message = match action {
                LanAction::OpenRoom if room.is_none() && self.view.direct => {
                    Message::OpenDirectRoom { request, expected_room }
                }
                LanAction::OpenRoom if room.is_none() => Message::OpenRoom { request, expected_room },
                LanAction::OpenRoom => {
                    self.error(LanError::RoomTaken);
                    return None;
                }
                LanAction::CloseRoom => Message::CloseRoom { request, room: own_room?.id },
                LanAction::RestartRoom => Message::RestartRoom { request, room: self.own_open_room()?.id },
                LanAction::ChangeHostPort(port)
                    if port != 0 && !self.view.room_has_bidirectional
                        && self.view.host_port_candidates.contains(&port) => {
                        Message::RestartRoom { request, room: self.own_open_room()?.id }
                    }
                _ => {
                    self.error(LanError::Stale);
                    return None;
                }
            };
            self.clear_error();
            self.command = Some(RoomCommand { request, action, previous_room: expected_room, started: Instant::now() });
            Some(message)
        }

        fn message(&mut self, message: Message) -> Result<Option<Message>, LanError> {
            match message {
                Message::Members(snapshot) => self.apply_members(snapshot),
                Message::RoomGranted { request, room } => {
                    let Some(command) = self.command.take().filter(|command| command.request == request) else {
                        return Err(LanError::Protocol);
                    };
                    let host = self.view.member.ok_or(LanError::Protocol)?;
                    let target = match command.action {
                        LanAction::OpenRoom => self.view.preferred_port,
                        LanAction::RestartRoom => self.view.host_port.ok_or(LanError::Protocol)?,
                        LanAction::ChangeHostPort(port) => port,
                        _ => return Err(LanError::Protocol),
                    };
                    self.prepare_host(Room { id: room, host, state: RoomState::Preparing }, target);
                }
                Message::RoomOpened { room, host, .. } => {
                    self.apply_room(Some(Room { id: room, host, state: RoomState::Open }));
                }
                Message::PublicEndpoint { room, address } => {
                    if self.view.direct && self.view.room.is_some_and(|current| {
                        current.id == room && Some(current.host) == self.view.member && current.state == RoomState::Open
                    }) {
                        self.view.public_endpoint = Some(address);
                    }
                }
                Message::RoomSuspended { room } => {
                    if let Some(current) = self.view.room.filter(|current| current.id == room) {
                        self.apply_room(Some(Room { state: RoomState::Suspended, ..current }));
                    }
                }
                Message::RoomClosed { request, room } => {
                    if self.command.is_some_and(|command| Some(command.request) == request
                        || (command.previous_room == Some(room) && command.action == LanAction::CloseRoom))
                    {
                        self.command = None;
                    }
                    if self.view.room.is_some_and(|current| current.id == room) {
                        self.apply_room(None);
                    }
                }
                Message::GuestAdded { route } => {
                    if !self.own_open_room().is_some_and(|room| room.id == route.flow.room) {
                        return Ok(None);
                    }
                    let ready = self.prepare_mapping(route);
                    return Ok(Some(Message::HostFlowReady { route, ready }));
                }
                Message::GuestReady { route } => self.set_route_ready(route),
                Message::PeerLeft { member } => {
                    self.view.members.retain(|candidate| candidate.id != member);
                    if let Some(index) = self.host.iter().position(|mapping| {
                        mapping.as_ref().is_some_and(|mapping| mapping.route.route.flow.guest == member)
                    }) && let Some(mapping) = self.host[index].take() {
                        self.retire(mapping, Instant::now());
                    }
                }
                Message::Error { request, code } => {
                    let error = remote_error(code);
                    if request.is_none() && matches!(error, LanError::Unauthorized | LanError::Version
                        | LanError::Protocol | LanError::ResumeUnavailable) {
                        return Err(error);
                    }
                    self.error(error);
                    if self.command.is_some_and(|command| Some(command.request) == request) {
                        self.command = None;
                    }
                    if self.replacement.as_ref().is_some_and(|replacement| Some(replacement.request) == request) {
                        self.replacement = None;
                        // 旧路由仍可能有效。以原来源重试，新的来源必须重新申请更替。
                    }
                }
                _ => return Err(LanError::Protocol),
            }
            Ok(None)
        }

        fn publish(&mut self, shared: &Shared, now: Instant) {
            let mut observation = Observation::default();
            let mut routes = Vec::new();
            let mut bidirectional = false;
            self.view.sources.clear();
            if self.view.phase == LanPhase::Connected {
                if self.own_open_room().is_some() {
                    let mut waiting_for_reply = false;
                    for mapping in self.host.iter().flatten().filter(|mapping| mapping.route.ready) {
                        let facts = mapping.route.traffic.observation(now);
                        routes.push(mapping.route.route);
                        self.view.sources.push((mapping.number, facts));
                        bidirectional |= facts.sent && facts.received;
                        waiting_for_reply |= facts.sent && !facts.received;
                        observation.unreachable |= facts.unreachable;
                    }
                    self.view.sources.sort_unstable_by_key(|(number, _)| *number);
                    observation.sent = bidirectional || waiting_for_reply;
                    observation.received = bidirectional;
                    self.view.room_has_bidirectional |= bidirectional;
                } else if let Some(state) = self.guest_flow.as_ref().filter(|state| state.ready && self.replacement.is_none()) {
                    observation = state.traffic.observation(now);
                    let remote_unreachable = self.view.members.iter().any(|member| {
                        Some(member.id) == self.view.member && member.route_ready
                            && member.route == Some(state.route) && member.observation.unreachable
                    });
                    observation.unreachable |= remote_unreachable;
                    routes.push(state.route);
                    self.view.room_has_bidirectional |= observation.sent && observation.received;
                } else {
                    observation.sent = self.waiting_for_room_traffic.is_some_and(|time| {
                        now.duration_since(time) < OBSERVATION_WINDOW
                    });
                }
            }
            self.view.guest_listening = self.guest.is_some();
            self.view.route_ready = !routes.is_empty();
            self.view.routes = routes;
            self.view.observation = observation;
            if self.view.room_has_bidirectional {
                self.view.host_port_candidates.clear();
            }
            *shared.lock().unwrap_or_else(|error| error.into_inner()) = self.view.clone();
        }

        fn maintenance(&mut self, now: Instant) -> Vec<Message> {
            self.retired.retain(|retired| retired.expires > now);
            for retired in &self.retired {
                self.view.stats.dropped_stale += drain(&retired.socket, &mut self.recv_buffer, true);
            }
            let mut reports = Vec::new();
            if let Some(flow) = self.guest_flow.as_mut().filter(|_| self.replacement.is_none()) {
                if let Some(socket) = self.guest.as_ref() {
                    flow.resume_after_drain(socket, &mut self.recv_buffer, false, &mut self.view.stats);
                }
                if let Some(report) = flow.report(now, &mut self.view.stats) {
                    reports.push(report);
                }
            }
            if self.own_open_room().is_some() {
                for mapping in self.host.iter_mut().flatten() {
                    mapping.route.resume_after_drain(&mapping.socket, &mut self.recv_buffer, true, &mut self.view.stats);
                    if let Some(report) = mapping.route.report(now, &mut self.view.stats) {
                        reports.push(report);
                    }
                }
            }
            reports
        }

        async fn wait_local(&self) {
            tokio::select! {
                _ = readable(self.guest.as_ref()) => {}
                _ = readable(self.host[0].as_ref().map(|mapping| &mapping.socket)) => {}
                _ = readable(self.host[1].as_ref().map(|mapping| &mapping.socket)) => {}
                _ = readable(self.host[2].as_ref().map(|mapping| &mapping.socket)) => {}
            }
        }

        fn discard_local(&mut self) {
            if let Some(socket) = self.guest.as_ref() {
                self.view.stats.dropped_unready += drain(socket, &mut self.recv_buffer, false);
            }
            for mapping in self.host.iter().flatten() {
                self.view.stats.dropped_unready += drain(&mapping.socket, &mut self.recv_buffer, true);
            }
        }

        fn local_data(&mut self, conn: &Connection) -> Option<Message> {
            let slots = self.host.len() + 1;
            let now = Instant::now();
            for offset in 0..slots {
                let slot = (self.read_cursor + offset) % slots;
                let socket = if slot == 0 {
                    self.guest.as_ref()
                } else {
                    self.host[slot - 1].as_ref().map(|mapping| &mapping.socket)
                };
                let Some(socket) = socket else { continue; };
                let result = if slot == 0 {
                    socket.try_recv_from(&mut self.recv_buffer).map(|(count, address)| (count, Some(address)))
                } else {
                    socket.try_recv(&mut self.recv_buffer).map(|count| (count, None))
                };
                match result {
                    Ok((count, address)) => {
                        self.read_cursor = (slot + 1) % slots;
                        if count == 0 || count > wire::MAX_PACKET_SIZE {
                            self.view.stats.dropped_oversize += 1;
                            return None;
                        }
                        if let Some(address) = address {
                            if !address.ip().is_loopback() {
                                self.view.stats.dropped_unready += 1;
                                return None;
                            }
                            return self.guest_data(conn, address, count, now);
                        }
                        let open = self.own_open_room().is_some();
                        let Some(mapping) = self.host[slot - 1].as_mut().filter(|mapping| open && mapping.route.ready) else {
                            self.view.stats.dropped_unready += 1;
                            return None;
                        };
                        if send_datagram(conn, mapping.route.route, &self.recv_buffer[..count], &mut self.sequence, &mut self.send_budget, &mut self.view.stats) {
                            mapping.route.traffic.received = Some(now);
                            mapping.route.traffic.unreachable = None;
                            self.view.room_has_bidirectional |= mapping.route.traffic.observation(now).sent;
                        }
                        return None;
                    }
                    Err(error) if port_unreachable(&error) => {
                        self.read_cursor = (slot + 1) % slots;
                        if slot > 0 && self.own_open_room().is_some()
                            && let Some(mapping) = self.host[slot - 1].as_mut()
                            && mapping.route.ready
                            && mapping.route.traffic.observation(now).sent
                        {
                            mapping.route.traffic.unreachable = Some(now);
                        }
                        return None;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        self.view.stats.dropped_unready += 1;
                    }
                }
            }
            None
        }

        fn guest_data(&mut self, conn: &Connection, address: SocketAddr, len: usize, now: Instant) -> Option<Message> {
            if self.guest_flow.as_ref().is_some_and(|flow| flow.awaiting_drain) {
                self.view.stats.dropped_stale += 1;
                return None;
            }
            if let Some(replacement) = self.replacement.as_mut() {
                if replacement.source.address == address {
                    replacement.source.last_seen = now;
                }
                self.view.stats.dropped_unready += 1;
                return None;
            }
            let source = Source { address, last_seen: now };
            match self.guest_source {
                Some(old) if old.address != address => {
                    self.view.stats.dropped_unready += 1;
                    let last_activity = self.last_replacement_attempt.map_or(old.last_seen, |time| old.last_seen.max(time));
                    if now.duration_since(last_activity) >= LOCAL_SOURCE_IDLE {
                        if let Some(flow) = self.guest_flow.as_ref() {
                            if !flow.ready || self.guest_open_room().is_none() {
                                return None;
                            }
                            let previous = flow.route.flow;
                            let request = self.request_id();
                            self.last_replacement_attempt = Some(now);
                            self.replacement = Some(Replacement { request, previous, source, started: now });
                            if let Some(flow) = self.guest_flow.as_mut() {
                                flow.traffic = Traffic::default();
                                flow.assembler.clear();
                            }
                            return Some(Message::ReplaceFlow { request, previous });
                        }
                        self.guest_source = Some(source);
                    }
                    return None;
                }
                _ => self.guest_source = Some(source),
            }
            let Some(flow) = self.guest_flow.as_mut().filter(|flow| flow.ready) else {
                self.waiting_for_room_traffic = Some(now);
                self.view.stats.dropped_unready += 1;
                return None;
            };
            if send_datagram(conn, flow.route, &self.recv_buffer[..len], &mut self.sequence, &mut self.send_budget, &mut self.view.stats) {
                flow.traffic.sent = Some(now);
            }
            None
        }

        fn receive_datagram(&mut self, bytes: &[u8]) {
            let Ok(fragment) = Fragment::decode(bytes) else {
                self.view.stats.dropped_stale += 1;
                return;
            };
            let now = Instant::now();
            if self.own_open_room().is_some() {
                let direct = self.view.direct;
                let Some(mapping) = self.host.iter_mut().flatten().find(|mapping| {
                    mapping.route.route == fragment.route && (mapping.route.ready || direct)
                }) else {
                    self.view.stats.dropped_stale += 1;
                    return;
                };
                if !mapping.route.ready {
                    // 已分配路由的首个公网数据报可能先于 GuestReady 到达。
                    mapping.route.awaiting_drain = true;
                    mapping.route.resume_after_drain(&mapping.socket, &mut self.recv_buffer, true, &mut self.view.stats);
                    if !mapping.route.ready {
                        self.view.stats.dropped_unready += 1;
                        return;
                    }
                }
                let Ok(Some(packet)) = assemble(&mut mapping.route, fragment, now, &mut self.view.stats) else { return; };
                match mapping.socket.try_send(&packet.payload) {
                    Ok(_) => {
                        mapping.route.traffic.sent = Some(now);
                        self.view.room_has_bidirectional |= mapping.route.traffic.observation(now).received;
                        self.view.stats.received += 1;
                    }
                    Err(error) if port_unreachable(&error) => {
                        if mapping.route.traffic.observation(now).sent {
                            mapping.route.traffic.unreachable = Some(now);
                        }
                        self.view.stats.dropped_unready += 1;
                    }
                    Err(_) => self.view.stats.dropped_congestion += 1,
                }
                return;
            }
            let Some(flow) = self.guest_flow.as_mut().filter(|flow| {
                flow.ready && flow.route == fragment.route && self.replacement.is_none()
            }) else {
                self.view.stats.dropped_stale += 1;
                return;
            };
            let Ok(Some(packet)) = assemble(flow, fragment, now, &mut self.view.stats) else { return; };
            match (self.guest.as_ref(), self.guest_source) {
                (Some(socket), Some(source)) => match socket.try_send_to(&packet.payload, source.address) {
                    Ok(_) => {
                        flow.traffic.received = Some(now);
                        self.view.stats.received += 1;
                    }
                    Err(_) => self.view.stats.dropped_congestion += 1,
                },
                _ => self.view.stats.dropped_unready += 1,
            }
        }
    }

    fn assemble(
        flow: &mut RouteState,
        fragment: Fragment<'_>,
        now: Instant,
        stats: &mut LanStats,
    ) -> io::Result<Option<Packet>> {
        let before = flow.assembler.pending_len();
        flow.assembler.expire(now);
        stats.dropped_stale += before.saturating_sub(flow.assembler.pending_len()) as u64;
        let packet = flow.assembler.push(fragment, now);
        if let Err(error) = &packet {
            if error.kind() == io::ErrorKind::WouldBlock {
                stats.dropped_congestion += 1;
            } else {
                stats.dropped_stale += 1;
            }
        }
        packet
    }

    #[derive(Default)]
    struct SendBudget {
        initial_space: usize,
        tracked_bytes: usize,
        queued: VecDeque<(MemberId, usize)>,
    }

    impl SendBudget {
        fn new(conn: &Connection) -> Self {
            Self { initial_space: conn.datagram_send_buffer_space(), ..Self::default() }
        }

        fn has_space(&mut self, guest: MemberId, free: usize, bytes: usize) -> bool {
            let in_use = self.initial_space.saturating_sub(free);
            while let Some((_, oldest)) = self.queued.front().copied() {
                if self.tracked_bytes.saturating_sub(oldest) < in_use {
                    break;
                }
                self.queued.pop_front();
                self.tracked_bytes -= oldest;
            }
            let mut guest_count = 0;
            let mut guest_bytes = 0;
            for (_, count) in self.queued.iter().filter(|(owner, _)| *owner == guest) {
                guest_count += 1;
                guest_bytes += count;
            }
            free >= bytes && guest_count < wire::MAX_PENDING_PACKETS
                && guest_bytes + bytes <= wire::MAX_PENDING_BYTES / wire::MAX_GUESTS
        }

        fn track(&mut self, guest: MemberId, bytes: usize) {
            if bytes != 0 {
                self.tracked_bytes += bytes;
                self.queued.push_back((guest, bytes));
            }
        }
    }

    fn send_datagram(
        conn: &Connection,
        route: Route,
        payload: &[u8],
        sequence: &mut u64,
        budget: &mut SendBudget,
        stats: &mut LanStats,
    ) -> bool {
        let Some(capacity) = conn.max_datagram_size() else {
            stats.dropped_oversize += 1;
            return false;
        };
        *sequence = sequence.wrapping_add(1).max(1);
        let packet = Packet { route, sequence: *sequence, payload: payload.to_vec() };
        let Ok(fragments) = wire::fragment_packet(&packet, capacity) else {
            stats.dropped_oversize += 1;
            return false;
        };
        // 预留帧管理开销，并按客机限制向共享 QUIC 缓冲的投递量。
        let required = fragments.iter().map(|fragment| fragment.len() + 64).sum();
        let free = conn.datagram_send_buffer_space();
        if !budget.has_space(route.flow.guest, free, required) {
            stats.dropped_congestion += 1;
            return false;
        }
        for fragment in fragments {
            if conn.send_datagram(Bytes::from(fragment)).is_err() {
                budget.track(route.flow.guest, free.saturating_sub(conn.datagram_send_buffer_space()));
                stats.dropped_congestion += 1;
                return false;
            }
        }
        budget.track(route.flow.guest, free.saturating_sub(conn.datagram_send_buffer_space()));
        stats.sent += 1;
        true
    }

    struct Recovery {
        deadline: Instant,
        attempts: u8,
        room: Option<RoomId>,
    }

    impl Recovery {
        fn remaining(&self) -> Duration {
            self.deadline.saturating_duration_since(Instant::now())
        }
    }

    fn terminal(error: LanError) -> bool {
        matches!(error, LanError::Certificate | LanError::Unauthorized | LanError::Version
            | LanError::Protocol | LanError::DirectRequestFailed)
    }

    fn expire_identity(local: &mut Local, identity: &mut Option<Identity>, recovery: &mut Option<Recovery>) {
        *identity = None;
        *recovery = None;
        local.view.recovery_remaining = None;
        local.forget_identity();
        local.error(LanError::ResumeUnavailable);
        local.phase(LanPhase::Failed);
    }

    async fn while_offline<F: std::future::Future>(
        local: &mut Local,
        shared: &Shared,
        stopped: &mut watch::Receiver<bool>,
        recovery: Option<&Recovery>,
        future: F,
    ) -> Option<F::Output> {
        tokio::pin!(future);
        let mut timer = interval(TICK);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            if *stopped.borrow() {
                return None;
            }
            tokio::select! {
                _ = stopped.changed() => return None,
                value = &mut future => return Some(value),
                _ = local.wait_local() => local.discard_local(),
                _ = timer.tick() => {
                    local.view.recovery_remaining = recovery.map(Recovery::remaining);
                    local.maintenance(Instant::now());
                    local.publish(shared, Instant::now());
                }
            }
        }
    }

    async fn manual_reconnect(
        local: &mut Local,
        shared: &Shared,
        stopped: &mut watch::Receiver<bool>,
        commands: &mut mpsc::Receiver<LanCommand>,
        identity: &mut Option<Identity>,
        recovery: &mut Option<Recovery>,
    ) -> bool {
        let mut timer = interval(TICK);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            if *stopped.borrow() {
                return false;
            }
            if recovery.as_ref().is_some_and(|window| window.remaining().is_zero()) {
                expire_identity(local, identity, recovery);
            }
            tokio::select! {
                _ = stopped.changed() => return false,
                command = commands.recv() => match command {
                    Some(command) if command.session == local.view.session && command.action == LanAction::Reconnect => return true,
                    Some(_) => {}
                    None => return false,
                },
                _ = local.wait_local() => local.discard_local(),
                _ = timer.tick() => {
                    local.view.recovery_remaining = recovery.as_ref().map(Recovery::remaining);
                    local.maintenance(Instant::now());
                    local.publish(shared, Instant::now());
                }
            }
        }
    }

    enum OnlineEvent {
        Control(Result<Message, LanError>),
        Datagram(Result<Bytes, quinn::ConnectionError>),
        Command(Option<LanCommand>),
        Local,
        Tick,
    }

    async fn online(
        local: &mut Local,
        shared: &Shared,
        stopped: &mut watch::Receiver<bool>,
        commands: &mut mpsc::Receiver<LanCommand>,
        link: &mut Link,
        initial_command: Option<Message>,
    ) -> Result<(), LanError> {
        let mut timer = interval(TICK);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut next_port_poll = Instant::now();
        #[cfg(target_os = "macos")]
        let mut port_poll = tokio::task::JoinSet::new();
        local.send_budget = SendBudget::new(&link.conn);
        if *stopped.borrow() {
            return Ok(());
        }
        if let Some(message) = initial_command {
            link.write(&message).await?;
        }
        if let Some(message) = local.next_ready_message() {
            link.write(&message).await?;
        }
        loop {
            if *stopped.borrow() {
                return Ok(());
            }
            let event = tokio::select! {
                _ = stopped.changed() => return Ok(()),
                message = link.control.recv() => OnlineEvent::Control(message.unwrap_or(Err(LanError::Network))),
                message = link.conn.read_datagram() => OnlineEvent::Datagram(message),
                command = commands.recv() => OnlineEvent::Command(command),
                _ = local.wait_local() => OnlineEvent::Local,
                _ = timer.tick() => OnlineEvent::Tick,
            };
            let message = match event {
                OnlineEvent::Control(message) => local.message(message?)?,
                OnlineEvent::Datagram(Ok(bytes)) => {
                    local.receive_datagram(&bytes);
                    None
                }
                OnlineEvent::Datagram(Err(_)) => return Err(LanError::Network),
                OnlineEvent::Command(Some(command)) => local.command(command),
                OnlineEvent::Command(None) => return Ok(()),
                OnlineEvent::Local => local.local_data(&link.conn),
                OnlineEvent::Tick => {
                    let now = Instant::now();
                    if local.command.is_some_and(|command| now.duration_since(command.started) >= HANDSHAKE_TIMEOUT)
                        || local.replacement.as_ref().is_some_and(|replacement| now.duration_since(replacement.started) >= HANDSHAKE_TIMEOUT)
                    {
                        // 不能确定已发出的命令是否生效，先恢复权威房间状态。
                        return Err(LanError::Network);
                    }
                    #[cfg(not(target_os = "macos"))]
                    if now >= next_port_poll {
                        if let Some(port) = local.view.host_port {
                            local.apply_ports(port, observed_game_ports());
                        }
                        next_port_poll = now + Duration::from_secs(1);
                    }
                    #[cfg(target_os = "macos")]
                    {
                        // 端口观察不阻塞单线程 QUIC 运行时；只接纳当前房间、目标端口的结果。
                        let room = local.own_open_room().map(|room| room.id);
                        if let Some(Ok((id, port, (ports, compatibility)))) = port_poll.try_join_next()
                            && room == Some(id) && local.view.host_port == Some(port)
                        {
                            local.apply_ports(port, ports);
                            local.view.compatibility_port_observed = compatibility;
                        }
                        if now >= next_port_poll && port_poll.is_empty()
                            && let (Some(id), Some(port)) = (room, local.view.host_port)
                        {
                            port_poll.spawn_blocking(move || (id, port, mac_ports::observe(port)));
                            next_port_poll = now + Duration::from_secs(3);
                        }
                    }
                    local.view.rtt_ms = Some(link.conn.rtt().as_millis().min(u128::from(u32::MAX)) as u32);
                    local.publish(shared, now);
                    for report in local.maintenance(now) {
                        if *stopped.borrow() {
                            return Ok(());
                        }
                        link.write(&report).await?;
                    }
                    None
                }
            };
            if let Some(message) = message {
                if *stopped.borrow() {
                    return Ok(());
                }
                link.write(&message).await?;
            }
            if let Some(message) = local.next_ready_message() {
                link.write(&message).await?;
            }
        }
    }

    pub(super) async fn run(
        request: LanStartRequest,
        session: u64,
        shared: Shared,
        mut commands: mpsc::Receiver<LanCommand>,
        mut stopped: watch::Receiver<bool>,
    ) {
        let mut local = Local::new(session, request.preferred_port, request.is_direct());
        let transport = match Transport::new(&request.server) {
            Ok(transport) => transport,
            Err(error) => {
                local.guest = None;
                local.error(error);
                local.phase(LanPhase::Failed);
                local.publish(&shared, Instant::now());
                return;
            }
        };
        let mut identity = None;
        let mut recovery: Option<Recovery> = None;
        let mut auto_open = request.is_direct();
        let mut auto_retry = false;
        let mut attempt = true;
        let mut terminal_failure = false;

        loop {
            if *stopped.borrow() {
                break;
            }
            if !attempt && !manual_reconnect(&mut local, &shared, &mut stopped, &mut commands, &mut identity, &mut recovery).await {
                break;
            }
            if recovery.as_ref().is_some_and(|window| window.remaining().is_zero()) {
                expire_identity(&mut local, &mut identity, &mut recovery);
                if attempt {
                    attempt = false;
                    local.publish(&shared, Instant::now());
                    continue;
                }
            }
            attempt = false;
            let resuming = identity.is_some();
            if let Some(window) = recovery.as_mut() {
                window.attempts = window.attempts.saturating_add(1);
                local.view.recovery_attempt = window.attempts.min(RECOVERY_ATTEMPTS);
                local.view.stats.recovery_attempts += 1;
                local.phase(LanPhase::Recovering);
            } else {
                local.view.recovery_attempt = 0;
                local.phase(LanPhase::Connecting);
            }
            local.clear_error();
            local.publish(&shared, Instant::now());
            let budget = recovery.as_ref().map_or(HANDSHAKE_TIMEOUT, |window| HANDSHAKE_TIMEOUT.min(window.remaining()));
            let deadline = tokio::time::Instant::now() + budget;
            let result = while_offline(
                &mut local, &shared, &mut stopped, recovery.as_ref(),
                tokio::time::timeout_at(deadline, transport.connect(&request, identity)),
            ).await;
            let Some(result) = result else { break; };
            let mut handshake = match result {
                Ok(Ok(handshake)) => Ok(handshake),
                Ok(Err(error)) => Err(error),
                Err(_) => Err(LanError::Network),
            };
            if let Ok(active) = &handshake {
                if let Err(error) = local.apply_handshake(active, resuming) {
                    // 在确认前拒绝不含本成员的快照，避免保留未经确认的路由。
                    active.conn.close(0u8.into(), b"");
                    handshake = Err(error);
                }
            }
            if resuming && let Ok(active) = &mut handshake {
                let confirmed = while_offline(
                    &mut local, &shared, &mut stopped, recovery.as_ref(),
                    tokio::time::timeout_at(deadline, active.confirm_resume()),
                ).await;
                match confirmed {
                    Some(Ok(Ok(snapshot))) => {
                        local.apply_members(snapshot);
                        local.view.connection = Some(active.connection);
                    }
                    Some(Ok(Err(error))) => handshake = Err(error),
                    Some(Err(_)) => handshake = Err(LanError::Network),
                    None => {
                        let _ = timeout(CONTROL_TIMEOUT, write_message(&mut active.send, &Message::Leave)).await;
                        break;
                    }
                }
            }
            match handshake {
                Ok(handshake) => {
                    let same_room = recovery.as_ref().is_some_and(|window| window.room == local.view.room.map(|room| room.id));
                    identity = Some(handshake.identity);
                    recovery = None;
                    local.view.recovery_remaining = None;
                    local.view.recovered = resuming && same_room;
                    local.guest_bind_error();
                    if resuming {
                        local.view.stats.recoveries += 1;
                        local.log(crate::text!("LAN 服务器连接已恢复", "The LAN server connection has recovered"));
                    }
                    local.phase(LanPhase::Connected);
                    let initial_command = if std::mem::take(&mut auto_open) {
                        local.command(LanCommand {
                            session,
                            expected_room: local.view.room.map(|room| room.id),
                            action: LanAction::OpenRoom,
                        })
                    } else {
                        None
                    };
                    local.publish(&shared, Instant::now());
                    let mut link = Link::new(handshake);
                    let outcome = online(&mut local, &shared, &mut stopped, &mut commands, &mut link, initial_command).await;
                    let disconnected_at = Instant::now();
                    local.disconnect();
                    if outcome.is_ok() || *stopped.borrow() {
                        local.phase(LanPhase::Stopping);
                        local.publish(&shared, disconnected_at);
                        link.close(outcome.is_ok()).await;
                        break;
                    }
                    let error = match outcome.unwrap_err() {
                        // 旧 Relay 会关闭控制流，瞬时网络中断也可能发生在开房确认前。
                        LanError::Network | LanError::Protocol if local.view.direct
                            && local.command.is_some_and(|command| command.action == LanAction::OpenRoom) =>
                        {
                            LanError::DirectRequestFailed
                        }
                        error => error,
                    };
                    link.close(terminal(error)).await;
                    if terminal(error) {
                        local.error(error);
                        terminal_failure = true;
                        break;
                    }
                    if error == LanError::ResumeUnavailable {
                        expire_identity(&mut local, &mut identity, &mut recovery);
                    } else {
                        recovery = Some(Recovery {
                            deadline: disconnected_at + wire::RESUME_TIMEOUT,
                            attempts: 0,
                            room: local.view.room.map(|room| room.id),
                        });
                        auto_retry = true;
                        attempt = true;
                    }
                }
                Err(error) => {
                    local.disconnect();
                    if terminal(error) {
                        local.error(error);
                        terminal_failure = true;
                        break;
                    }
                    if error == LanError::ResumeUnavailable || recovery.as_ref().is_some_and(|window| window.remaining().is_zero()) {
                        expire_identity(&mut local, &mut identity, &mut recovery);
                        auto_retry = false;
                    } else {
                        local.error(error);
                        attempt = auto_retry && recovery.as_ref().is_some_and(|window| window.attempts < RECOVERY_ATTEMPTS);
                        if attempt {
                            let backoff = Duration::from_millis(500).min(recovery.as_ref().map_or(Duration::ZERO, Recovery::remaining));
                            if while_offline(&mut local, &shared, &mut stopped, recovery.as_ref(), tokio::time::sleep(backoff)).await.is_none() {
                                break;
                            }
                        } else {
                            local.phase(LanPhase::Failed);
                            auto_retry = false;
                        }
                    }
                }
            }
            local.publish(&shared, Instant::now());
        }
        local.phase(if terminal_failure { LanPhase::Failed } else { LanPhase::Stopping });
        local.disconnect();
        local.guest = None;
        local.host.iter_mut().for_each(|mapping| *mapping = None);
        local.retired.clear();
        local.guest_flow = None;
        local.replacement = None;
        local.view.recovery_remaining = None;
        let _ = identity.take();
        transport.endpoint.close(0u8.into(), b"");
        let _ = timeout(CONTROL_TIMEOUT, transport.endpoint.wait_idle()).await;
        if !terminal_failure {
            local.phase(LanPhase::Stopped);
        }
        local.publish(&shared, Instant::now());
    }
}
