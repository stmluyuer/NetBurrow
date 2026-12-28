//! In-memory NB v1 relay.  A group exists only while one or more TCP clients
//! are connected; no group credential, payload, or remote endpoint is logged.

mod allowed_groups;
mod coordination;
mod diagnostics;
mod forwarding;
mod handover;
mod lan;
mod lan_identity;
#[path = "../../netburrow-protocol/transport/steam_io.rs"]
mod steam_io;
mod steam_tls;

pub use allowed_groups::AllowedGroups;
pub use lan::{Config as LanConfig, PublicConfig as LanPublicConfig};
pub use lan_identity::init_lan_identity;
pub use steam_tls::{SteamTlsConfig, init_steam_identity};

const GROUP_NOT_ALLOWED: &str = "group is not allowed";

use diagnostics::{Sample, Stats, increment};
use forwarding::{Direction, Flow, Kind, Member, Outlet, Trace, Waiting};
use handover::Handover;
use coordination::{Access, Transients, SecureWriter};
use netburrow_protocol::online::{self, Frame as Online};

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io::{self, ErrorKind},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use netburrow_protocol::{
    Datagram, Group, MemberStatus, Message, Packet, Peer, PeerStatus, Token, decode,
    decode_datagram, encode, encode_datagram, random_token, replayable, tcp_data_len, udp_data_len,
    FAST_RESUME_ENABLE, FAST_RESUME_OFFER, FAST_RESUME_PING, SESSION_FRAME_OVERHEAD,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
};

const DEFAULT_PORT: u16 = 24_872;
const DEFAULT_MAX_CLIENTS: usize = 1_024;
const DEFAULT_QUEUE_MESSAGES: usize = 320;
const DEFAULT_QUEUE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_TOTAL_QUEUE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PENDING_HANDSHAKES: usize = 64;
// Both Join and Resume contain 37 bytes, excluding the length prefix.
const MAX_HANDSHAKE_BODY: usize = 37;
// Clients send a heartbeat every second. Bound silence and incomplete frames so
// a lost FIN cannot keep an old socket attached throughout the recovery window.
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    pub allowed_groups: AllowedGroups,
    pub max_clients: usize,
    pub handshake_timeout: Duration,
    pub outgoing_messages: usize,
    pub outgoing_bytes: usize,
    pub total_outgoing_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
            allowed_groups: AllowedGroups::default(),
            max_clients: DEFAULT_MAX_CLIENTS,
            handshake_timeout: Duration::from_secs(10),
            outgoing_messages: DEFAULT_QUEUE_MESSAGES,
            outgoing_bytes: DEFAULT_QUEUE_BYTES,
            total_outgoing_bytes: DEFAULT_TOTAL_QUEUE_BYTES,
        }
    }
}

impl Config {
    pub fn validate(&self) -> io::Result<()> {
        if self.allowed_groups.is_empty() {
            return Err(invalid("a nonempty allowed-groups file is required"));
        }
        if self.max_clients == 0 {
            return Err(invalid("max_clients must be positive"));
        }
        if self.handshake_timeout.is_zero() {
            return Err(invalid("handshake_timeout must be positive"));
        }
        if self.outgoing_messages == 0 {
            return Err(invalid("outgoing_messages must be positive"));
        }
        if self.outgoing_bytes == 0 {
            return Err(invalid("outgoing_bytes must be positive"));
        }
        if self.total_outgoing_bytes < self.outgoing_bytes {
            return Err(invalid("total_outgoing_bytes must cover one client queue"));
        }
        Ok(())
    }

    pub fn validate_with_lan(&self, lan: &LanConfig) -> io::Result<()> {
        self.validate()?;
        self.check_lan_groups(lan)?;
        lan.validate()
    }

    fn check_lan_groups(&self, lan: &LanConfig) -> io::Result<()> {
        if self.allowed_groups.overlaps(&lan.allowed_groups) {
            return Err(invalid("Steam and LAN allowed-groups files must use different group codes"));
        }
        Ok(())
    }
}

pub struct RelayHandle {
    address: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<io::Result<()>>,
}

impl RelayHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.task
            .await
            .map_err(|error| io::Error::other(format!("relay task failed: {error}")))?
    }
}

/// Starts a relay and returns its bound address plus a graceful shutdown handle.
/// Supplying port zero is useful for loopback integration tests.
pub async fn spawn(config: Config) -> io::Result<RelayHandle> {
    let (tcp, udp, address) = bind_sockets(&config).await?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        run(tcp, udp, config, None, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });
    Ok(RelayHandle {
        address,
        shutdown: Some(shutdown_tx),
        task,
    })
}

/// Runs a relay until `shutdown` resolves.  This is the integration point for
/// a service wrapper that owns its own shutdown signal.
pub async fn serve<F>(config: Config, shutdown: F) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let (tcp, udp, _) = bind_sockets(&config).await?;
    run(tcp, udp, config, None, shutdown).await
}

/// 所有已配置的监听都成功绑定后才启动，并共享同一个停机信号。
pub async fn serve_with_lan<F>(config: Config, lan: LanConfig, shutdown: F) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    serve_configured(config, Some(lan), None, shutdown).await
}

/// 两个原版入口必须落在同一个 State；任一已配置入口不能启动则整体失败。
pub async fn serve_configured<F>(
    config: Config,
    lan: Option<LanConfig>,
    tls: Option<SteamTlsConfig>,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let tls = match tls {
        Some(tls) => Some(tls.listen(&config, lan.as_ref()).await?),
        None => None,
    };
    let Some(lan) = lan else {
        let (tcp, udp, _) = bind_sockets(&config).await?;
        return run(tcp, udp, config, tls, shutdown).await;
    };
    config.check_lan_groups(&lan)?;
    let (tcp, udp, _) = bind_sockets(&config).await?;
    let endpoint = lan.bind()?;
    let public_socket = lan.bind_public().await?;
    let (stopping, _) = watch::channel(false);
    let steam = run(tcp, udp, config, tls, wait_for_stop(stopping.subscribe()));
    let lan = lan::run(endpoint, public_socket, lan, wait_for_stop(stopping.subscribe()));
    tokio::pin!(steam, lan);

    tokio::select! {
        steam_result = &mut steam => {
            stopping.send_replace(true);
            steam_result.and(lan.await)
        }
        lan_result = &mut lan => {
            stopping.send_replace(true);
            lan_result.and(steam.await)
        }
        _ = shutdown => {
            stopping.send_replace(true);
            let (steam, lan) = tokio::join!(steam, lan);
            steam.and(lan)
        }
    }
}

async fn wait_for_stop(mut stopping: watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stopping| *stopping).await;
}

async fn bind_sockets(config: &Config) -> io::Result<(TcpListener, Arc<UdpSocket>, SocketAddr)> {
    config.validate()?;
    let tcp = TcpListener::bind(config.bind).await?;
    let address = tcp.local_addr()?;
    let udp = Arc::new(UdpSocket::bind(address).await?);
    Ok((tcp, udp, address))
}

async fn run<F>(
    tcp: TcpListener,
    udp: Arc<UdpSocket>,
    config: Config,
    tls: Option<steam_tls::Listener>,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut initial_state = State::new(config.total_outgoing_bytes);
    // 同进程的旧入口也要隔离成员重入与进程重启，不能只在启用 TLS 时换代。
    initial_state.next_client_id = netburrow_protocol::random_epoch()? >> 1;
    initial_state.revision = netburrow_protocol::random_epoch()? >> 1;
    initial_state.group_queue_limit = config.total_outgoing_bytes / config.allowed_groups.len();
    if let Some(tls) = &tls {
        initial_state.enable_secure(&config, tls.direct)?;
    }
    let state = Arc::new(Mutex::new(initial_state));
    let handshakes = Arc::new(Semaphore::new(config.max_clients.min(MAX_PENDING_HANDSHAKES)));
    let stats = state.lock().await.stats.clone();
    stats.start_logging()?;
    let port = tcp.local_addr()?.port();
    let max_clients = config.max_clients;
    let groups = config.allowed_groups.len();
    let secure = tls.is_some();
    let coordination = tls.as_ref().is_some_and(|t| t.direct);
    stats.event("INFO", "started", move || {
        format!("port={port} max_clients={max_clients} allowed_groups={groups} protocol=NBP1 member_status=true steam_tls={secure} direct_signaling={coordination}")
    });
    let (stopping, _) = watch::channel(false);
    let mut udp_task = tokio::spawn(udp_loop(udp, state.clone(), stopping.subscribe()));
    let mut clients = JoinSet::new();
    let mut summary = tokio::time::interval(Duration::from_secs(10));
    let mut last_summary = Instant::now();
    summary.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tokio::pin!(shutdown);

    let result = loop {
        tokio::select! {
            _ = &mut shutdown => break Ok(()),
            _ = summary.tick() => {
                let capture = {
                    let mut locked = state.lock().await;
                    let now = Instant::now();
                    let expired: Vec<_> = locked.clients.iter()
                        .filter(|(_, c)| c.resume_failed.load(Ordering::Acquire)
                            || c.detached_until.is_some_and(|deadline| now >= deadline))
                        .map(|(id, _)| *id).collect();
                    for id in expired {
                        locked.disconnect(id);
                    }
                    let capture = locked.capture(now.saturating_duration_since(last_summary));
                    last_summary = now;
                    capture
                };
                stats.publish(capture.sample());
            }
            result = &mut udp_task => {
                increment(&stats.io_failed);
                let failed = result.is_err();
                stats.event("ERROR", "udp_loop_stopped", move || format!("task_failed={failed}"));
                break Err(io::Error::other("UDP receive loop stopped"));
            }
            accepted = accept(&tcp, tls.as_ref()) => match accepted {
                Ok((stream, address, acceptor)) => {
                    increment(&stats.accepted);
                    if clients.len() >= config.max_clients.saturating_mul(2) {
                        increment(&stats.capacity_rejected);
                        drop(stream);
                    } else if let Ok(permit) = handshakes.clone().try_acquire_owned() {
                        clients.spawn(client_loop(stream, address, acceptor, state.clone(), config.clone(), stopping.subscribe(), permit));
                    } else {
                        increment(&stats.capacity_rejected);
                        drop(stream);
                    }
                }
                Err(error) => {
                    increment(&stats.io_failed);
                    let kind = error.kind();
                    stats.event("ERROR", "accept_failed", move || format!("kind={kind:?}"));
                    break Err(error);
                },
            },
            Some(result) = clients.join_next(), if !clients.is_empty() => {
                if result.is_err() {
                    increment(&stats.io_failed);
                    stats.event("ERROR", "client_task_failed", String::new);
                }
            },
        }
    };

    let _ = stopping.send(true);
    clients.abort_all();
    while clients.join_next().await.is_some() {}
    if !udp_task.is_finished() {
        udp_task.abort();
        let _ = udp_task.await;
    }
    let capture = state.lock().await.capture(last_summary.elapsed());
    let mut sample = capture.sample();
    sample.stopped = Some(result.is_ok());
    stats.publish(sample);
    stats.stop_logging().await;
    result
}

async fn accept(
    tcp: &TcpListener,
    tls: Option<&steam_tls::Listener>,
) -> io::Result<(TcpStream, SocketAddr, Option<tokio_rustls::TlsAcceptor>)> {
    if let Some(tls) = tls {
        tokio::select! {
            a = tls.socket.accept() => a.map(|(s, a)| (s, a, Some(tls.acceptor.clone()))),
            b = tcp.accept() => b.map(|(s, a)| (s, a, None)),
        }
    } else {
        tcp.accept().await.map(|(s, a)| (s, a, None))
    }
}

trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}

async fn client_loop(
    stream: TcpStream,
    remote: SocketAddr,
    acceptor: Option<tokio_rustls::TlsAcceptor>,
    state: Arc<Mutex<State>>,
    config: Config,
    mut stopping: watch::Receiver<bool>,
    handshake: OwnedSemaphorePermit,
) {
    let stats = state.lock().await.stats.clone();
    if let Err(error) = stream.set_nodelay(true) {
        increment(&stats.io_failed);
        let kind = error.kind();
        stats.event("ERROR", "tcp_nodelay_failed", move || format!("kind={kind:?}"));
        return;
    }
    let secure = acceptor.is_some();
    let deadline = tokio::time::Instant::now() + config.handshake_timeout;
    let mut stream: Box<dyn Socket> = if let Some(acceptor) = acceptor {
        let wire = steam_io::Wire::handshake(stream);
        match tokio::time::timeout_at(deadline, acceptor.accept(wire)).await {
            Ok(Ok(tls)) if tls.get_ref().1.alpn_protocol() == Some(online::ALPN) => {
                Box::new(steam_io::Stream::authenticated(tls))
            }
            _ => {
                increment(&stats.handshake_rejected);
                return;
            }
        }
    } else {
        Box::new(stream)
    };
    let limit = if secure { MAX_HANDSHAKE_BODY + 2 } else { MAX_HANDSHAKE_BODY };
    let first = tokio::select! {
        result = tokio::time::timeout_at(deadline, read_tcp_message_limited(&mut stream, limit)) => result,
        _ = stopping.changed() => return,
    };
    let Ok(Ok(first)) = first else {
        increment(&stats.handshake_rejected);
        let _ = tokio::time::timeout(config.handshake_timeout, write_tcp_message(
            &mut stream, &Message::Error("first message must be Join".into()),
        )).await;
        return;
    };
    if let Message::Online(Online::Check(group)) = &first {
        // 预检不分配成员、凭据或信令权限。
        if !secure { return; }
        let response = if config.allowed_groups.contains(group) {
            Message::Online(Online::Verified { direct: state.lock().await.direct })
        } else {
            Message::Error(GROUP_NOT_ALLOWED.into())
        };
        let _ = tokio::time::timeout_at(deadline, write_tcp_message(&mut stream, &response)).await;
        return;
    }
    if let Message::Join { group } = &first {
        if !config.allowed_groups.contains(group) {
            increment(&stats.handshake_rejected);
            stats.event("WARN", "group_rejected", String::new);
            let _ = tokio::time::timeout(config.handshake_timeout, write_tcp_message(
                &mut stream, &Message::Error(GROUP_NOT_ALLOWED.into()),
            )).await;
            return;
        }
    }

    let resumed = matches!(first, Message::Resume { .. });
    let mut challenge = None;
    let joined = {
        let mut locked = state.lock().await;
        match first {
            Message::Resume { client_id, key, received } => {
                let result = if locked.clients.get(&client_id).is_some_and(|c| c.access.is_some() != secure) {
                    // 明文会话和 TLS 会话双向隔离，禁止借交接挑战接管另一入口的身份。
                    Err(invalid("invalid resume session"))
                } else {
                    locked.resume(client_id, key, received, Instant::now())
                };
                if matches!(&result, Err(error) if error.kind() == ErrorKind::WouldBlock) {
                    let client = locked.clients.get_mut(&client_id).unwrap();
                    match client.handover.begin(client.generation) {
                        Ok(Some(proof)) => {
                            increment(&stats.handover_started);
                            challenge = Some((client_id, received, proof));
                        }
                        Ok(None) => {}
                        Err(_) => stats.event("WARN", "handover_challenge_failed", String::new),
                    }
                }
                result.and_then(|(id, _, members, notices)| {
                    // resume 已应用本轮接收水位。若还有真正未确认的成员屏障，
                    // 后续成员变化也已顺序入队；反复丢失 Resumed 不应挤满同一份刷新。
                    let client = &locked.clients[&id];
                    let generation = client.generation;
                    if !secure && client.pending_members.load(Ordering::Acquire) == 0
                        && locked.enqueue(id, Message::Members(members)).is_err()
                    {
                        locked.disconnect(id);
                        return Err(invalid("resume membership unavailable"));
                    }
                    locked.notices(notices);
                    locked.notify_secure(id);
                    Ok((id, generation))
                })
            }
            Message::Join { group } => {
                let slots = if secure {
                    config.outgoing_messages - config.outgoing_messages / 5
                } else { config.outgoing_messages };
                let (sender, receiver) = mpsc::channel(slots);
                let (closing, _) = watch::channel(false);
                locked.join(
                    group, remote.ip(), sender, closing, config.outgoing_bytes, config.max_clients,
                    secure,
                ).map(|(client_id, token, members, notices)| {
                    locked.clients.get_mut(&client_id).unwrap().receiver = Some(Arc::new(Mutex::new(receiver)));
                    if !secure {
                        let _ = locked.enqueue(client_id, Message::Welcome { client_id, udp_token: token });
                        let _ = locked.enqueue(client_id, Message::Members(members));
                    }
                    locked.notices(notices);
                    (client_id, 0)
                })
            }
            _ => Err(invalid("first message must be Join or Resume")),
        }
    };
    // 挑战只占这条已鉴权的新连接，不占用握手名额，也不让它拥有会话写端。
    drop(handshake);
    let (client_id, generation) = match joined {
        Ok(joined) => joined,
        Err(error) => {
            let reason = if resumed && error.kind() == ErrorKind::WouldBlock {
                increment(&stats.resume_pending);
                if let Some((client_id, received, proof)) = challenge
                    && !proof.exchange(&mut stream, &state, client_id, received).await
                {
                    return;
                }
                "session resume pending"
            } else if resumed {
                increment(&stats.resume_rejected);
                let kind = error.kind();
                stats.event("WARN", "session_resume_rejected", move || format!("kind={kind:?} reason={error}"));
                match kind {
                    ErrorKind::NotFound => netburrow_protocol::RESUME_REJOIN_ALLOWED,
                    ErrorKind::InvalidData => netburrow_protocol::RESUME_INVALID_PROGRESS,
                    _ => "session resume rejected",
                }
            } else {
                increment(&stats.capacity_rejected);
                "relay is full"
            };
            let _ = tokio::time::timeout(config.handshake_timeout,
                write_tcp_message(&mut stream, &Message::Error(reason.into()))).await;
            return;
        }
    };

    // 两半套接字和写入 future 都由同一作用域拥有。作用域退出后才允许接续，
    // 包括确认写出失败、读到半帧、写入超时和提前交接的情况。
    let terminal = attached(
        stream, client_id, generation, resumed, &state, stats, stopping,
    ).await;
    if terminal {
        let mut locked = state.lock().await;
        if locked.clients.get(&client_id).is_some_and(|c| c.generation == generation) {
            locked.disconnect(client_id);
        }
    } else {
        detach(client_id, generation, &state).await;
    }
}

async fn attached(
    mut stream: Box<dyn Socket>,
    client_id: u64,
    generation: u64,
    resumed: bool,
    state: &Arc<Mutex<State>>,
    stats: Arc<Stats>,
    mut stopping: watch::Receiver<bool>,
) -> bool {
    let (receiver, window, enabled, failed, mut closed, observe, secure) = {
        let locked = state.lock().await;
        let Some(client) = locked.clients.get(&client_id) else { return true };
        (
            client.receiver.as_ref().unwrap().clone(),
            client.window.clone(),
            client.recovery_enabled.clone(),
            client.resume_failed.clone(),
            client.closing.subscribe(),
            client.handover.observe(),
            client.access.as_ref().map(|access| (
                SecureWriter::new(state.clone(), client_id, generation, access),
                client.resume_key.expect("TLS session has a key"),
                locked.direct,
                locked.roster(client_id),
            )),
        )
    };
    if failed.load(Ordering::Acquire) || *closed.borrow() { return true; }
    if resumed {
        let received = window.lock().unwrap_or_else(|p| p.into_inner()).received_through();
        let response = Message::Resumed { client_id, received };
        if !matches!(tokio::time::timeout(CLIENT_WRITE_TIMEOUT,
            write_tcp_message(&mut stream, &response)).await, Ok(Ok(())))
        {
            increment(&stats.io_failed);
            return false;
        }
        if failed.load(Ordering::Acquire) || *closed.borrow() { return true; }
        stats.event("INFO", "session_resumed", move || format!("client={client_id} generation={generation}"));
    } else {
        increment(&stats.joined);
        stats.event("INFO", "joined", move || format!("client={client_id}"));
    }

    let secure_writer = if let Some((writer, key, direct, roster)) = secure {
        let handshake = async {
            if !resumed {
                write_tcp_message(&mut stream, &Message::Online(Online::Accepted {
                    own: client_id, key, direct,
                })).await?;
            }
            write_tcp_message(&mut stream, &Message::Online(Online::Current(roster))).await
        };
        if !matches!(tokio::time::timeout(CLIENT_WRITE_TIMEOUT, handshake).await, Ok(Ok(()))) {
            increment(&stats.io_failed);
            return !resumed;
        }
        Some(writer)
    } else { None };
    let is_secure = secure_writer.is_some();
    let wake = secure_writer.as_ref().map(SecureWriter::notifier);
    let (mut reader, writer) = tokio::io::split(stream);
    let write = writer_loop(
        writer, receiver, stopping.clone(), closed.clone(), stats.clone(),
        window.clone(), enabled.clone(), failed.clone(), secure_writer, generation,
    );
    tokio::pin!(write, observe);
    let mut allow_handover = true;
    loop {
        if failed.load(Ordering::Acquire) || *closed.borrow() {
            return true;
        }
        let incoming = tokio::select! {
            biased;
            _ = stopping.changed() => return false,
            _ = closed.changed() => return true,
            _ = &mut write => return failed.load(Ordering::Acquire),
            message = tokio::time::timeout(CLIENT_READ_TIMEOUT, read_tcp_message(&mut reader)) => message,
            // 信号到达本身不取消 read_exact。观察期结束与完整帧同时就绪时，优先处理帧。
            _ = &mut observe, if allow_handover => {
                increment(&stats.handover_released);
                stats.event("INFO", "handover_released", move || format!("client={client_id} generation={generation}"));
                return false;
            }
        };
        let mut message = match incoming.unwrap_or_else(|_| {
            Err(io::Error::new(ErrorKind::TimedOut, "TCP receive deadline"))
        }) {
            Ok(message) => message,
            Err(error) => {
                let kind = error.kind();
                if kind != ErrorKind::UnexpectedEof { increment(&stats.io_failed); }
                stats.event("INFO", "read_closed", move || format!("client={client_id} kind={kind:?}"));
                return matches!(kind, ErrorKind::InvalidData | ErrorKind::InvalidInput);
            }
        };
        {
            let started = Instant::now();
            let mut locked = state.lock().await;
            stats.lock_wait_peak_us.fetch_max(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            let Some(client) = locked.clients.get_mut(&client_id) else { return true };
            if client.generation != generation || failed.load(Ordering::Acquire) {
                return true;
            }
            if client.handover.progress() {
                allow_handover = false;
                increment(&stats.handover_cancelled);
                stats.event("INFO", "handover_cancelled", move || format!("client={client_id} generation={generation}"));
            }
        }

        let mut sequence = None;
        match &message {
            Message::SessionAck(n) => {
                if window.lock().unwrap_or_else(|p| p.into_inner()).acknowledge(*n).is_err() {
                    return true;
                }
                if let Some(wake) = &wake { wake(); }
                continue;
            }
            Message::SessionFrame { sequence: n, body } => {
                if !enabled.load(Ordering::Acquire) { return true; }
                let classification = window.lock().unwrap_or_else(|p| p.into_inner()).classify(*n);
                match classification {
                    Ok(false) => {
                        increment(&stats.sequence_duplicate);
                        let through = window.lock().unwrap_or_else(|p| p.into_inner()).received_through();
                        if state.lock().await.enqueue(client_id, Message::SessionAck(through)).is_err() {
                            return false;
                        }
                        continue;
                    }
                    Ok(true) => {}
                    Err(_) => {
                        if *n == 0 {
                            increment(&stats.protocol_rejected);
                        } else {
                            increment(&stats.sequence_gap);
                        }
                        return true;
                    }
                }
                sequence = Some(*n);
                let Ok(inner) = netburrow_protocol::decode_session_body(body) else { return true };
                if !matches!(inner, Message::Data(_) | Message::Bind { .. } | Message::Leave) {
                    increment(&stats.protocol_rejected);
                    return true;
                }
                message = inner;
            }
            _ => {}
        }
        if is_secure && sequence.is_none() && replayable(&message) && !matches!(message, Message::Leave) {
            return true;
        }
        match message {
            Message::Data(ref packet) if is_secure && sequence.is_some() && *packet == online::retired_record() => {
                // 原序号对应的兼容关系已失效，此项不是一条新游戏消息。
            }
            Message::Online(frame) => {
                if !is_secure { return true; }
                state.lock().await.coordinate(client_id, frame);
            }
            Message::Data(packet) => {
                let origin = Origin::Tcp { sequenced: sequence.is_some() };
                match execute_route(client_id, Route::Incoming { packet, origin }, state, None).await {
                    Delivery::Accepted => {}
                    Delivery::Retry => return false,
                    Delivery::Terminal => return true,
                }
            }
            other => {
                if handle_tcp_message(client_id, other, state).await { return true; }
            }
        }
        if failed.load(Ordering::Acquire) { return true; }
        if let Some(n) = sequence {
            if window.lock().unwrap_or_else(|p| p.into_inner()).received(n).is_err() {
                return true;
            }
            if state.lock().await.enqueue(client_id, Message::SessionAck(n)).is_err() {
                return false;
            }
        }
    }
}

async fn handle_tcp_message(client_id: u64, message: Message, state: &Arc<Mutex<State>>) -> bool {
    let mut locked = state.lock().await;
    match message {
        Message::Bind { steam_id, epoch } => {
            match locked.bind(client_id, steam_id, epoch, Instant::now()) {
                Ok(notices) => {
                    let bound = steam_id != 0 && epoch != 0;
                    locked.stats.event("INFO", "game_binding", move || {
                        format!("client={client_id} bound={bound}")
                    });
                    locked.notices(notices);
                }
                Err(text) => locked.send_error(client_id, text),
            }
        }
        Message::Status(status) => {
            match locked.report_status(client_id, status, Instant::now()) {
                Ok(notices) => locked.notices(notices),
                Err(text) => locked.send_error(client_id, text),
            }
        }
        Message::Ping(FAST_RESUME_PING) => {
            if locked.enqueue(client_id, Message::Pong(FAST_RESUME_OFFER)).is_ok() {
                if let Some(client) = locked.clients.get_mut(&client_id) {
                    client.handover.offered();
                }
            }
        }
        Message::Ping(value) => {
            let _ = locked.enqueue(client_id, Message::Pong(value));
            if locked.clients.get(&client_id).is_some_and(|c| c.access.is_some()) {
                // TLS 入口在首次握手已经确定能力与恢复身份，不再解释旧 Ping 扩展。
                return false;
            }
            match value {
                FAST_RESUME_ENABLE => {
                    if let Some(client) = locked.clients.get_mut(&client_id) {
                        client.handover.enable();
                    }
                }
                netburrow_protocol::RECOVERY_PING => {
                    let Some(client) = locked.clients.get(&client_id) else { return true };
                    let key = match client.resume_key {
                        Some(key) => key,
                        None => match random_token() {
                            Ok(key) => key,
                            Err(_) => {
                                locked.stats.event("WARN", "recovery_offer_failed", String::new);
                                return false;
                            }
                        }
                    };
                    if locked.enqueue(client_id, Message::RecoveryOffer(key)).is_ok() {
                        locked.clients.get_mut(&client_id).unwrap().resume_key = Some(key);
                    }
                }
                netburrow_protocol::DIAGNOSTICS_PING => {
                    if let Some(client) = locked.clients.get_mut(&client_id) {
                        let changed = !client.diagnostics;
                        client.diagnostics = true;
                        let group = client.group;
                        if changed {
                            locked.notices(locked.diagnostic_notices(group));
                        }
                    }
                }
                _ => {}
            }
        }
        Message::PeerProbe(mut probe) => {
            if let Some(target) = locked.probe_target(client_id, &mut probe, Instant::now()) {
                let _ = locked.enqueue(target, Message::PeerProbe(probe));
            }
        }
        Message::Leave => return true,
        Message::Join { .. } => {
            locked.send_error(client_id, "Join is only valid during handshake");
            return true;
        }
        _ => locked.send_error(client_id, "message is not accepted from a client"),
    }
    false
}

async fn udp_loop(
    udp: Arc<UdpSocket>,
    state: Arc<Mutex<State>>,
    mut stopping: watch::Receiver<bool>,
) {
    let stats = state.lock().await.stats.clone();
    let mut buffer = vec![0; netburrow_protocol::UDP_LIMIT + 1];
    loop {
        tokio::select! {
            received = udp.recv_from(&mut buffer) => {
                let (length, source) = match received {
                    Ok(value) => value,
                    Err(error) => {
                        let kind = error.kind();
                        stats.event("ERROR", "udp_receive_failed", move || format!("kind={kind:?}"));
                        return;
                    }
                };
                let Ok(datagram) = decode_datagram(&buffer[..length]) else {
                    increment(&stats.udp_invalid);
                    continue;
                };
                match datagram {
                    Datagram::Bind { client_id, token } => {
                        let bound = state.lock().await.bind_udp(client_id, token, source);
                        if bound {
                            if let Ok(reply) = encode_datagram(&Datagram::Bound { client_id }) {
                                if udp.send_to(&reply, source).await.is_err() { increment(&stats.io_failed); }
                            }
                        } else {
                            increment(&stats.udp_bind_rejected);
                        }
                    }
                    Datagram::Data { client_id, token, packet } => {
                        let route = Route::Incoming { packet, origin: Origin::Udp { token, address: source } };
                        execute_route(client_id, route, &state, Some(&udp)).await;
                    }
                    Datagram::Bound { .. } => { increment(&stats.udp_invalid); }
                }
            }
            changed = stopping.changed() => {
                if changed.is_ok() && *stopping.borrow() { return; }
            }
        }
    }
}

async fn execute_route(
    client_id: u64,
    route: Route,
    state: &Arc<Mutex<State>>,
    udp: Option<&Arc<UdpSocket>>,
) -> Delivery {
    let started = Instant::now();
    let (address, datagram, flow, stats) = {
        let mut locked = state.lock().await;
        locked.stats.lock_wait_peak_us.fetch_max(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        // 目标和游戏代次的检查、TCP 入队与成员通知共用同一临界区。
        let (route, sequenced, flow) = if let Route::Incoming { packet, origin } = route {
            let payload = packet.payload.len();
            let kind = (packet.send_type <= 3).then(|| Kind::of(&packet));
            let (route, wire, via_udp, sequenced) = match origin {
                Origin::Tcp { sequenced } => {
                    increment(&locked.stats.tcp_data_received);
                    let wire = tcp_data_len(&packet) + if sequenced { SESSION_FRAME_OVERHEAD } else { 0 };
                    (locked.route_tcp(client_id, packet), wire, false, sequenced)
                }
                Origin::Udp { token, address } => {
                    increment(&locked.stats.udp_data_received);
                    let wire = udp_data_len(&packet);
                    let route = locked.route_udp(client_id, token, address, packet);
                    if matches!(route, Route::Rejected("connection is not active" | "UDP endpoint is not bound")) {
                        increment(&locked.stats.udp_invalid);
                        return Delivery::Accepted;
                    }
                    (route, wire, true, false)
                }
            };
            let target = match &route {
                Route::Tcp { target, .. } | Route::Udp { target, .. } => Some(*target),
                _ => None,
            };
            if target.is_some() {
                // 旧端仅在本机 IpcReady 已确认后才会上行游戏数据。身份、代次、UDP
                // 端点均已校验；在同一把成员锁下先给所有接收方排入屏障，再排这份首包。
                locked.confirm_legacy_receiver(client_id);
            }
            let flow = locked.direction(client_id, target);
            if let Some(flow) = &flow {
                flow.received(kind, payload, via_udp, wire);
                match &route {
                    Route::Tcp { .. } | Route::Udp { .. } => flow.routed.add(wire),
                    Route::Rejected(_) => flow.rejected.add(wire),
                    Route::TargetUnavailable => flow.unavailable.add(wire),
                    Route::TargetEpochExpired => flow.expired.add(wire),
                    Route::Incoming { .. } => unreachable!(),
                }
                if via_udp && matches!(route, Route::Tcp { .. }) {
                    flow.udp_to_tcp_unbound.add(wire);
                }
            }
            (route, sequenced, flow)
        } else {
            (route, false, None)
        };
        match route {
            Route::Tcp { target, message } => {
                return locked.forward_tcp(client_id, target, message, sequenced, flow);
            }
            Route::Udp { address, datagram, .. } => (address, datagram, flow, locked.stats.clone()),
            Route::Rejected(text) => {
                locked.send_error(client_id, text);
                return if sequenced { Delivery::Terminal } else { Delivery::Accepted };
            }
            Route::TargetUnavailable => {
                increment(&locked.stats.target_unavailable);
                return Delivery::Accepted;
            }
            Route::TargetEpochExpired => {
                increment(&locked.stats.target_epoch_expired);
                return Delivery::Accepted;
            }
            Route::Incoming { .. } => unreachable!(),
        }
    };
    let Some(socket) = udp else { return Delivery::Terminal };
    let bytes = match encode_datagram(&datagram) {
        Ok(bytes) => bytes,
        Err(_) => {
            increment(&stats.udp_invalid);
            if let (Some(flow), Datagram::Data { packet, .. }) = (&flow, &datagram) {
                flow.invalid.add(udp_data_len(packet));
            }
            state.lock().await.send_error(client_id, "invalid UDP data");
            return Delivery::Terminal;
        }
    };
    if let Some(flow) = &flow {
        flow.udp_attempted.add(bytes.len());
    }
    match socket.send_to(&bytes, address).await {
        Ok(sent) if sent == bytes.len() => {
            increment(&stats.udp_data_sent);
            if let Some(flow) = flow { flow.udp_written.add(sent); }
        }
        result => {
            increment(&stats.io_failed);
            if let Some(flow) = flow {
                if result.is_err_and(|error| error.kind() == ErrorKind::WouldBlock) {
                    flow.udp_would_block.add(bytes.len());
                } else {
                    flow.udp_failed.add(bytes.len());
                }
            }
        }
    }
    Delivery::Accepted
}

impl State {
    fn forward_tcp(
        &mut self,
        source: u64,
        target: u64,
        message: Message,
        sequenced: bool,
        flow: Option<Arc<Flow>>,
    ) -> Delivery {
        let Message::Data(packet) = &message else { return Delivery::Terminal };
        let unreliable = matches!(packet.send_type, 0 | 1);
        let framed = !unreliable && self.clients.get(&target).is_some_and(Client::framing);
        let bytes = tcp_data_len(packet) + if framed { SESSION_FRAME_OVERHEAD } else { 0 };
        let Err(error) = self.enqueue_tracked(target, message, flow.clone(), Some(source)) else {
            return Delivery::Accepted;
        };
        if let Some(flow) = &flow {
            match error {
                QueueError::Full("messages") => &flow.full_messages,
                QueueError::Full("client_bytes") => &flow.full_client_bytes,
                QueueError::Full("group_bytes") => &flow.full_group_bytes,
                QueueError::Full("total_bytes") => &flow.full_total_bytes,
                QueueError::Full(_) => unreachable!(),
                QueueError::Closed => &flow.closed,
                QueueError::Invalid => &flow.invalid,
            }.add(bytes);
        }
        match error {
            QueueError::Full(_) if unreliable => {
                increment(&self.stats.unreliable_rejected);
                return Delivery::Accepted;
            }
            QueueError::Full("group_bytes" | "total_bytes") if sequenced
                && bytes <= Priority::Reliable.ceiling(self.group_queue_limit)
                && bytes <= Priority::Reliable.ceiling(self.total_queue_limit) =>
            {
                // 共享容量暂时不足不归责某个接收者。来源重连时按未推进的水位重试；
                // 单帧永远装不下则不能靠重连解决。
                self.stats.event("WARN", "shared_capacity_retry", move || {
                    format!("from={source} to={target} bytes={bytes}")
                });
                return Delivery::Retry;
            }
            QueueError::Invalid => {
                self.send_error(source, "invalid TCP data");
                return if sequenced { Delivery::Terminal } else { Delivery::Accepted };
            }
            _ => {}
        }
        let fits = self.clients.get(&target).is_some_and(|client| {
            bytes <= Priority::Reliable.ceiling(client.max_queued_bytes)
                && bytes <= Priority::Reliable.ceiling(self.group_queue_limit)
                && bytes <= Priority::Reliable.ceiling(self.total_queue_limit)
        });
        self.disconnect(target);
        let reason = if fits && matches!(error, QueueError::Full("messages" | "client_bytes")) {
            "target connection is slow"
        } else {
            "target connection closed"
        };
        self.send_error(source, reason);
        // 该目标已被移除，来源重连也不能继续旧关系。保留其它关系并顺序推进
        // 逐跳水位；Error 和成员移除表明结果未知，不等于对端工具已接纳。
        Delivery::Accepted
    }

    fn send_error(&self, client_id: u64, text: &'static str) {
        increment(&self.stats.protocol_rejected);
        if !self.clients.contains_key(&client_id) { return; }
        self.stats.event("WARN", "protocol_rejected", move || {
            format!("client_id={client_id} reason={text}")
        });
        let _ = self.enqueue(client_id, Message::Error(text.into()));
    }
}

async fn detach(client_id: u64, generation: u64, state: &Arc<Mutex<State>>) {
    let mut locked = state.lock().await;
    let Some(client) = locked.clients.get_mut(&client_id) else { return };
    if client.generation != generation {
        return;
    }
    if client.recovery_enabled.load(Ordering::Acquire) && !client.resume_failed.load(Ordering::Acquire) {
        // 重复清理不能延长恢复期限；已经失去恢复资格的会话仍须移除。
        if client.detached_until.is_some() {
            return;
        }
        client.detached_until = Some(Instant::now() + netburrow_protocol::RECOVERY_TIMEOUT);
        client.connection = Arc::new(());
        client.udp_address = None;
        if let Some(access) = &mut client.access {
            access.lost();
        }
        locked.notify_secure(client_id);
        locked.stats.event("WARN", "session_detached", move || {
            format!("client={client_id} generation={generation} recovery_seconds={}", netburrow_protocol::RECOVERY_TIMEOUT.as_secs())
        });
    } else {
        locked.disconnect(client_id);
    }
}

async fn write_outbound(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &Message,
    mut writing: Option<forwarding::Writing>,
    stats: &Stats,
    failed: &AtomicBool,
    relation: Option<&Relation>,
) -> bool {
    let sending = async {
        use std::{pin::Pin, task::Poll};
        let bytes = encode(message)?;
        let mut offset = 0;
        std::future::poll_fn(|cx| loop {
            if relation.is_some_and(|r| !r.live(offset > 0)) {
                return Poll::Ready(Err(io::Error::from(ErrorKind::Interrupted)));
            }
            let socket = Pin::new(&mut *writer);
            if offset == bytes.len() {
                return socket.poll_flush(cx);
            }
            let n = std::task::ready!(socket.poll_write(cx, &bytes[offset..]))?;
            if n == 0 { return Poll::Ready(Err(io::Error::from(ErrorKind::WriteZero))); }
            offset += n;
        }).await
    };
    let result = tokio::time::timeout(CLIENT_WRITE_TIMEOUT, sending).await;
    let kind = match result {
        Ok(Ok(())) => {
            if let Some(writing) = &mut writing {
                writing.complete = true;
            }
            return true;
        }
        Ok(Err(error)) => error.kind(),
        Err(_) => ErrorKind::TimedOut,
    };
    if matches!(kind, ErrorKind::InvalidInput | ErrorKind::InvalidData) {
        failed.store(true, Ordering::Release);
    }
    increment(&stats.io_failed);
    stats.event("WARN", "write_closed", move || format!("kind={kind:?}"));
    false
}

#[cfg(test)]
async fn resumable_writer_loop(
    writer: tokio::net::tcp::OwnedWriteHalf,
    receiver: Arc<Mutex<mpsc::Receiver<Queued>>>,
    stopping: watch::Receiver<bool>,
    closed: watch::Receiver<bool>,
    stats: Arc<Stats>,
    window: SharedWindow,
    enabled: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
) {
    writer_loop(writer, receiver, stopping, closed, stats, window, enabled, failed, None, 0).await
}

async fn writer_loop(
    mut writer: impl AsyncWrite + Unpin,
    receiver: Arc<Mutex<mpsc::Receiver<Queued>>>,
    mut stopping: watch::Receiver<bool>,
    mut closed: watch::Receiver<bool>,
    stats: Arc<Stats>,
    window: SharedWindow,
    enabled: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    mut secure: Option<SecureWriter>,
    generation: u64,
) {
    if failed.load(Ordering::Acquire) || *closed.borrow() { return; }
    let replay = window.lock().unwrap_or_else(|p| p.into_inner()).replay();
    for (sequence, mut body, mut trace, mut relation) in replay {
        if failed.load(Ordering::Acquire) || *closed.borrow() { return; }
        if sequence <= window.lock().unwrap_or_else(|p| p.into_inner()).snapshot().acknowledged_through {
            continue;
        }
        if relation.as_ref().is_some_and(|r| !r.live(false)) {
            // 已占号不可抽掉。保留原逐跳序号，但不把失效游戏的载荷交给旧映射，
            // 更不能替换为当前成员的地址。空身份记录不属于游戏写出统计。
            let Ok(empty) = encode(&Message::Data(online::retired_record())) else {
                failed.store(true, Ordering::Release);
                return;
            };
            body = empty;
            trace = None;
            relation = None;
        }
        let writing = trace.map(|trace| trace.writing(body.len() + SESSION_FRAME_OVERHEAD, true));
        let message = Message::SessionFrame { sequence, body };
        if !write_outbound(&mut writer, &message, writing, &stats, &failed, relation.as_ref()).await { return; }
        window.lock().unwrap_or_else(|p| p.into_inner()).mark_written(sequence);
    }
    let mut prefer_secure = false;
    loop {
        let next = async { receiver.lock().await.recv().await };
        let transient = async {
            match &mut secure {
                Some(secure) => secure.next().await,
                None => std::future::pending().await,
            }
        };
        // 两个出口都忙时交替。身份屏障待确认期间 secure.next 自己停在门前。
        let pick = async {
            if prefer_secure {
                tokio::select! {
                    biased;
                    item = transient => Err(item),
                    item = next => Ok(item),
                }
            } else {
                tokio::select! {
                    biased;
                    item = next => Ok(item),
                    item = transient => Err(item),
                }
            }
        };
        let selected = tokio::select! {
            biased;
            _ = stopping.changed() => return,
            _ = closed.changed() => return,
            item = pick => item,
        };
        prefer_secure = selected.is_ok();
        let item = match selected {
            Ok(item) => item,
            Err(item) => {
                let Some(item) = item else { return };
                if failed.load(Ordering::Acquire) || *closed.borrow() { return; }
                match tokio::time::timeout(CLIENT_WRITE_TIMEOUT, item.write(&mut writer)).await {
                    Ok(Ok(true)) => increment(&stats.pair_written),
                    Ok(Ok(false)) => increment(&stats.pair_rejected),
                    _ => { increment(&stats.io_failed); return; }
                }
                continue;
            }
        };
        let Some(Queued { message, charge, waiting, connection }) = item else { return };
        // 兼容可靠数据和身份屏障不能抽号；实时包、旧探测和非持久控制不跨接续。
        if connection.is_some_and(|issued| issued != generation) { continue; }
        let relation = charge.relation.clone();
        if relation.as_ref().is_some_and(|r| !r.live(false)) { continue; }
        if failed.load(Ordering::Acquire) || *closed.borrow() { return; }
        let offer = matches!(message, Message::RecoveryOffer(_));
        let game_data = matches!(message, Message::Data(_));
        let (outbound, immediate_charge) = if enabled.load(Ordering::Acquire) && replayable(&message) {
            let Ok(body) = encode(&message) else {
                failed.store(true, Ordering::Release);
                increment(&stats.queue_invalid);
                return;
            };
            let trace = waiting.as_ref().map(|waiting| waiting.trace.clone());
            let retained = window.lock().unwrap_or_else(|p| p.into_inner())
                .retain_charged(body.clone(), charge, trace);
            let sequence = match retained {
                Ok(sequence) => sequence,
                Err(error) => {
                    failed.store(true, Ordering::Release);
                    let kind = error.kind();
                    stats.event("WARN", "replay_retention_failed", move || format!("kind={kind:?}"));
                    return;
                }
            };
            (Message::SessionFrame { sequence, body }, None)
        } else {
            (message, Some(charge))
        };
        let writing = waiting.map(Waiting::begin);
        if !write_outbound(&mut writer, &outbound, writing, &stats, &failed, relation.as_ref()).await { return; }
        drop(immediate_charge);
        if let Message::SessionFrame { sequence, .. } = outbound {
            window.lock().unwrap_or_else(|p| p.into_inner()).mark_written(sequence);
        }
        if offer {
            enabled.store(true, Ordering::Release);
        }
        if game_data {
            increment(&stats.tcp_data_written);
        }
    }
}

async fn read_tcp_message<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Message> {
    read_tcp_message_limited(reader, netburrow_protocol::MAX_FRAME - 4).await
}

async fn read_tcp_message_limited<R: AsyncRead + Unpin>(reader: &mut R, maximum: usize) -> io::Result<Message> {
    let length = reader.read_u32().await? as usize;
    if !(5..=maximum).contains(&length) {
        return Err(invalid("invalid frame length"));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    decode(&body)
}

async fn write_tcp_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Message,
) -> io::Result<()> {
    writer.write_all(&encode(message)?).await?;
    writer.flush().await
}

struct State {
    next_client_id: u64,
    revision: u64,
    transients: Option<Transients>,
    direct: bool,
    clients: HashMap<u64, Client>,
    queued_total: Arc<AtomicUsize>,
    total_queue_limit: usize,
    group_queue_limit: usize,
    group_budgets: HashMap<Group, Arc<AtomicUsize>>,
    directions: HashMap<Direction, Arc<Flow>>,
    stats: Arc<Stats>,
}

type SharedWindow = Arc<std::sync::Mutex<ReplayWindow>>;

struct Capture {
    totals: Sample,
    outlets: Vec<(Member, usize, Arc<Outlet>, SharedWindow)>,
    directions: Vec<(Direction, Arc<Flow>)>,
}

impl Capture {
    fn sample(mut self) -> Sample {
        // 只在成员表锁外访问各自的重放窗口，日志线程不持有游戏包或这些锁。
        for (member, waiting, outlet, window) in self.outlets {
            let mut window = window.lock().unwrap_or_else(|p| p.into_inner());
            let snapshot = window.snapshot();
            let peak = window.take_ack_peak();
            drop(window);
            self.totals.outlets.push(outlet.snapshot(member, waiting, snapshot, peak));
        }
        self.totals.flows = self.directions.into_iter()
            .filter_map(|(direction, flow)| flow.snapshot(direction))
            .collect();
        self.totals
    }
}

#[derive(Default)]
struct ReplayWindow {
    frames: netburrow_protocol::resume::Window,
    retained: VecDeque<Retained>,
}

struct Retained {
    sequence: u64,
    charge: Charge,
    trace: Option<Trace>,
}

impl ReplayWindow {
    fn can_resume(&self, received: u64) -> bool {
        let acknowledged = self.frames.snapshot().acknowledged_through;
        received >= acknowledged && received - acknowledged <= self.frames.pending_len() as u64
    }

    fn retain_charged(&mut self, body: Vec<u8>, charge: Charge, trace: Option<Trace>) -> io::Result<u64> {
        let sequence = self.frames.retain(body)?;
        self.retained.push_back(Retained { sequence, charge, trace });
        Ok(sequence)
    }

    fn acknowledge(&mut self, through: u64) -> io::Result<()> {
        self.frames.acknowledge(through)?;
        while self.retained.front().is_some_and(|entry| entry.sequence <= through) {
            self.retained.pop_front();
        }
        Ok(())
    }

    fn replay(&self) -> Vec<(u64, Vec<u8>, Option<Trace>, Option<Relation>)> {
        self.frames.pending().into_iter().enumerate()
            .map(|(index, (sequence, body))| {
                let retained = self.retained.get(index);
                let trace = retained.and_then(|entry| entry.trace.clone());
                let relation = retained.and_then(|entry| entry.charge.relation.clone());
                (sequence, body, trace, relation)
            })
            .collect()
    }
}

impl std::ops::Deref for ReplayWindow {
    type Target = netburrow_protocol::resume::Window;
    fn deref(&self) -> &Self::Target { &self.frames }
}

impl std::ops::DerefMut for ReplayWindow {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.frames }
}

struct Client {
    access: Option<Access>,
    projection: u64,
    identity: Arc<()>,
    connection: Arc<()>,
    legacy_ready: bool,
    receiver: Option<Arc<Mutex<mpsc::Receiver<Queued>>>>,
    window: SharedWindow,
    recovery_enabled: Arc<AtomicBool>,
    resume_failed: Arc<AtomicBool>,
    resume_key: Option<Token>,
    detached_until: Option<Instant>,
    generation: u64,
    handover: Handover,
    binding: u64,
    pending_members: Arc<AtomicUsize>,
    outlet: Arc<Outlet>,
    diagnostics: bool,
    probe_window: Option<Instant>,
    probe_count: u32,
    group: Group,
    token: Token,
    ip: IpAddr,
    steam_id: u64,
    epoch: u64,
    udp_address: Option<SocketAddr>,
    output: mpsc::Sender<Queued>,
    queued_bytes: Arc<AtomicUsize>,
    group_queued_bytes: Arc<AtomicUsize>,
    max_queued_bytes: usize,
    closing: watch::Sender<bool>,
    status_subscribed: bool,
    last_status_at: Option<Instant>,
    reported_status: Option<ReportedStatus>,
}

impl Client {
    fn member(&self, id: u64) -> Member {
        Member { id, generation: self.generation, binding: self.binding }
    }

    fn framing(&self) -> bool {
        // RecoveryOffer 成功入队后，所有后续可重放帧都排在它后面。
        self.resume_key.is_some() || self.recovery_enabled.load(Ordering::Acquire)
    }
}

struct ReportedStatus {
    status: MemberStatus,
    game_epoch: u64,
    reported_at: Instant,
}

struct Submission {
    message: Message,
    connection: Option<u64>,
    relation: Option<Relation>,
    framed: bool,
    members: Option<Arc<AtomicUsize>>,
    trace: Option<Trace>,
}

impl From<Message> for Submission {
    fn from(message: Message) -> Self {
        Self { message, connection: None, relation: None, framed: false, members: None, trace: None }
    }
}

struct Queued {
    message: Message,
    connection: Option<u64>,
    charge: Charge,
    waiting: Option<Waiting>,
}

// 同一份额度从未发队列转交给重放窗口；确认、拒绝、关闭只能释放一次。
struct Charge {
    bytes: usize,
    relation: Option<Relation>,
    members: Option<Arc<AtomicUsize>>,
    budget: Arc<AtomicUsize>,
    total_budget: Arc<AtomicUsize>,
    group_budget: Arc<AtomicUsize>,
}

// 接续只替换连接，不替换本次绑定。Weak 不得让已移除的游戏关系继续存活。
#[derive(Clone)]
struct Relation {
    sender: std::sync::Weak<()>,
    receiver: std::sync::Weak<()>,
    realtime: Option<(std::sync::Weak<()>, Instant)>,
}

impl Relation {
    fn live(&self, started: bool) -> bool {
        self.sender.strong_count() != 0 && self.receiver.strong_count() != 0
            && self.realtime.as_ref().is_none_or(|(link, until)| {
                link.strong_count() != 0 && (started || Instant::now() < *until)
            })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if let Some(counter) = &self.members {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
        self.budget.fetch_sub(self.bytes, Ordering::AcqRel);
        self.total_budget.fetch_sub(self.bytes, Ordering::AcqRel);
        self.group_budget.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Priority {
    Telemetry,
    Unreliable,
    Reliable,
    Control,
}

impl Priority {
    fn for_lane(lane: netburrow_protocol::delivery::Lane) -> Self {
        use netburrow_protocol::delivery::Lane;
        match lane {
            Lane::Reliable => Self::Reliable,
            Lane::Realtime => Self::Unreliable,
            Lane::Control => Self::Control,
        }
    }

    fn of(message: &Message) -> Self {
        match message {
            // 只有成员屏障可以走这个 FIFO。其它 Online 帧必须经过独立、可撤销的额度。
            Message::Online(Online::Data(bytes)) => netburrow_protocol::delivery::Frame::decode(bytes)
                .map_or(Self::Telemetry, |frame| Self::for_lane(frame.lane())),
            Message::Online(Online::Roster(_) | Online::Ready { .. } | Online::Signal { .. } | Online::Permit { .. }) => Self::Control,
            Message::Online(_) => Self::Telemetry,
            Message::PeerProbe(_) | Message::Statuses(_) | Message::DiagnosticsPeers(_) => Self::Telemetry,
            Message::Data(packet) if matches!(packet.send_type, 0 | 1) => Self::Unreliable,
            Message::Data(_) => Self::Reliable,
            _ => Self::Control,
        }
    }

    fn ceiling(self, maximum: usize) -> usize {
        // 在现有限额内分层预留，不改变 FIFO 顺序或放宽任何一级上限。
        let reserved = match self {
            Self::Telemetry => maximum.div_ceil(4),
            Self::Unreliable => maximum.div_ceil(8),
            Self::Reliable => maximum.div_ceil(32),
            Self::Control => 0,
        };
        maximum - reserved.min(maximum.saturating_sub(1))
    }

    fn byte_ceiling(self, maximum: usize) -> usize {
        let cap = self.ceiling(maximum);
        if matches!(self, Self::Telemetry | Self::Unreliable) && maximum >= netburrow_protocol::MAX_FRAME {
            // 百分比预留在小组预算或混合端 80% 额度下不足一个兼容大包。
            // 先减去可靠流量都不可用的控制区，再保留一份完整的逐跳封装。
            cap.min(Self::Reliable.ceiling(maximum).saturating_sub(netburrow_protocol::MAX_FRAME))
        } else {
            cap
        }
    }
}

struct Notice {
    target: u64,
    message: Message,
}

#[derive(Clone, Copy, Debug)]
enum QueueError {
    Full(&'static str),
    Closed,
    Invalid,
}

enum Origin {
    Tcp { sequenced: bool },
    Udp { token: Token, address: SocketAddr },
}

enum Delivery {
    Accepted,
    Retry,
    Terminal,
}

enum Route {
    Incoming { packet: Packet, origin: Origin },
    Tcp {
        target: u64,
        message: Message,
    },
    Udp {
        target: u64,
        address: SocketAddr,
        datagram: Datagram,
    },
    Rejected(&'static str),
    TargetUnavailable,
    TargetEpochExpired,
}

impl State {
    fn new(total_queue_limit: usize) -> Self {
        Self {
            next_client_id: 0,
            revision: 0,
            transients: None,
            direct: false,
            clients: HashMap::new(),
            queued_total: Arc::new(AtomicUsize::new(0)),
            total_queue_limit,
            group_queue_limit: total_queue_limit,
            group_budgets: HashMap::new(),
            directions: HashMap::new(),
            stats: Arc::new(Stats::default()),
        }
    }

    fn capture(&mut self, interval: Duration) -> Capture {
        let totals = self.stats.summary(
            self.clients.len(),
            self.clients
                .values()
                .filter(|client| client.epoch != 0)
                .count(),
            self.clients
                .values()
                .filter(|client| client.udp_address.is_some())
                .count(),
            self.queued_total.load(Ordering::Relaxed)
                + self.transients.as_ref().map_or(0, Transients::used),
            interval,
        );
        let outlets = self.clients.iter().map(|(id, client)| {
            let waiting = client.output.max_capacity() - client.output.capacity();
            (client.member(*id), waiting, client.outlet.clone(), client.window.clone())
        }).collect();
        let mut directions = Vec::with_capacity(self.directions.len());
        self.directions.retain(|direction, flow| {
            // 排队、写入或待确认记录持有自己的引用；空闲方向不长期占统计名额。
            let active = Arc::strong_count(flow) > 1;
            directions.push((*direction, flow.clone()));
            active
        });
        Capture { totals, outlets, directions }
    }

    fn direction(&mut self, source: u64, target: Option<u64>) -> Option<Arc<Flow>> {
        let from = self.clients.get(&source)?.member(source);
        let to = target.and_then(|id| self.clients.get(&id).map(|client| client.member(id)))
            .unwrap_or_default();
        let key = Direction { from, to };
        if let Some(flow) = self.directions.get(&key) {
            return Some(flow.clone());
        }
        if self.directions.len() == forwarding::MAX_DIRECTIONS {
            increment(&self.stats.direction_omitted);
            return None;
        }
        let flow = Arc::new(Flow::default());
        self.directions.insert(key, flow.clone());
        Some(flow)
    }

    #[cfg(test)]
    fn add(
        &mut self,
        group: Group,
        ip: IpAddr,
        output: mpsc::Sender<Queued>,
        closing: watch::Sender<bool>,
        max_queued_bytes: usize,
        max_clients: usize,
    ) -> io::Result<(u64, Token, Vec<Peer>, Vec<Notice>)> {
        self.join(group, ip, output, closing, max_queued_bytes, max_clients, false)
    }

    fn join(
        &mut self,
        group: Group,
        ip: IpAddr,
        output: mpsc::Sender<Queued>,
        closing: watch::Sender<bool>,
        max_queued_bytes: usize,
        max_clients: usize,
        secure: bool,
    ) -> io::Result<(u64, Token, Vec<Peer>, Vec<Notice>)> {
        if self.clients.len() >= max_clients
            || (self.transients.is_some() && self.clients.values().filter(|c| c.group == group).count() >= 1024)
        {
            return Err(invalid("relay is full"));
        }
        self.next_client_id = self
            .next_client_id
            .checked_add(1)
            .ok_or_else(|| invalid("client id exhausted"))?;
        let client_id = self.next_client_id;
        let token = random_token()?;
        let resume_key = secure.then(random_token).transpose()?;
        let mut handover = Handover::default();
        if secure {
            handover.offered();
            handover.enable();
        }
        let max_queued_bytes = if secure {
            max_queued_bytes - self.transients.as_ref().map_or(0, |t| t.client_limit)
        } else { max_queued_bytes };
        let projection = self.advance();
        let queued_bytes=Arc::new(AtomicUsize::new(0));
        // Keep the group counter after removal: old writers/replay can still own reservations.
        let group_queued_bytes = self.group_budgets.entry(group).or_default().clone();
        self.clients.insert(
            client_id,
            Client {
                projection,
                identity: Arc::new(()),
                connection: Arc::new(()),
                access: secure.then(Access::default),
                legacy_ready: false,
                receiver: None,
                window: SharedWindow::default(),
                recovery_enabled: Arc::new(AtomicBool::new(secure)),
                resume_failed: Default::default(),
                resume_key,
                detached_until: None,
                generation: 0,
                handover,
                binding: 0,
                pending_members: Arc::default(),
                outlet: Arc::new(Outlet::new()),
                diagnostics: false,
                probe_window: None,
                probe_count: 0,
                group,
                token,
                ip,
                steam_id: 0,
                epoch: 0,
                udp_address: None,
                output,
                queued_bytes,
                group_queued_bytes,
                max_queued_bytes,
                closing,
                status_subscribed: false,
                last_status_at: None,
                reported_status: None,
            },
        );
        let members = self.members_for(group, client_id);
        let notices = self.notices_for_group(group, Some(client_id));
        Ok((client_id, token, members, notices))
    }

    fn resume(
        &mut self,
        id: u64,
        key: Token,
        received: u64,
        now: Instant,
    ) -> io::Result<(u64, Token, Vec<Peer>, Vec<Notice>)> {
        let client = self.clients.get_mut(&id)
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "unknown resume session"))?;
        if client.resume_key != Some(key)
            || !client.recovery_enabled.load(Ordering::Acquire)
            || client.resume_failed.load(Ordering::Acquire)
            || *client.closing.borrow()
        {
            return Err(invalid("invalid resume session"));
        }
        if client.detached_until.is_some_and(|deadline| now >= deadline) {
            return Err(invalid("expired resume session"));
        }
        let mut window = client.window.lock().unwrap_or_else(|p| p.into_inner());
        // 探测时仅检查，不提前释放任何记录；重复 ACK 与要求回退水位的 Resume 不同。
        if !window.can_resume(received) {
            // 只有已核验身份且完成协商的客户端才认识独立的水位失败答复。
            return Err(if client.handover.negotiated() {
                io::Error::new(ErrorKind::InvalidData, netburrow_protocol::RESUME_INVALID_PROGRESS)
            } else {
                invalid("invalid resume acknowledgement")
            });
        }
        if client.detached_until.is_none() {
            return Err(io::Error::new(ErrorKind::WouldBlock, "session still attached"));
        }
        let generation = client.generation.checked_add(1)
            .ok_or_else(|| invalid("session generation exhausted"))?;
        window.acknowledge(received)?;
        drop(window);
        client.detached_until = None;
        client.generation = generation;
        client.handover.attached();
        let token = client.token;
        let group = client.group;
        Ok((id, token, self.members_for(group, id), self.diagnostic_notices(group)))
    }

    fn bind(
        &mut self,
        client_id: u64,
        steam_id: u64,
        epoch: u64,
        now: Instant,
    ) -> Result<Vec<Notice>, &'static str> {
        if (steam_id == 0) != (epoch == 0) {
            return Err("steam_id and epoch must both be zero or nonzero");
        }
        let group = self
            .clients
            .get(&client_id)
            .ok_or("connection is not active")?
            .group;
        if steam_id != 0
            && self
                .clients
                .iter()
                .any(|(id, client)| *id != client_id && client.group == group && client.steam_id == steam_id)
        {
            return Err("steam_id is already bound in this group");
        }
        let game_changed = self.clients[&client_id].steam_id != steam_id || self.clients[&client_id].epoch != epoch;
        // 重复 Bind 也要回一份可见快照，使调用者结束等待，但不能替换仍有效的投影。
        let projection = self.advance();
        let client = self.clients.get_mut(&client_id).ok_or("connection is not active")?;
        client.steam_id = steam_id;
        client.epoch = epoch;
        client.udp_address = None;
        if game_changed {
            client.projection = projection;
            client.identity = Arc::new(());
            client.legacy_ready = false;
            client.binding = client.binding.saturating_add(1);
            client.last_status_at = None;
            client.reported_status = None;
        }
        let mut notices = self.notices_for_group(group, None);
        notices.extend(self.status_notices_for_group(group, now));
        Ok(notices)
    }

    fn report_status(
        &mut self,
        client_id: u64,
        mut status: MemberStatus,
        now: Instant,
    ) -> Result<Vec<Notice>, &'static str> {
        if status.phase == 3 {
            // 允许周期上报合并，但不可因节流错过同一绑定的首次可接收证明。
            self.confirm_legacy_receiver(client_id);
        }
        let client = self
            .clients
            .get_mut(&client_id)
            .ok_or("connection is not active")?;
        if client
            .last_status_at
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(1))
        {
            // TCP may deliver periodic reports in a burst. Keep the last accepted
            // snapshot and its timestamp without treating telemetry as a protocol error.
            return Ok(Vec::new());
        }
        if status.phase == 3 && client.steam_id == 0 {
            status.phase = 1;
        }
        if status.transport == 2 && client.udp_address.is_none() {
            status.transport = 1;
        }
        let group = client.group;
        client.status_subscribed = true;
        client.last_status_at = Some(now);
        client.reported_status = Some(ReportedStatus {
            status,
            game_epoch: client.epoch,
            reported_at: now,
        });
        Ok(self.status_notices_for_group(group, now))
    }

    fn bind_udp(&mut self, client_id: u64, token: Token, address: SocketAddr) -> bool {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        if client.access.is_some() || client.token != token || client.ip != address.ip()
            || client.detached_until.is_some() || client.generation != 0
            || client.resume_failed.load(Ordering::Acquire)
        {
            return false;
        }
        client.udp_address = Some(address);
        true
    }

    fn route_tcp(&self, client_id: u64, mut packet: Packet) -> Route {
        let Some(source) = self.clients.get(&client_id) else {
            return Route::Rejected("connection is not active");
        };
        let target_id = match self.valid_target(source, &packet) {
            Ok(id) => id,
            Err(route) => return route,
        };
        Self::translate(source, &self.clients[&target_id], &mut packet);
        Route::Tcp {
            target: target_id,
            message: Message::Data(packet),
        }
    }

    fn route_udp(
        &self,
        client_id: u64,
        token: Token,
        address: SocketAddr,
        mut packet: Packet,
    ) -> Route {
        let Some(source) = self.clients.get(&client_id) else {
            return Route::Rejected("connection is not active");
        };
        if source.access.is_some() || source.token != token || source.udp_address != Some(address) {
            return Route::Rejected("UDP endpoint is not bound");
        }
        let target_id = match self.valid_target(source, &packet) {
            Ok(id) => id,
            Err(route) => return route,
        };
        let target = &self.clients[&target_id];
        Self::translate(source, target, &mut packet);
        // 旧 UDP 在名单落地前可能超车。首包及身份变化阶段与 Members 共用同一 FIFO。
        match target.udp_address.filter(|_| source.legacy_ready && target.pending_members.load(Ordering::Acquire) == 0) {
            Some(destination) => Route::Udp {
                target: target_id,
                address: destination,
                datagram: Datagram::Data {
                    client_id: target_id,
                    token: target.token,
                    packet,
                },
            },
            None => Route::Tcp {
                target: target_id,
                message: Message::Data(packet),
            },
        }
    }

    fn valid_target(&self, source: &Client, packet: &Packet) -> Result<u64, Route> {
        if source.resume_failed.load(Ordering::Acquire) || source.detached_until.is_some() {
            return Err(Route::Rejected("connection is not active"));
        }
        if packet.send_type > 3 {
            return Err(Route::Rejected("invalid game send type"));
        }
        if source.steam_id == 0
            || source.epoch == 0
            || packet.from != source.steam_id
            || packet.source_epoch != source.epoch
        {
            return Err(Route::Rejected("packet source or epoch is invalid"));
        }
        // Members updates race with packets already in transit. A departed or
        // restarted peer must not turn the sender's whole session into a failure.
        // Only search this group; never expose whether an identity exists elsewhere.
        let Some((id, target)) = self.clients.iter().find(|(_, target)| {
            target.group == source.group && target.steam_id != 0 && target.steam_id == packet.to
                && !target.resume_failed.load(Ordering::Acquire)
        }) else {
            return Err(Route::TargetUnavailable);
        };
        if !target.visible_in_roster() {
            return Err(Route::TargetUnavailable);
        }
        if source.visible_epoch(target) != packet.target_epoch {
            return Err(Route::TargetEpochExpired);
        }
        if source.access.is_some() && target.access.is_some() {
            // 旧兼容关系的重放可能恰好遇到同 Steam 号改用新版入口。只淘汰该方向，
            // 绝不把它提升到逐对投递，也不能因此终止有效的其它关系。
            return Err(Route::TargetEpochExpired);
        }
        if packet.delivery.is_some() && (!source.diagnostics || !target.diagnostics) {
            return Err(Route::Rejected("packet diagnostics were not negotiated"));
        }
        Ok(*id)
    }

    fn probe_target(&mut self, client_id: u64, p: &mut netburrow_protocol::PeerProbe, now: Instant) -> Option<u64> {
        let source = self.clients.get_mut(&client_id)?;
        if !source.diagnostics || p.from != client_id || p.to == client_id || p.source_epoch != source.epoch || source.epoch == 0 || p.id == 0 { return None; }
        if source.probe_window.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(1)) {
            source.probe_window = Some(now);
            source.probe_count = 0;
        }
        if source.probe_count >= 32 { return None; }
        source.probe_count += 1;
        let group = source.group;
        let source = self.clients.get(&client_id)?;
        let target = self.clients.get(&p.to)?;
        if target.group != group || !target.diagnostics || !target.visible_in_roster()
            || !source.visible_in_roster() || target.epoch == 0 || source.visible_epoch(target) != p.target_epoch { return None; }
        p.target_epoch = target.epoch;
        p.source_epoch = target.visible_epoch(source);
        Some(p.to)
    }

    fn diagnostic_notices(&self, group: Group) -> Vec<Notice> {
        let mut peers: Vec<_> = self.clients.iter().filter(|(_, c)| c.group == group && c.diagnostics).map(|(id, _)| *id).collect();
        peers.sort_unstable();
        peers.iter().map(|id| Notice { target: *id, message: Message::DiagnosticsPeers(peers.clone()) }).collect()
    }

    fn enqueue(&self, client_id: u64, message: Message) -> Result<(), QueueError> {
        let source = match &message {
            Message::PeerProbe(p) => Some(p.from),
            _ => None,
        };
        self.enqueue_tracked(client_id, message, None, source)
    }

    fn enqueue_tracked(
        &self,
        client_id: u64,
        message: Message,
        flow: Option<Arc<Flow>>,
        source: Option<u64>,
    ) -> Result<(), QueueError> {
        let client = self.clients.get(&client_id).ok_or(QueueError::Closed)?;
        if client.resume_failed.load(Ordering::Acquire) {
            return Err(QueueError::Closed);
        }
        if client.detached_until.is_some() && !replayable(&message) {
            if let (Some(flow), Message::Data(packet)) = (flow, &message) {
                flow.detached.add(tcp_data_len(packet));
            }
            return Ok(());
        }
        let priority = Priority::of(&message);
        if matches!(&message, Message::Online(frame) if !matches!(frame, Online::Roster(_))) {
            return Err(QueueError::Invalid);
        }
        let members = matches!(message, Message::Members(_) | Message::Online(Online::Roster(_)));
        let welcome = matches!(message, Message::Welcome { .. });
        let framed = client.framing() && replayable(&message);
        let data = match (&message, flow) {
            (Message::Data(packet), Some(flow)) => Some((flow, Kind::of(packet), packet.payload.len())),
            _ => None,
        };
        let trace = Some(Trace { outlet: client.outlet.clone(), data });
        let relation = source.and_then(|id| self.clients.get(&id)).map(|sender| Relation {
            sender: Arc::downgrade(&sender.identity),
            receiver: Arc::downgrade(&client.identity),
            realtime: (!replayable(&message)).then(|| {
                (Arc::downgrade(&sender.connection), Instant::now() + Duration::from_millis(250))
            }),
        });
        let result = enqueue(
            &client.output,
            Submission {
                relation,
                connection: (!replayable(&message)).then_some(client.generation),
                message,
                framed,
                members: (members && framed).then(|| client.pending_members.clone()),
                trace,
            },
            client.max_queued_bytes,
            client.queued_bytes.clone(),
            self.total_queue_limit,
            self.queued_total.clone(),
            self.group_queue_limit,
            client.group_queued_bytes.clone(),
        );
        if let Err(error) = &result {
            increment(&self.stats.queue_failed);
            increment(match error {
                QueueError::Full("messages") => &self.stats.full_messages,
                QueueError::Full("client_bytes") => &self.stats.full_client_bytes,
                QueueError::Full("group_bytes") => &self.stats.full_group_bytes,
                QueueError::Full("total_bytes") => &self.stats.full_total_bytes,
                QueueError::Full(_) => unreachable!(),
                QueueError::Closed => &self.stats.queue_closed,
                QueueError::Invalid => &self.stats.queue_invalid,
            });
            if priority == Priority::Telemetry {
                increment(&self.stats.telemetry_rejected);
            }
            if members || welcome {
                // 缺失身份屏障时，后续数据既不能接纳也不能恢复重放。
                client.resume_failed.store(true, Ordering::Release);
                client.closing.send_replace(true);
                let event = if members { "members_queue_failed" } else { "welcome_queue_failed" };
                self.stats.event("WARN", event, move || format!("client={client_id}"));
            }
        }
        result
    }

    fn notices(&self, notices: Vec<Notice>) {
        for notice in notices {
            let _ = self.enqueue(notice.target, notice.message);
        }
    }

    fn disconnect(&mut self, client_id: u64) {
        let notices = self.remove(client_id, Instant::now());
        self.notices(notices);
    }

    fn remove(&mut self, client_id: u64, now: Instant) -> Vec<Notice> {
        let Some(mut client) = self.clients.remove(&client_id) else {
            return Vec::new();
        };
        if let Some(access) = &mut client.access { access.lost(); }
        self.advance();
        increment(&self.stats.disconnected);
        let generation = client.generation;
        let binding = client.binding;
        let reserved = client.queued_bytes.load(Ordering::Acquire);
        let unsent = client.output.max_capacity() - client.output.capacity();
        self.stats.event("INFO", "disconnected", move || {
            format!("client={client_id} generation={generation} binding={binding} reserved_bytes={reserved} unsent={unsent}")
        });
        client.closing.send_replace(true);
        let mut notices = self.notices_for_group(client.group, None);
        notices.extend(self.status_notices_for_group(client.group, now));
        notices.extend(self.diagnostic_notices(client.group));
        notices
    }

    fn members(&self, group: Group) -> Vec<Peer> {
        let mut peers: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, client)| client.group == group)
            .map(|(id, client)| Peer {
                client_id: *id,
                steam_id: client.steam_id,
                epoch: client.epoch,
            })
            .collect();
        peers.sort_unstable_by_key(|peer| peer.client_id);
        peers
    }

    fn members_for(&self, group: Group, id: u64) -> Vec<Peer> {
        let mut peers = self.members(group);
        for peer in &mut peers {
            let member = &self.clients[&peer.client_id];
            if peer.client_id == id || member.visible_in_roster() {
                peer.epoch = self.clients[&id].visible_epoch(member);
            } else {
                peer.steam_id = 0;
                peer.epoch = 0;
            }
        }
        peers
    }

    fn notices_for_group(&self, group: Group, except: Option<u64>) -> Vec<Notice> {
        self.clients
            .iter()
            .filter(|(id, client)| client.group == group && Some(**id) != except)
            .map(|(id, _)| Notice {
                target: *id,
                message: if self.clients[id].access.is_some() {
                    Message::Online(Online::Roster(self.roster(*id)))
                } else {
                    Message::Members(self.members_for(group, *id))
                },
            })
            .collect()
    }

    fn status_notices_for_group(&self, group: Group, now: Instant) -> Vec<Notice> {
        let base = self.status_snapshot(group, now);
        self.clients
            .iter()
            .filter(|(_, client)| client.group == group && client.status_subscribed)
            .map(|(id, _)| Notice {
                target: *id,
                message: {
                    let mut statuses = base.clone();
                    for status in &mut statuses {
                        let member = &self.clients[&status.client_id];
                        status.game_epoch = if status.client_id != *id && !member.visible_in_roster() {
                            0
                        } else { self.clients[id].visible_epoch(member) };
                    }
                    Message::Statuses(statuses)
                },
            })
            .collect()
    }

    fn status_snapshot(&self, group: Group, now: Instant) -> Vec<PeerStatus> {
        let mut statuses: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, client)| client.group == group)
            .filter_map(|(id, client)| {
                client.reported_status.as_ref().map(|reported| PeerStatus {
                    client_id: *id,
                    game_epoch: reported.game_epoch,
                    age_ms: now
                        .saturating_duration_since(reported.reported_at)
                        .as_millis()
                        .min(u32::MAX as u128) as u32,
                    status: reported.status.clone(),
                })
            })
            .collect();
        statuses.sort_unstable_by_key(|status| status.client_id);
        statuses
    }
}

fn enqueue(
    output: &mpsc::Sender<Queued>,
    submission: impl Into<Submission>,
    maximum: usize,
    budget: Arc<AtomicUsize>,
    total_maximum: usize,
    total_budget: Arc<AtomicUsize>,
    group_maximum: usize,
    group_budget: Arc<AtomicUsize>,
) -> Result<(), QueueError> {
    let Submission { message, framed, members, trace, connection, relation } = submission.into();
    let priority = Priority::of(&message);
    let mut bytes = encode(&message).map_err(|_| QueueError::Invalid)?.len();
    if framed {
        bytes += SESSION_FRAME_OVERHEAD;
        if bytes > netburrow_protocol::MAX_FRAME {
            return Err(QueueError::Invalid);
        }
    }
    if output.is_closed() {
        return Err(QueueError::Closed);
    }
    let reserve = |budget: &AtomicUsize, limit: usize| {
        budget.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_add(bytes).filter(|next| *next <= priority.byte_ceiling(limit))
        }).is_ok()
    };
    if !reserve(&budget, maximum) {
        return Err(QueueError::Full("client_bytes"));
    }
    if !reserve(&group_budget, group_maximum) {
        budget.fetch_sub(bytes, Ordering::AcqRel);
        return Err(QueueError::Full("group_bytes"));
    }
    if !reserve(&total_budget, total_maximum) {
        budget.fetch_sub(bytes, Ordering::AcqRel);
        group_budget.fetch_sub(bytes, Ordering::AcqRel);
        return Err(QueueError::Full("total_bytes"));
    }
    if let Some(counter) = &members {
        counter.fetch_add(1, Ordering::AcqRel);
    }
    let charge = Charge { relation, bytes, members, budget, total_budget, group_budget };
    let limit = output.max_capacity();
    if limit - output.capacity() >= priority.ceiling(limit) {
        return Err(QueueError::Full("messages"));
    }
    let slot = output.try_reserve().map_err(|error| match error {
        mpsc::error::TrySendError::Full(_) => QueueError::Full("messages"),
        mpsc::error::TrySendError::Closed(_) => QueueError::Closed,
    })?;
    let waiting = trace.map(|trace| trace.queued(bytes));
    slot.send(Queued { message, charge, waiting, connection });
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use netburrow_protocol::{Group, UDP_LIMIT};
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn handshakes_enforce_body_and_pending_connection_limits() {
        let relay = spawn(Config { bind: "127.0.0.1:0".parse().unwrap(),
            max_clients: 1, allowed_groups: test_allowed_groups(), ..Config::default() }).await.unwrap();
        let mut stream = TcpStream::connect(relay.local_addr()).await.unwrap();
        let mut excess = TcpStream::connect(relay.local_addr()).await.unwrap();
        let mut byte = [0];
        let rejected = timeout(Duration::from_secs(1), excess.read(&mut byte)).await.unwrap();
        assert!(matches!(rejected, Ok(0)) || rejected.is_err(), "pending handshake limit must close excess connections");
        stream.write_u32(4096).await.unwrap();
        assert!(matches!(timeout(Duration::from_secs(1), read_tcp_message(&mut stream)).await,
            Ok(Ok(Message::Error(_)))));
        let (mut healthy, _, _) = connect(relay.local_addr(), group(1)).await;
        assert_healthy(&mut healthy).await;
        relay.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn queue_pressure_in_one_group_preserves_other_group_delivery() {
        let mut state = State::new(256);
        state.group_queue_limit = 128;
        let (a_tx, _a_rx) = mpsc::channel(64);
        let (b_tx, mut b_rx) = mpsc::channel(64);
        let a = state.add(group(1), "127.0.0.1".parse().unwrap(), a_tx, watch::channel(false).0, 256, 8).unwrap().0;
        let b = state.add(group(2), "127.0.0.1".parse().unwrap(), b_tx, watch::channel(false).0, 256, 8).unwrap().0;
        while state.enqueue(a, Message::Ping(1)).is_ok() {}
        let message = Message::Data(packet(11, 22, 1, 1, 2, b"healthy"));
        let state = Arc::new(Mutex::new(state));
        execute_route(b, Route::Tcp { target: b, message: message.clone() }, &state, None).await;
        assert!(state.lock().await.clients.contains_key(&b), "other group's healthy target was disconnected");
        assert_eq!(b_rx.try_recv().unwrap().message, message);
    }

    #[test]
    fn rejected_queue_items_release_only_their_own_reservation() {
        let frame_bytes = encode(&Message::Ping(1)).unwrap().len();
        for rejection in ["messages", "closed", "client_bytes", "group_bytes", "total_bytes"] {
            let (sender, mut receiver) = mpsc::channel(1);
            let budget = Arc::new(AtomicUsize::new(0));
            let total = Arc::new(AtomicUsize::new(0));
            let group_budget = Arc::new(AtomicUsize::new(0));
            enqueue(&sender, Message::Ping(1), 1024, budget.clone(), 4096, total.clone(), 4096, group_budget.clone()).unwrap();
            if rejection == "closed" { receiver.close(); }
            let maximum = if rejection == "client_bytes" { frame_bytes } else { 1024 };
            let total_maximum = if rejection == "total_bytes" { frame_bytes } else { 4096 };
            let group_maximum = if rejection == "group_bytes" { frame_bytes } else { 4096 };
            let result = enqueue(&sender, Message::Ping(2), maximum, budget.clone(), total_maximum, total.clone(), group_maximum, group_budget.clone());
            match result {
                Err(QueueError::Full(reason)) => assert_eq!(reason, rejection),
                Err(QueueError::Closed) => assert_eq!(rejection, "closed"),
                other => panic!("unexpected result for {rejection}: {other:?}"),
            }
            assert_eq!(budget.load(Ordering::Acquire), frame_bytes, "{rejection}");
            assert_eq!(total.load(Ordering::Acquire), frame_bytes, "{rejection}");
            assert_eq!(group_budget.load(Ordering::Acquire), frame_bytes, "{rejection}");
            drop(receiver.try_recv().unwrap());
            assert_eq!(budget.load(Ordering::Acquire), 0, "{rejection}");
            assert_eq!(total.load(Ordering::Acquire), 0, "{rejection}");
            assert_eq!(group_budget.load(Ordering::Acquire), 0, "{rejection}");

            let (other, mut other_receiver) = mpsc::channel(1);
            let other_budget = Arc::new(AtomicUsize::new(0));
            enqueue(&other, Message::Ping(3), 1024, other_budget.clone(), 4096, total.clone(), 4096, group_budget.clone()).unwrap();
            drop(other_receiver.try_recv().unwrap());
            assert_eq!(other_budget.load(Ordering::Acquire), 0);
            assert_eq!(total.load(Ordering::Acquire), 0);
        }
    }

    #[tokio::test]
    async fn lost_members_barrier_fails_only_affected_session_and_cannot_resume() {
        for byte_pressure in [false, true] {
            for (previous, next) in [((0, 0), (22, 222)), ((22, 222), (22, 223)), ((22, 222), (0, 0))] {
                let mut state = State::new(16384);
                let (sender, mut receiver) = mpsc::channel(if byte_pressure { 32 } else { 1 });
                let (closing, _) = watch::channel(false);
                let a = state.add(group(1), "127.0.0.1".parse().unwrap(), sender, closing, 4096, 8).unwrap().0;
                let (sender, mut healthy_receiver) = mpsc::channel(32);
                let (closing, _) = watch::channel(false);
                let b = state.add(group(1), "127.0.0.1".parse().unwrap(), sender, closing, 4096, 8).unwrap().0;
                let (sender, mut other_receiver) = mpsc::channel(32);
                let (closing, _) = watch::channel(false);
                let c = state.add(group(2), "127.0.0.1".parse().unwrap(), sender, closing, 4096, 8).unwrap().0;
                state.bind(a, 11, 111, Instant::now()).unwrap();
                state.bind(b, previous.0, previous.1, Instant::now()).unwrap();
                let members_bytes = encode(&Message::Members(state.members(group(1)))).unwrap().len();
                let client = state.clients.get_mut(&a).unwrap();
                if byte_pressure { client.max_queued_bytes = members_bytes; }
                client.recovery_enabled.store(true, Ordering::Release);
                client.resume_key = Some([7; 16]);
                state.enqueue(a, Message::Ping(1)).unwrap();
                let state = Arc::new(Mutex::new(state));
                assert!(!handle_tcp_message(b, Message::Bind { steam_id: next.0, epoch: next.1 }, &state).await);
                {
                    let mut locked = state.lock().await;
                    assert!(*locked.clients[&a].closing.borrow());
                    assert!(locked.clients[&a].resume_failed.load(Ordering::Acquire));
                    assert!(!locked.clients[&b].resume_failed.load(Ordering::Acquire));
                    assert!(!locked.clients[&c].resume_failed.load(Ordering::Acquire));
                    assert!(matches!(locked.enqueue(a, Message::Ping(2)), Err(QueueError::Closed)));
                    locked.enqueue(c, Message::Ping(3)).unwrap();
                    if next.0 != 0 {
                        assert!(matches!(locked.route_tcp(b, packet(next.0, 11, next.1, 111, 2, b"no stale delivery")), Route::TargetUnavailable));
                    }
                    assert!(matches!(healthy_receiver.try_recv().unwrap().message, Message::Members(ref peers) if peers.iter().any(|p| p.client_id == b && p.epoch == next.1)));
                    // No watch receiver is required to remember failure while detached.
                    locked.clients.get_mut(&a).unwrap().detached_until = Some(Instant::now() + netburrow_protocol::RECOVERY_TIMEOUT);
                    assert!(locked.resume(a, [7; 16], 0, Instant::now()).is_err());
                }
                detach(a, 0, &state).await;
                let locked = state.lock().await;
                assert!(!locked.clients.contains_key(&a));
                assert!(locked.clients.contains_key(&b) && locked.clients.contains_key(&c));
                assert!(matches!(healthy_receiver.try_recv().unwrap().message, Message::Members(ref peers) if peers.iter().all(|p| p.client_id != a)));
                while let Ok(queued) = receiver.try_recv() { drop(queued); }
                while let Ok(queued) = healthy_receiver.try_recv() { drop(queued); }
                while let Ok(queued) = other_receiver.try_recv() { drop(queued); }
                assert_eq!(locked.queued_total.load(Ordering::Acquire), 0);
            }
        }
    }

    #[tokio::test]
    async fn allowlist_rejects_without_membership_or_token_and_keeps_groups_isolated() {
        let relay = spawn(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            allowed_groups: AllowedGroups::parse(&format!(
                "NB1-{}\nNB1-{}",
                "01".repeat(32),
                "02".repeat(32)
            ))
            .unwrap(),
            ..Config::default()
        })
        .await
        .unwrap();
        let (mut one, one_id, _) = connect(relay.local_addr(), group(1)).await;
        // Only missing sessions permit a fresh Join, which still needs group authorization.
        for (client_id,expected) in [
            (one_id,"session resume rejected"),
            (u64::MAX,netburrow_protocol::RESUME_REJOIN_ALLOWED),
        ] {
            let mut resume=TcpStream::connect(relay.local_addr()).await.unwrap();
            write_tcp_message(&mut resume,&Message::Resume {client_id,key:[0;16],received:0}).await.unwrap();
            assert_eq!(read_tcp_message(&mut resume).await.unwrap(),Message::Error(expected.into()));
        }
        let mut denied = TcpStream::connect(relay.local_addr()).await.unwrap();
        write_tcp_message(&mut denied, &Message::Join { group: group(3) })
            .await
            .unwrap();
        assert_eq!(
            read_tcp_message(&mut denied).await.unwrap(),
            Message::Error(GROUP_NOT_ALLOWED.into())
        );
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(1), denied.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let (mut two, two_id, _) = connect(relay.local_addr(), group(2)).await;
        assert_eq!(
            two_id,
            one_id + 1,
            "rejected join must not allocate membership/token"
        );
        bind(&mut one, 101, 1).await;
        bind(&mut two, 202, 1).await;
        recv_until(&mut two, |message| matches!(message, Message::Members(peers) if peers.len() == 1 && peers[0].steam_id == 202)).await;
        recv_until(&mut one, |message| matches!(message, Message::Members(peers) if peers.len() == 1 && peers[0].steam_id == 101)).await;
        write_tcp_message(
            &mut one,
            &Message::Data(packet(101, 202, 1, 1, 3, b"isolated")),
        )
        .await
        .unwrap();
        write_tcp_message(&mut one, &Message::Ping(41)).await.unwrap();
        assert_eq!(read_tcp_message(&mut one).await.unwrap(), Message::Pong(41));
        write_tcp_message(&mut two, &Message::Ping(42)).await.unwrap();
        assert_eq!(read_tcp_message(&mut two).await.unwrap(), Message::Pong(42));
        let mut empty = State::new(4096);
        assert!(!empty.bind_udp(99, [0; 16], "127.0.0.1:12345".parse().unwrap()));
        assert!(matches!(
            empty.route_udp(
                99,
                [0; 16],
                "127.0.0.1:12345".parse().unwrap(),
                packet(101, 202, 1, 1, 1, b"no session")
            ),
            Route::Rejected(_)
        ));
        relay.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn replay_keeps_queue_budget_charged_until_ack_or_session_drop() {
        let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut receiving=TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (socket,_)=listener.accept().await.unwrap();let(_,writer)=socket.into_split();
        let mut state=State::new(128);
        let(sender,receiver)=mpsc::channel(8);let(closing,closed)=watch::channel(false);
        let id=state.add(group(1),"127.0.0.1".parse().unwrap(),sender,closing,128,8).unwrap().0;
        let window=state.clients[&id].window.clone();
        let enabled=Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (stop,stopped)=watch::channel(false);
        let task=tokio::spawn(resumable_writer_loop(writer,Arc::new(Mutex::new(receiver)),stopped,closed,state.stats.clone(),window.clone(),enabled,Default::default()));
        let message=Message::Data(packet(11,22,111,222,2,&[1;40]));
        assert!(state.enqueue(id,message.clone()).is_ok());
        let frame=timeout(Duration::from_secs(1),read_tcp_message(&mut receiving)).await.unwrap().unwrap();
        let Message::SessionFrame{sequence,..}=frame else{panic!("expected replay frame")};
        assert_eq!(state.queued_total.load(Ordering::Acquire),encode(&message).unwrap().len());
        assert_eq!(state.group_budgets[&group(1)].load(Ordering::Acquire),encode(&message).unwrap().len());
        assert!(matches!(state.enqueue(id,message.clone()),Err(QueueError::Full(_))));
        window.lock().unwrap().acknowledge(sequence).unwrap();
        assert_eq!(state.queued_total.load(Ordering::Acquire),0);
        assert_eq!(state.group_budgets[&group(1)].load(Ordering::Acquire),0);
        assert!(state.enqueue(id,message).is_ok());
        assert!(matches!(timeout(Duration::from_secs(1),read_tcp_message(&mut receiving)).await.unwrap().unwrap(),Message::SessionFrame{..}));
        stop.send(true).unwrap();task.await.unwrap();drop(window);state.remove(id,Instant::now());
        assert_eq!(state.queued_total.load(Ordering::Acquire),0);
        assert_eq!(state.group_budgets[&group(1)].load(Ordering::Acquire),0);
    }

    #[tokio::test]
    async fn session_resume_rejects_wrong_key_expiry_and_invalid_ack_without_rebinding() {
        let mut state=State::new(4096);let id=add_state_client(&mut state,group(1));let now=Instant::now();
        state.bind(id,11,111,now).unwrap();
        let peer=state.clients.get_mut(&id).unwrap();peer.resume_key=Some([7;16]);peer.recovery_enabled.store(true,Ordering::Release);peer.detached_until=Some(now+Duration::from_secs(2));
        peer.window.lock().unwrap().retain(vec![]).unwrap();
        assert!(state.resume(id,[8;16],0,now).is_err());
        assert!(state.resume(id,[7;16],2,now).is_err());
        assert!(state.resume(id,[7;16],0,now+Duration::from_secs(2)).is_err());
        assert_eq!(state.clients[&id].generation,0);
        let (resumed,_,members,_)=state.resume(id,[7;16],1,now).unwrap();
        assert_eq!(resumed,id);assert_eq!((members[0].steam_id,members[0].epoch),(11,111));
        assert_eq!(state.clients[&id].generation,1);
        assert_eq!(state.clients[&id].window.lock().unwrap().pending_len(),0);
        assert!(state.resume(id,[7;16],1,now).is_err());
        state.remove(id,now);assert!(state.resume(id,[7;16],1,now).is_err());
    }

    fn group(byte: u8) -> Group {
        [byte; 32]
    }
    fn packet(
        from: u64,
        to: u64,
        source_epoch: u64,
        target_epoch: u64,
        kind: u8,
        payload: &[u8],
    ) -> Packet {
        Packet {
            delivery: None,
            from,
            to,
            source_epoch,
            target_epoch,
            channel: 0,
            send_type: kind,
            payload: payload.to_vec(),
        }
    }
    async fn recv_until<F>(stream: &mut TcpStream, predicate: F) -> Message
    where
        F: Fn(&Message) -> bool,
    {
        for _ in 0..12 {
            let message = timeout(Duration::from_secs(1), read_tcp_message(stream))
                .await
                .unwrap()
                .unwrap();
            if predicate(&message) {
                return message;
            }
        }
        panic!("expected message was not received")
    }
    async fn connect(address: SocketAddr, group: Group) -> (TcpStream, u64, Token) {
        let mut stream = TcpStream::connect(address).await.unwrap();
        write_tcp_message(&mut stream, &Message::Join { group })
            .await
            .unwrap();
        let welcome = recv_until(&mut stream, |message| {
            matches!(message, Message::Welcome { .. })
        })
        .await;
        let Message::Welcome {
            client_id,
            udp_token,
        } = welcome
        else {
            unreachable!()
        };
        let _ = recv_until(&mut stream, |message| {
            matches!(message, Message::Members(_))
        })
        .await;
        (stream, client_id, udp_token)
    }

    async fn bind(stream: &mut TcpStream, steam_id: u64, epoch: u64) {
        write_tcp_message(stream, &Message::Bind { steam_id, epoch })
            .await
            .unwrap();
    }

    async fn assert_healthy(stream: &mut TcpStream) {
        write_tcp_message(stream, &Message::Ping(987))
            .await
            .unwrap();
        // TCP ordering makes Pong a barrier for all earlier requests. Do not
        // silently skip Error here: the real client treats it as fatal.
        recv_until(stream, |message| {
            assert!(!matches!(message, Message::Error(_) | Message::Data(_)));
            matches!(message, Message::Pong(987))
        })
        .await;
    }

    fn add_state_client(state: &mut State, group: Group) -> u64 {
        let (sender, _receiver) = mpsc::channel(4);
        let (closing, _closed) = watch::channel(false);
        state
            .add(
                group,
                "127.0.0.1".parse().unwrap(),
                sender,
                closing,
                1024,
                16,
            )
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn loopback_tcp_udp_and_group_isolation() {
        let relay = spawn(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            allowed_groups: test_allowed_groups(),
            ..Config::default()
        })
        .await
        .unwrap();
        let address = relay.local_addr();
        let (mut one, one_id, one_token) = connect(address, group(1)).await;
        let (mut two, two_id, two_token) = connect(address, group(1)).await;
        bind(&mut one, 101, 1001).await;
        bind(&mut two, 202, 2002).await;
        let _ = recv_until(&mut two, |message| {
            matches!(message, Message::Members(peers) if peers.iter().any(|peer| peer.steam_id == 101 && peer.epoch == 1001)
                && peers.iter().any(|peer| peer.steam_id == 202 && peer.epoch == 2002))
        })
        .await;

        write_tcp_message(
            &mut one,
            &Message::Data(packet(101, 202, 1001, 2002, 3, b"reliable")),
        )
        .await
        .unwrap();
        let received = recv_until(&mut two, |message| matches!(message, Message::Data(Packet { payload, .. }) if payload == b"reliable")).await;
        assert_eq!(
            received,
            Message::Data(packet(101, 202, 1001, 2002, 3, b"reliable"))
        );

        let first_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        first_udp.connect(address).await.unwrap();
        let second_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        second_udp.connect(address).await.unwrap();
        first_udp
            .send(
                &encode_datagram(&Datagram::Bind {
                    client_id: one_id,
                    token: one_token,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        second_udp
            .send(
                &encode_datagram(&Datagram::Bind {
                    client_id: two_id,
                    token: two_token,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let mut buf = [0; UDP_LIMIT];
        let count = first_udp.recv(&mut buf).await.unwrap();
        assert!(
            matches!(decode_datagram(&buf[..count]).unwrap(), Datagram::Bound { client_id } if client_id == one_id)
        );
        let count = second_udp.recv(&mut buf).await.unwrap();
        assert!(
            matches!(decode_datagram(&buf[..count]).unwrap(), Datagram::Bound { client_id } if client_id == two_id)
        );
        let datagram = Datagram::Data {
            client_id: one_id,
            token: one_token,
            packet: packet(101, 202, 1001, 2002, 1, b"fast"),
        };
        first_udp
            .send(&encode_datagram(&datagram).unwrap())
            .await
            .unwrap();
        let count = timeout(Duration::from_secs(1), second_udp.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(decode_datagram(&buf[..count]).unwrap(), Datagram::Data { packet: Packet { payload, .. }, .. } if payload == b"fast")
        );

        let (mut other, _, _) = connect(address, group(2)).await;
        bind(&mut other, 303, 3003).await;
        write_tcp_message(
            &mut one,
            &Message::Data(packet(101, 303, 1001, 3003, 0, b"wrong group")),
        )
        .await
        .unwrap();
        assert_healthy(&mut one).await;
        assert_healthy(&mut other).await;
        relay.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejects_duplicate_old_epochs_and_cleans_unbind_disconnect() {
        let relay = spawn(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            allowed_groups: test_allowed_groups(),
            ..Config::default()
        })
        .await
        .unwrap();
        let address = relay.local_addr();
        let (mut one, _, _) = connect(address, group(9)).await;
        let (mut two, _, _) = connect(address, group(9)).await;
        bind(&mut one, 11, 111).await;
        bind(&mut two, 11, 222).await;
        assert!(matches!(
            recv_until(&mut two, |m| matches!(m, Message::Error(_))).await,
            Message::Error(_)
        ));
        bind(&mut two, 22, 222).await;
        write_tcp_message(
            &mut one,
            &Message::Data(packet(11, 22, 999, 222, 0, b"old")),
        )
        .await
        .unwrap();
        assert!(matches!(
            recv_until(&mut one, |m| matches!(m, Message::Error(_))).await,
            Message::Error(_)
        ));
        bind(&mut one, 0, 0).await;
        let members = recv_until(
            &mut two,
            |m| matches!(m, Message::Members(peers) if peers.iter().any(|peer| peer.steam_id == 0)),
        )
        .await;
        assert!(matches!(members, Message::Members(_)));
        drop(one);
        let members = recv_until(
            &mut two,
            |m| matches!(m, Message::Members(peers) if peers.len() == 1),
        )
        .await;
        assert!(matches!(members, Message::Members(_)));
        relay.shutdown().await.unwrap();
    }
}

#[cfg(test)]
fn test_allowed_groups() -> AllowedGroups {
    let text = (1u8..=16)
        .map(|byte| format!("NB1-{}", format!("{byte:02x}").repeat(32)))
        .collect::<Vec<_>>()
        .join("\n");
    AllowedGroups::parse(&text).unwrap()
}
