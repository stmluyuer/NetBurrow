//! LAN 会话表与 Steam 通道独立。所有授权、代次更新和游戏路由共用同一把锁。

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    future::Future,
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use netburrow_protocol::{
    Group,
    lan::{
        self, Assembler, ConnectionId, ErrorCode, Flow, Fragment, GameId, Member, MemberId,
        Message, Observation, Packet, RequestId, ResumeToken, Role, Room, RoomId, RoomState,
        Route, RouteId, Snapshot,
    },
};
use quinn::{Connection, Endpoint, Incoming, RecvStream, SendStream, TransportConfig, VarInt};
use subtle::ConstantTimeEq;
use tokio::{
    net::UdpSocket,
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, mpsc},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};

use crate::{AllowedGroups, diagnostics::record, lan_identity};

const MAX_CLIENTS: usize = 1024;
const MAX_HANDSHAKES: usize = 64;
const MAX_CONNECTION_TASKS: usize = MAX_CLIENTS + MAX_HANDSHAKES * 2;
const MAX_CONTROL_QUEUE: usize = 32;
const MAX_CONTROLS_PER_SECOND: u16 = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROL_REJECT_TIMEOUT: Duration = Duration::from_secs(1);
const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const QUIC_SEND_BYTES: usize = 2 * (lan::MAX_PACKET_SIZE + lan::MAX_FRAGMENTS * lan::FRAGMENT_HEADER_SIZE);
const QUIC_RECEIVE_BYTES: usize = 8 * 1024;
const ROOM_DATA_BYTES: usize = lan::MAX_GUESTS * lan::MAX_PENDING_BYTES;
const DATA_SWEEP_INTERVAL: Duration = Duration::from_millis(20);
const CONGESTION_DELAY: Duration = Duration::from_millis(2);
const PUBLIC_GUEST_IDLE: Duration = Duration::from_secs(120);

#[derive(Clone, Copy)]
pub struct PublicConfig {
    pub bind: SocketAddr,
    pub address: SocketAddr,
}

pub struct Config {
    pub bind: SocketAddr,
    pub allowed_groups: AllowedGroups,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub public: Option<PublicConfig>,
}

impl Config {
    pub(crate) fn validate(&self) -> io::Result<()> {
        self.server_config().map(|_| ())
    }

    fn server_config(&self) -> io::Result<quinn::ServerConfig> {
        if self.allowed_groups.is_empty() {
            return Err(invalid("a nonempty LAN allowed-groups file is required"));
        }
        if self.public.is_some_and(|public| !lan::valid_public_address(public.address)) {
            return Err(invalid("invalid LAN public game address"));
        }
        let tls = lan_identity::load(&self.cert, &self.key)?;
        let mut transport = TransportConfig::default();
        let control_window = VarInt::from_u32(16 * 1024);
        transport
            .max_concurrent_bidi_streams(1u32.into())
            .max_concurrent_uni_streams(0u32.into())
            .stream_receive_window(control_window)
            .receive_window(control_window)
            .send_window(16 * 1024)
            .max_idle_timeout(Some(VarInt::from_u32(QUIC_IDLE_TIMEOUT.as_millis() as u32).into()))
            .keep_alive_interval(Some(Duration::from_secs(2)))
            .datagram_receive_buffer_size(Some(QUIC_RECEIVE_BYTES))
            .datagram_send_buffer_size(QUIC_SEND_BYTES);
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(tls));
        config
            .transport_config(Arc::new(transport))
            .max_incoming(MAX_HANDSHAKES)
            .incoming_buffer_size(32 * 1024)
            .incoming_buffer_size_total(2 * 1024 * 1024);
        Ok(config)
    }

    pub(crate) fn bind(&self) -> io::Result<Endpoint> {
        Endpoint::server(self.server_config()?, self.bind).map_err(|error| {
            io::Error::new(error.kind(), format!("cannot bind LAN QUIC listener: {error}"))
        })
    }

    pub(crate) async fn bind_public(&self) -> io::Result<Option<UdpSocket>> {
        let Some(public) = self.public else { return Ok(None) };
        let socket = UdpSocket::bind(public.bind).await.map_err(|error| {
            io::Error::new(error.kind(), format!("cannot bind LAN public UDP listener: {error}"))
        })?;
        socket.writable().await?;
        Ok(Some(socket))
    }
}

pub(crate) async fn run(
    endpoint: Endpoint,
    public_socket: Option<UdpSocket>,
    config: Config,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    record(
        "INFO",
        "lan_started",
        format_args!(
            "port={} max_clients={} allowed_groups={} protocol={}",
            endpoint.local_addr()?.port(),
            MAX_CLIENTS,
            config.allowed_groups.len(),
            lan::VERSION
        ),
    );
    let public_socket = public_socket.map(Arc::new);
    let public = config.public.zip(public_socket.clone()).map(|(config, socket)| PublicIngress {
        address: config.address,
        socket,
        owner: None,
    });
    let state = Arc::new(Mutex::new(State { public, ..State::default() }));
    // 完整接收再检查游戏上限，避免超长 UDP 报文被截断后误转发。
    let mut public_buffer = vec![0; if public_socket.is_some() { 65536 } else { 0 }];
    let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    let mut clients = JoinSet::new();
    let mut sweep = time::interval(DATA_SWEEP_INTERVAL);
    let mut publish = time::interval(Duration::from_secs(1));
    let mut summary = time::interval(Duration::from_secs(10));
    for interval in [&mut sweep, &mut publish, &mut summary] {
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    }
    tokio::pin!(shutdown);
    let result = loop {
        tokio::select! {
            _ = &mut shutdown => break Ok(()),
            received = async { public_socket.as_ref().unwrap().recv_from(&mut public_buffer).await }, if public_socket.is_some() => {
                match received {
                    Ok((length, source)) if (1..=lan::MAX_PACKET_SIZE).contains(&length) => {
                        state.lock().await.receive_public(source, &public_buffer[..length], Instant::now());
                    }
                    Ok(_) => {}
                    Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused) => {}
                    Err(error) => break Err(error),
                }
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    break Err(io::Error::other("LAN QUIC listener stopped"));
                };
                if clients.len() >= MAX_CONNECTION_TASKS {
                    incoming.refuse();
                } else if !incoming.remote_address_validated() {
                    let _ = incoming.retry();
                } else if let Ok(permit) = handshakes.clone().try_acquire_owned() {
                    clients.spawn(session_loop(
                        incoming, state.clone(), config.allowed_groups.clone(), permit,
                    ));
                } else {
                    incoming.refuse();
                }
            }
            _ = sweep.tick() => state.lock().await.expire(Instant::now()),
            _ = publish.tick() => state.lock().await.publish(),
            _ = summary.tick() => {
                let line = state.lock().await.summary();
                record("INFO", "lan_summary", format_args!("{line}"));
            }
            Some(result) = clients.join_next(), if !clients.is_empty() => {
                if result.is_err() {
                    record("ERROR", "lan_client_task_failed", format_args!(""));
                }
            }
        }
    };
    endpoint.close(0u32.into(), b"LAN relay stopped");
    clients.abort_all();
    while clients.join_next().await.is_some() {}
    let _ = time::timeout(CONTROL_IO_TIMEOUT, endpoint.wait_idle()).await;
    let line = state.lock().await.summary();
    record("INFO", "lan_stopped", format_args!("{line}"));
    result
}

async fn session_loop(
    incoming: Incoming,
    state: Arc<Mutex<State>>,
    allowed: AllowedGroups,
    handshake: OwnedSemaphorePermit,
) {
    let opened = time::timeout(HANDSHAKE_TIMEOUT, async {
        let connection = incoming.await.ok()?;
        let (send, mut recv) = connection.accept_bi().await.ok()?;
        let first = read_control(&mut recv).await;
        Some((connection, send, recv, first))
    })
    .await;
    let Ok(Some((connection, mut send, recv, first))) = opened else {
        return;
    };
    let (outbound, messages) = mpsc::channel(MAX_CONTROL_QUEUE);
    let data_ready = Arc::new(Notify::new());
    let link = Link::new(connection.clone(), outbound, data_ready.clone());
    let admitted = match first {
        Ok(first) => state.lock().await.admit(first, link, &allowed, Instant::now()),
        Err(_) => Err(ErrorCode::Protocol),
    };
    let session = match admitted {
        Ok(session) => session,
        Err(code) => {
            let _ = time::timeout(CONTROL_REJECT_TIMEOUT, async {
                write_control(&mut send, &Message::Error { request: None, code }).await?;
                let _ = send.finish();
                let _ = send.stopped().await;
                Ok::<(), io::Error>(())
            })
            .await;
            connection.close(0u32.into(), b"LAN admission rejected");
            return;
        }
    };
    drop(handshake);
    tokio::select! {
        _ = read_controls(recv, &state, session) => {}
        _ = write_controls(send, messages) => {}
        _ = read_datagrams(&connection, &state, session) => {}
        _ = write_datagrams(data_ready, &state, session) => {}
    }
    connection.close(0u32.into(), b"LAN session ended");
    state.lock().await.detach(session, Instant::now());
}

async fn read_control(recv: &mut RecvStream) -> io::Result<Message> {
    let mut size = [0; 4];
    recv.read_exact(&mut size[..1])
        .await
        .map_err(|_| invalid("LAN control stream closed"))?;
    // 空闲控制流无需心跳，开始接收后必须按时读完这一帧。
    time::timeout(CONTROL_IO_TIMEOUT, async {
        recv.read_exact(&mut size[1..])
            .await
            .map_err(|_| invalid("incomplete LAN control length"))?;
        let size = u32::from_be_bytes(size) as usize;
        if !(1..=lan::MAX_CONTROL_FRAME).contains(&size) {
            return Err(invalid("invalid LAN control length"));
        }
        let mut body = vec![0; size];
        recv.read_exact(&mut body)
            .await
            .map_err(|_| invalid("incomplete LAN control frame"))?;
        lan::decode(&body)
    })
    .await
    .map_err(|_| invalid("LAN control frame timed out"))?
}

async fn write_control(send: &mut SendStream, message: &Message) -> io::Result<()> {
    let body = lan::encode(message)?;
    send.write_all(&(body.len() as u32).to_be_bytes())
        .await
        .map_err(|_| invalid("LAN control stream closed"))?;
    send.write_all(&body)
        .await
        .map_err(|_| invalid("LAN control stream closed"))
}

async fn read_controls(mut recv: RecvStream, state: &Mutex<State>, session: Session) {
    while let Ok(message) = read_control(&mut recv).await {
        if !state.lock().await.control(session, message, Instant::now()) {
            break;
        }
    }
}

async fn write_controls(mut send: SendStream, mut messages: mpsc::Receiver<Message>) {
    while let Some(message) = messages.recv().await {
        if !matches!(
            time::timeout(CONTROL_IO_TIMEOUT, write_control(&mut send, &message)).await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
}

async fn read_datagrams(connection: &Connection, state: &Mutex<State>, session: Session) {
    while let Ok(bytes) = connection.read_datagram().await {
        let fragment = Fragment::decode(&bytes);
        state.lock().await.receive(session, fragment, Instant::now());
    }
}

async fn write_datagrams(ready: Arc<Notify>, state: &Mutex<State>, session: Session) {
    loop {
        let next = state.lock().await.flush(session, Instant::now());
        match next {
            Flush::Idle => ready.notified().await,
            Flush::Congested => time::sleep(CONGESTION_DELAY).await,
            Flush::Sent | Flush::Dropped => tokio::task::yield_now().await,
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Clone, Copy)]
struct Session {
    group: Group,
    member: MemberId,
    generation: ConnectionId,
}

struct Link {
    generation: ConnectionId,
    connection: Connection,
    outbound: mpsc::Sender<Message>,
    data_ready: Arc<Notify>,
    empty_send_space: usize,
    path_error_reported: bool,
}

impl Link {
    fn new(connection: Connection, outbound: mpsc::Sender<Message>, data_ready: Arc<Notify>) -> Self {
        let empty_send_space = connection.datagram_send_buffer_space();
        Self {
            generation: 0,
            connection,
            outbound,
            data_ready,
            empty_send_space,
            path_error_reported: false,
        }
    }

    fn send(&self, message: Message) -> bool {
        if self.outbound.try_send(message).is_ok() {
            true
        } else {
            self.connection.close(0u32.into(), b"LAN control queue unavailable");
            false
        }
    }
}

struct LogicalMember {
    name: String,
    token: ResumeToken,
    link: Option<Link>,
    resume_until: Option<Instant>,
    control_window: Instant,
    control_count: u16,
}

impl LogicalMember {
    fn online_link(&self) -> Option<&Link> {
        self.link.as_ref().filter(|link| {
            self.resume_until.is_none() && link.connection.close_reason().is_none()
        })
    }

    fn accept_control(&mut self, now: Instant) -> bool {
        if now.duration_since(self.control_window) >= Duration::from_secs(1) {
            self.control_window = now;
            self.control_count = 0;
        }
        self.control_count += 1;
        self.control_count <= MAX_CONTROLS_PER_SECOND
    }
}

#[derive(Default)]
struct Generations {
    connection: ConnectionId,
    room: RoomId,
    game: GameId,
    route: RouteId,
    public_member: MemberId,
}

fn advance(id: &mut u64) -> u64 {
    *id = id.wrapping_add(1).max(1);
    *id
}

#[derive(Default)]
struct Stats {
    joined: u64,
    resumed: u64,
    rejected: u64,
    received: u64,
    forwarded: u64,
    dropped: u64,
}

struct PublicIngress {
    socket: Arc<UdpSocket>,
    address: SocketAddr,
    // 原始 UDP 没有组码，整个公网端口在同一时刻只归一个组的房间使用。
    owner: Option<Group>,
}

#[derive(Default)]
struct State {
    groups: HashMap<Group, GroupState>,
    generations: Generations,
    member_count: usize,
    data_bytes: usize,
    stats: Stats,
    public: Option<PublicIngress>,
}

impl State {
    fn admit(
        &mut self,
        message: Message,
        mut link: Link,
        allowed: &AllowedGroups,
        now: Instant,
    ) -> Result<Session, ErrorCode> {
        let result = (|| {
            let (version, group) = match &message {
                Message::Join { version, group, .. } | Message::Resume { version, group, .. } => {
                    (*version, *group)
                }
                _ => return Err(ErrorCode::Protocol),
            };
            if version != lan::VERSION {
                return Err(ErrorCode::Version);
            }
            if !allowed.contains(&group) {
                return Err(ErrorCode::Unauthorized);
            }
            if link.connection.max_datagram_size().unwrap_or(0) < lan::MIN_DATAGRAM_CAPACITY {
                return Err(ErrorCode::DatagramUnavailable);
            }
            self.with_group(group, |room, generations, _| room.expire(generations, now));
            link.generation = advance(&mut self.generations.connection);
            match message {
                Message::Join { name, .. } => {
                    if self.member_count >= MAX_CLIENTS {
                        return Err(ErrorCode::Capacity);
                    }
                    let room = self.groups.entry(group).or_default();
                    let session = room.join(group, name, link, now)?;
                    self.member_count += 1;
                    self.stats.joined += 1;
                    Ok(session)
                }
                Message::Resume { member, token, .. } => self
                    .with_group(group, |room, generations, _| {
                        room.resume(group, member, token, link, generations, now)
                    })
                    .ok_or(ErrorCode::ResumeUnavailable)?,
                _ => Err(ErrorCode::Protocol),
            }
        })();
        if result.is_err() {
            self.stats.rejected += 1;
        }
        result
    }

    fn control(&mut self, session: Session, message: Message, now: Instant) -> bool {
        let public_address = match &self.public {
            Some(public) if public.owner.is_none_or(|owner| owner == session.group) => Ok(public.address),
            Some(_) => Err(ErrorCode::PublicBusy),
            None => Err(ErrorCode::PublicUnavailable),
        };
        let result = self.with_group(session.group, |room, generations, _| {
            room.expire(generations, now);
            room.control(session, message, public_address, generations, now)
        });
        match result {
            Some(Control::Resumed) => {
                self.stats.resumed += 1;
                true
            }
            Some(Control::Continue) => true,
            _ => false,
        }
    }

    fn detach(&mut self, session: Session, now: Instant) {
        self.with_group(session.group, |room, generations, _| {
            if room.is_current(session) {
                if let Some(member) = room.members.get_mut(&session.member) {
                    member.link.take();
                }
                if room.mark_recovering(session.member, generations, now) {
                    room.publish();
                }
            }
        });
    }

    fn receive(&mut self, session: Session, fragment: io::Result<Fragment<'_>>, now: Instant) {
        self.stats.received += 1;
        let accepted = fragment.ok().and_then(|fragment| {
            let public_socket = self.public.as_ref().filter(|public| public.owner == Some(session.group))
                .map(|public| public.socket.clone());
            self.with_group(session.group, |room, _, used_outside_room| {
                room.receive(session, fragment, public_socket.as_deref(), used_outside_room, now)
            })
        });
        if accepted != Some(true) {
            self.stats.dropped += 1;
        }
    }

    fn receive_public(&mut self, source: SocketAddr, payload: &[u8], now: Instant) {
        let Some(group) = self.public.as_ref().and_then(|public| public.owner) else { return };
        let accepted = self.with_group(group, |room, generations, outside_bytes| {
            room.receive_public(source, payload, generations, outside_bytes, now)
        });
        if accepted != Some(true) {
            self.stats.dropped += 1;
        }
    }

    fn flush(&mut self, session: Session, now: Instant) -> Flush {
        let result = self
            .with_group(session.group, |room, _, _| room.flush(session, now))
            .unwrap_or(Flush::Idle);
        match result {
            Flush::Sent => self.stats.forwarded += 1,
            Flush::Dropped => self.stats.dropped += 1,
            _ => {}
        }
        result
    }

    fn with_group<T>(
        &mut self,
        group: Group,
        mutate: impl FnOnce(&mut GroupState, &mut Generations, usize) -> T,
    ) -> Option<T> {
        let room = self.groups.get_mut(&group)?;
        let outside_members = self.member_count - room.members.len();
        let outside_bytes = self.data_bytes - room.data_bytes();
        let result = mutate(room, &mut self.generations, outside_bytes);
        self.member_count = outside_members + room.members.len();
        self.data_bytes = outside_bytes + room.data_bytes();
        if let Some(public) = &mut self.public {
            if room.has_public_room() {
                public.owner = Some(group);
            } else if public.owner == Some(group) {
                public.owner = None;
            }
        }
        if room.members.is_empty() {
            self.groups.remove(&group);
        }
        Some(result)
    }

    fn expire(&mut self, now: Instant) {
        let mut members = 0;
        let mut bytes = 0;
        let generations = &mut self.generations;
        self.groups.retain(|_, room| {
            room.expire(generations, now);
            members += room.members.len();
            bytes += room.data_bytes();
            !room.members.is_empty()
        });
        self.member_count = members;
        self.data_bytes = bytes;
        if let Some(public) = &mut self.public
            && public.owner.is_some_and(|group| !self.groups.get(&group).is_some_and(GroupState::has_public_room))
        {
            public.owner = None;
        }
    }

    fn publish(&self) {
        for room in self.groups.values() {
            room.publish();
        }
    }

    fn summary(&self) -> String {
        format!(
            "groups={} members={} queued_bytes={} joined={} resumed={} rejected={} fragments_received={} datagrams_forwarded={} data_rejected={}",
            self.groups.len(),
            self.member_count,
            self.data_bytes,
            self.stats.joined,
            self.stats.resumed,
            self.stats.rejected,
            self.stats.received,
            self.stats.forwarded,
            self.stats.dropped,
        )
    }
}

struct Preparation {
    remaining: Duration,
    deadline: Option<Instant>,
}

struct RoomSlot {
    id: RoomId,
    host: MemberId,
    preparation: Option<Preparation>,
    public_address: Option<SocketAddr>,
}

impl RoomSlot {
    fn new(id: RoomId, host: MemberId, public_address: Option<SocketAddr>, now: Instant) -> Self {
        Self {
            id,
            host,
            public_address,
            preparation: Some(Preparation {
                remaining: lan::HOST_READY_TIMEOUT,
                deadline: Some(now + lan::HOST_READY_TIMEOUT),
            }),
        }
    }

    fn suspend(&mut self, now: Instant) {
        if let Some(preparation) = &mut self.preparation
            && let Some(deadline) = preparation.deadline.take()
        {
            preparation.remaining = deadline.saturating_duration_since(now);
        }
    }

    fn resume(&mut self, now: Instant) {
        if let Some(preparation) = &mut self.preparation {
            preparation.deadline = Some(now + preparation.remaining);
        }
    }
}

#[derive(Default)]
struct GroupState {
    members: BTreeMap<MemberId, LogicalMember>,
    room: Option<RoomSlot>,
    flows: BTreeMap<MemberId, GuestFlow>,
    last_guest_sent: MemberId,
}

#[derive(Clone, Copy)]
enum Control {
    Continue,
    Resumed,
    End,
}

impl GroupState {
    fn join(&mut self, group: Group, name: String, link: Link, now: Instant) -> Result<Session, ErrorCode> {
        if self.has_public_room() {
            return Err(ErrorCode::RoomTaken);
        }
        if self.members.len() >= lan::MAX_MEMBERS {
            return Err(ErrorCode::GroupFull);
        }
        let mut random_id = [0; 8];
        getrandom::fill(&mut random_id).map_err(|_| ErrorCode::Capacity)?;
        let id = u64::from_le_bytes(random_id);
        if id == 0 || self.members.contains_key(&id) {
            return Err(ErrorCode::Capacity);
        }
        let mut token = ResumeToken([0; 32]);
        getrandom::fill(&mut token.0).map_err(|_| ErrorCode::Capacity)?;
        if token.0 == [0; 32] {
            return Err(ErrorCode::Capacity);
        }
        let session = Session { group, member: id, generation: link.generation };
        self.members.insert(id, LogicalMember {
            name,
            token,
            link: Some(link),
            resume_until: None,
            control_window: now,
            control_count: 0,
        });
        let snapshot = self.snapshot();
        self.send(id, Message::Welcome { member: id, token, connection: session.generation, snapshot: snapshot.clone() });
        self.broadcast_except(Message::Members(snapshot), Some(id));
        Ok(session)
    }

    fn resume(
        &mut self,
        group: Group,
        id: MemberId,
        token: ResumeToken,
        link: Link,
        generations: &mut Generations,
        now: Instant,
    ) -> Result<Session, ErrorCode> {
        let member = self.members.get(&id).ok_or(ErrorCode::ResumeUnavailable)?;
        if !bool::from(token.0.ct_eq(&member.token.0)) {
            return Err(ErrorCode::ResumeUnavailable);
        }
        let changed = self.mark_recovering(id, generations, now);
        let session = Session { group, member: id, generation: link.generation };
        let member = self.members.get_mut(&id).ok_or(ErrorCode::ResumeUnavailable)?;
        // 在锁内替换后才关闭旧连接，旧任务的退场只会看到自己的代次失效。
        if let Some(previous) = member.link.replace(link) {
            previous.connection.close(0u32.into(), b"LAN connection replaced");
        }
        self.send(id, Message::Resumed {
            member: id,
            connection: session.generation,
            snapshot: self.snapshot(),
        });
        if changed {
            self.publish();
        }
        Ok(session)
    }

    fn is_current(&self, session: Session) -> bool {
        self.members
            .get(&session.member)
            .and_then(|member| member.link.as_ref())
            .is_some_and(|link| link.generation == session.generation)
    }

    fn online(&self, member: MemberId) -> Option<&Link> {
        self.members.get(&member)?.online_link()
    }

    fn open_room(&self) -> Option<&RoomSlot> {
        self.room.as_ref().filter(|room| {
            room.preparation.is_none() && self.online(room.host).is_some()
        })
    }

    fn has_public_room(&self) -> bool {
        self.room.as_ref().is_some_and(|room| room.public_address.is_some())
    }

    fn mark_recovering(&mut self, id: MemberId, generations: &mut Generations, now: Instant) -> bool {
        let Some(member) = self.members.get_mut(&id) else { return false };
        if member.resume_until.is_some() {
            return false;
        }
        member.resume_until = Some(now + lan::RESUME_TIMEOUT);
        if let Some(room) = &mut self.room
            && room.host == id
        {
            room.suspend(now);
            let room = room.id;
            for flow in self.flows.values_mut() {
                // 普通 UDP 客机无法重新申报就绪，恢复时保留它的原始来源和游戏关联。
                flow.invalidate(generations, flow.public.is_some());
            }
            self.broadcast(Message::RoomSuspended { room });
        } else if let Some(flow) = self.flows.get_mut(&id) {
            flow.invalidate(generations, false);
        }
        true
    }

    fn acknowledge(&mut self, session: Session, generation: ConnectionId, now: Instant) -> Result<Control, ErrorCode> {
        if generation != session.generation {
            return Err(ErrorCode::Stale);
        }
        let member = self.members.get_mut(&session.member).ok_or(ErrorCode::ResumeUnavailable)?;
        if member.resume_until.is_none() || member.link.as_ref().is_none_or(|link| link.connection.close_reason().is_some()) {
            return Err(ErrorCode::InvalidState);
        }
        member.resume_until = None;
        if let Some(room) = &mut self.room
            && room.host == session.member
        {
            room.resume(now);
        }
        self.publish();
        if let Some(room) = self.open_room()
            && room.host == session.member
        {
            self.broadcast(Message::RoomOpened { request: None, room: room.id, host: room.host });
            self.send_public_endpoint();
            self.prepare_guests();
        }
        Ok(Control::Resumed)
    }

    fn expire(&mut self, generations: &mut Generations, now: Instant) {
        let flow_count = self.flows.len();
        self.flows.retain(|_, flow| {
            flow.public.as_ref().is_none_or(|peer| now.duration_since(peer.last_seen) < PUBLIC_GUEST_IDLE)
        });
        for flow in self.flows.values_mut() {
            flow.expire(now);
        }
        let expired: Vec<_> = self.members.iter()
            .filter(|(_, member)| member.resume_until.is_some_and(|deadline| now >= deadline))
            .map(|(id, _)| *id)
            .collect();
        let mut changed = !expired.is_empty() || self.flows.len() != flow_count;
        for id in expired {
            self.remove(id);
        }
        if let Some(host) = self.room.as_ref().and_then(|room| {
            room.preparation.as_ref()?.deadline
                .filter(|deadline| now >= *deadline)
                .map(|_| room.host)
        }) {
            if self.online(host).is_some() {
                self.close_room(None);
                changed = true;
            } else {
                changed |= self.mark_recovering(host, generations, now);
            }
        }
        if changed {
            self.publish();
        }
    }

    fn remove(&mut self, id: MemberId) {
        if let Some(member) = self.members.remove(&id)
            && let Some(link) = member.link
        {
            link.connection.close(0u32.into(), b"LAN membership released");
        }
        if self.room.as_ref().is_some_and(|room| room.host == id) {
            self.close_room(None);
        } else {
            self.flows.remove(&id);
        }
        self.broadcast(Message::PeerLeft { member: id });
    }

    fn close_room(&mut self, request: Option<RequestId>) {
        if let Some(room) = self.room.take() {
            self.flows.clear();
            self.last_guest_sent = 0;
            if request.is_some() {
                self.send(room.host, Message::RoomClosed { request, room: room.id });
            }
            self.broadcast_except(
                Message::RoomClosed { request: None, room: room.id },
                request.map(|_| room.host),
            );
        }
    }

    fn control(
        &mut self,
        session: Session,
        message: Message,
        public_address: Result<SocketAddr, ErrorCode>,
        generations: &mut Generations,
        now: Instant,
    ) -> Control {
        if !self.is_current(session)
            || !self.members.get_mut(&session.member).is_some_and(|member| member.accept_control(now))
        {
            return Control::End;
        }
        let request = match &message {
            Message::OpenRoom { request, .. }
            | Message::OpenDirectRoom { request, .. }
            | Message::CloseRoom { request, .. }
            | Message::RestartRoom { request, .. }
            | Message::ReplaceFlow { request, .. } => Some(*request),
            _ => None,
        };
        match self.apply_control(session, message, public_address, generations, now) {
            Ok(result) => result,
            Err(code) => {
                self.send(session.member, Message::Error { request, code });
                Control::Continue
            }
        }
    }

    fn apply_control(
        &mut self,
        session: Session,
        message: Message,
        public_address: Result<SocketAddr, ErrorCode>,
        generations: &mut Generations,
        now: Instant,
    ) -> Result<Control, ErrorCode> {
        let id = session.member;
        match message {
            Message::ResumeAck { connection } => return self.acknowledge(session, connection, now),
            Message::Leave => {
                self.remove(id);
                self.publish();
                return Ok(Control::End);
            }
            _ if self.online(id).is_none() => return Err(ErrorCode::InvalidState),
            Message::OpenRoom { request, expected_room }
            | Message::OpenDirectRoom { request, expected_room } => {
                if let Some(room) = &self.room {
                    return Err(if expected_room.is_none() || expected_room == Some(room.id) {
                        ErrorCode::RoomTaken
                    } else {
                        ErrorCode::Stale
                    });
                }
                if expected_room.is_some() {
                    return Err(ErrorCode::Stale);
                }
                let address = if matches!(message, Message::OpenDirectRoom { .. }) {
                    if self.members.len() != 1 {
                        return Err(ErrorCode::RoomTaken);
                    }
                    Some(public_address?)
                } else {
                    None
                };
                self.grant_room(id, request, address, generations, now);
            }
            Message::HostReady { room } => {
                let slot = self.require_host(id, room)?;
                if slot.preparation.take().is_some() {
                    self.broadcast(Message::RoomOpened { request: None, room, host: id });
                    self.publish();
                    self.send_public_endpoint();
                    self.prepare_guests();
                }
            }
            Message::CloseRoom { request, room } => {
                self.require_host(id, room)?;
                self.close_room(Some(request));
                self.publish();
            }
            Message::RestartRoom { request, room } => {
                let slot = self.require_host(id, room)?;
                if slot.preparation.is_some() {
                    return Err(ErrorCode::InvalidState);
                }
                let public_address = slot.public_address;
                self.grant_room(id, request, public_address, generations, now);
            }
            Message::LocalReady { room, ready } => {
                self.local_ready(id, room, ready, generations)?;
            }
            Message::HostFlowReady { route, ready } => {
                self.host_flow_ready(id, route, ready, generations)?;
            }
            Message::ReplaceFlow { previous, .. } => {
                self.replace_flow(id, previous, generations)?;
            }
            Message::FlowStatus { route, observation, .. } => {
                self.observe(id, route, observation);
            }
            _ => return Err(ErrorCode::Protocol),
        }
        Ok(Control::Continue)
    }

    fn require_host(&mut self, id: MemberId, expected_room: RoomId) -> Result<&mut RoomSlot, ErrorCode> {
        let room = self.room.as_mut().filter(|room| room.id == expected_room).ok_or(ErrorCode::Stale)?;
        if room.host != id {
            return Err(ErrorCode::InvalidState);
        }
        Ok(room)
    }

    fn grant_room(&mut self, host: MemberId, request: RequestId, public_address: Option<SocketAddr>, generations: &mut Generations, now: Instant) {
        let room = advance(&mut generations.room);
        self.flows.clear();
        self.last_guest_sent = 0;
        self.room = Some(RoomSlot::new(room, host, public_address, now));
        self.send(host, Message::RoomGranted { request, room });
        self.publish();
    }

    fn send_public_endpoint(&self) {
        if let Some(room) = self.open_room()
            && let Some(address) = room.public_address
        {
            self.send(room.host, Message::PublicEndpoint { room: room.id, address });
        }
    }

    fn local_ready(
        &mut self,
        id: MemberId,
        room: RoomId,
        ready: bool,
        generations: &mut Generations,
    ) -> Result<(), ErrorCode> {
        let Some(slot) = self.room.as_ref().filter(|slot| slot.id == room) else {
            return Ok(());
        };
        if slot.host == id || slot.public_address.is_some() {
            return Err(ErrorCode::InvalidState);
        }
        if !ready {
            if let Some(flow) = self.flows.get_mut(&id)
                && flow.local_ready
            {
                flow.invalidate(generations, false);
                self.publish();
            }
            return Ok(());
        }
        let flow = self.flows.entry(id).or_insert_with(|| GuestFlow::new(room, id, generations));
        let changed = !flow.local_ready;
        flow.local_ready = true;
        if self.prepare_guest(id) || changed {
            self.publish();
        }
        Ok(())
    }

    fn prepare_guests(&mut self) {
        let guests: Vec<_> = self.flows.keys().copied().collect();
        for guest in guests {
            self.prepare_guest(guest);
        }
    }

    fn prepare_guest(&mut self, guest: MemberId) -> bool {
        let Some(host) = self.open_room().map(|room| room.host) else { return false };
        let Some(flow) = self.flows.get(&guest).filter(|flow| {
            flow.local_ready && flow.phase == FlowPhase::WaitingForGuest
                && (flow.public.is_some() || self.online(guest).is_some())
        }) else {
            return false;
        };
        if !self.send(host, Message::GuestAdded { route: flow.route }) {
            return false;
        }
        if let Some(flow) = self.flows.get_mut(&guest) {
            flow.phase = FlowPhase::WaitingForHost;
        }
        true
    }

    fn host_flow_ready(
        &mut self,
        host: MemberId,
        route: Route,
        ready: bool,
        generations: &mut Generations,
    ) -> Result<(), ErrorCode> {
        let guest = route.flow.guest;
        let Some(room) = self.open_room().filter(|room| room.id == route.flow.room) else {
            return Ok(());
        };
        if room.host != host {
            return Err(ErrorCode::InvalidState);
        }
        let Some(flow) = self.flows.get(&guest).filter(|flow| {
            flow.route == route && flow.phase != FlowPhase::WaitingForGuest
        }) else {
            // 客机失联或换代时，旧房主确认可能还在控制流中。
            return Ok(());
        };
        let is_public = flow.public.is_some();
        if !is_public && self.online(guest).is_none() {
            return Ok(());
        }
        if ready && flow.phase == FlowPhase::Ready {
            return Ok(());
        }
        let ready = ready
            && (is_public || self.send(guest, Message::GuestReady { route }))
            && self.send(host, Message::GuestReady { route });
        if let Some(flow) = self.flows.get_mut(&guest) {
            if ready {
                flow.phase = FlowPhase::Ready;
            } else {
                flow.invalidate(generations, !is_public);
            }
        }
        self.publish();
        if ready && is_public && let Some(link) = self.online(host) {
            link.data_ready.notify_one();
        }
        Ok(())
    }

    fn replace_flow(&mut self, guest: MemberId, previous: Flow, generations: &mut Generations) -> Result<(), ErrorCode> {
        let room = self.open_room().filter(|room| room.id == previous.room).ok_or(ErrorCode::Stale)?;
        if room.host == guest || previous.guest != guest {
            return Err(ErrorCode::InvalidState);
        }
        let flow = self.flows.get_mut(&guest).filter(|flow| {
            flow.route.flow == previous && flow.local_ready
        }).ok_or(ErrorCode::Stale)?;
        *flow = GuestFlow::new(previous.room, guest, generations);
        flow.local_ready = true;
        self.prepare_guest(guest);
        self.publish();
        Ok(())
    }

    fn observe(&mut self, sender: MemberId, route: Route, observation: Observation) {
        let Some(room) = self.open_room() else { return };
        let host = room.host;
        let guest = route.flow.guest;
        if !self.flows.get(&guest).is_some_and(|flow| {
            flow.route == route && self.flow_live(flow)
        }) {
            return;
        }
        if let Some(flow) = self.flows.get_mut(&guest) {
            if sender == host {
                flow.host_observation = observation;
            } else if sender == guest {
                flow.guest_observation = observation;
            }
        }
    }

    fn flow_live(&self, flow: &GuestFlow) -> bool {
        flow.phase == FlowPhase::Ready
            && self.open_room().is_some_and(|room| room.id == flow.route.flow.room)
            && (flow.public.is_some() || self.online(flow.route.flow.guest).is_some())
    }

    fn data_bytes(&self) -> usize {
        self.flows.values().map(GuestFlow::data_bytes).sum()
    }

    fn receive_public(&mut self, source: SocketAddr, payload: &[u8], generations: &mut Generations, outside_bytes: usize, now: Instant) -> bool {
        let Some(room) = self.open_room().filter(|room| room.public_address.is_some()) else { return false };
        if !(1..=lan::MAX_PACKET_SIZE).contains(&payload.len()) || source.port() == 0
            || source.ip().is_unspecified() || source.ip().is_multicast() || room.public_address == Some(source)
        {
            return false;
        }
        let (room_id, host) = (room.id, room.host);
        let room_bytes = self.data_bytes();
        if room_bytes + payload.len() > ROOM_DATA_BYTES || outside_bytes + room_bytes + payload.len() > lan::MAX_GLOBAL_BYTES {
            return false;
        }
        let guest = match self.flows.iter().find(|(_, flow)| flow.public.as_ref().is_some_and(|peer| peer.source == source)) {
            Some((&guest, _)) => guest,
            None if self.flows.len() < lan::MAX_GUESTS => {
                let mut guest = advance(&mut generations.public_member);
                while self.members.contains_key(&guest) || self.flows.contains_key(&guest) {
                    guest = advance(&mut generations.public_member);
                }
                let mut flow = GuestFlow::new(room_id, guest, generations);
                flow.local_ready = true;
                flow.public = Some(PublicGuest { source, last_seen: now, sequence: 0 });
                self.flows.insert(guest, flow);
                self.prepare_guest(guest);
                self.publish();
                guest
            }
            None => return false,
        };
        let Some(flow) = self.flows.get_mut(&guest).filter(|flow| flow.phase != FlowPhase::WaitingForGuest) else { return false };
        if flow.packet_count() >= lan::MAX_PENDING_PACKETS || flow.data_bytes() + payload.len() > lan::MAX_PENDING_BYTES {
            return false;
        }
        let Some(peer) = &mut flow.public else { return false };
        peer.last_seen = now;
        let sequence = advance(&mut peer.sequence);
        let ready = flow.phase == FlowPhase::Ready;
        // 首包会触发房主映射，等待控制确认期间沿用同一队列预算。
        let expires_at = now + if ready { lan::ASSEMBLY_TIMEOUT } else { CONTROL_IO_TIMEOUT };
        flow.to_host.enqueue(Packet { route: flow.route, sequence, payload: payload.to_vec() }, expires_at);
        if ready && let Some(link) = self.online(host) {
            link.data_ready.notify_one();
        }
        true
    }

    fn receive(
        &mut self,
        session: Session,
        fragment: Fragment<'_>,
        public_socket: Option<&UdpSocket>,
        outside_bytes: usize,
        now: Instant,
    ) -> bool {
        let sender = session.member;
        if !self.is_current(session) || self.online(sender).is_none() {
            return false;
        }
        let Some(host) = self.open_room().map(|room| room.host) else { return false };
        let guest = fragment.route.flow.guest;
        let (direction, target) = if sender == host {
            (Direction::ToGuest, guest)
        } else if sender == guest {
            (Direction::ToHost, host)
        } else {
            return false;
        };
        let Some(flow) = self.flows.get(&guest).filter(|flow| {
            flow.route == fragment.route && self.flow_live(flow)
        }) else {
            return false;
        };
        let room_bytes = self.data_bytes();
        let total_len = usize::from(fragment.total_len);
        if !flow.lane(direction).assembler.is_pending(fragment.sequence)
            && (flow.packet_count() >= lan::MAX_PENDING_PACKETS
                || flow.data_bytes() + total_len > lan::MAX_PENDING_BYTES
                || room_bytes + total_len > ROOM_DATA_BYTES
                || outside_bytes + room_bytes + total_len > lan::MAX_GLOBAL_BYTES)
        {
            return false;
        }
        let Some(flow) = self.flows.get_mut(&guest) else { return false };
        let public_target = flow.public.as_ref().filter(|_| direction == Direction::ToGuest).map(|peer| peer.source);
        let lane = flow.lane_mut(direction);
        match lane.assembler.push(fragment, now) {
            Ok(Some(packet)) => {
                if let Some(target) = public_target {
                    // 在房间锁内按已学习的来源回复，关房后不会继续发送旧房间的包。
                    return public_socket.is_some_and(|socket| socket.try_send_to(&packet.payload, target).is_ok());
                }
                lane.enqueue(packet, now + lan::ASSEMBLY_TIMEOUT);
                if let Some(link) = self.online(target) {
                    link.data_ready.notify_one();
                }
                true
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    fn flush(&mut self, session: Session, now: Instant) -> Flush {
        if !self.is_current(session) {
            return Flush::Idle;
        }
        let Some(link) = self.online(session.member) else { return Flush::Idle };
        let Some(room) = self.open_room() else { return Flush::Idle };
        let (guest, direction) = if room.host == session.member {
            let Some(guest) = self.next_guest_to_host() else { return Flush::Idle };
            (guest, Direction::ToHost)
        } else {
            if !self.flows.get(&session.member).is_some_and(|flow| {
                self.flow_live(flow) && !flow.to_guest.packets.is_empty()
            }) {
                return Flush::Idle;
            }
            (session.member, Direction::ToGuest)
        };
        // 共享房主连接一次只排入一份完整游戏报文，轮转点保留到下次可发。
        if link.connection.datagram_send_buffer_space() < link.empty_send_space {
            return Flush::Congested;
        }
        let connection = link.connection.clone();
        let Some(flow) = self.flows.get_mut(&guest) else { return Flush::Idle };
        let Some(buffered) = flow.lane_mut(direction).pop() else { return Flush::Idle };
        if direction == Direction::ToHost {
            self.last_guest_sent = guest;
        }
        if buffered.expires_at <= now {
            return Flush::Dropped;
        }
        let capacity = connection.max_datagram_size().unwrap_or(0);
        if capacity < lan::MIN_DATAGRAM_CAPACITY {
            self.report_path_error(session.member);
            return Flush::Dropped;
        }
        let Ok(fragments) = lan::fragment_packet(&buffered.packet, capacity) else {
            return Flush::Dropped;
        };
        for fragment in fragments {
            if connection.send_datagram(fragment.into()).is_err() {
                return Flush::Dropped;
            }
        }
        Flush::Sent
    }

    fn next_guest_to_host(&self) -> Option<MemberId> {
        let mut first = None;
        for (&guest, flow) in &self.flows {
            if self.flow_live(flow) && !flow.to_host.packets.is_empty() {
                if guest > self.last_guest_sent {
                    return Some(guest);
                }
                first.get_or_insert(guest);
            }
        }
        first
    }

    fn report_path_error(&mut self, id: MemberId) {
        let link = self.members.get_mut(&id).and_then(|member| member.link.as_mut());
        if let Some(link) = link.filter(|link| !link.path_error_reported) {
            link.path_error_reported = true;
            link.send(Message::Error { request: None, code: ErrorCode::DatagramUnavailable });
        }
    }

    fn send(&self, id: MemberId, message: Message) -> bool {
        self.members
            .get(&id)
            .and_then(|member| member.link.as_ref())
            .is_some_and(|link| link.send(message))
    }

    fn broadcast(&self, message: Message) {
        self.broadcast_except(message, None);
    }

    fn broadcast_except(&self, message: Message, except: Option<MemberId>) {
        for (id, member) in &self.members {
            if Some(*id) != except
                && let Some(link) = member.online_link()
            {
                link.send(message.clone());
            }
        }
    }

    fn publish(&self) {
        self.broadcast(Message::Members(self.snapshot()));
    }

    fn snapshot(&self) -> Snapshot {
        let room = self.room.as_ref().map(|room| Room {
            id: room.id,
            host: room.host,
            state: if self.online(room.host).is_none() {
                RoomState::Suspended
            } else if room.preparation.is_some() {
                RoomState::Preparing
            } else {
                RoomState::Open
            },
        });
        let mut members: Vec<_> = self.members.iter().map(|(&id, member)| {
            let role = match room {
                Some(room) if room.host == id => Role::Host,
                Some(_) => Role::Guest,
                None => Role::Pending,
            };
            let link = member.online_link();
            let flow = self.flows.get(&id);
            let observation = if role == Role::Host {
                self.flows.values().filter(|flow| self.flow_live(flow))
                    .map(|flow| flow.host_observation)
                    .max_by_key(|observation| {
                        (observation.sent && observation.received,
                         observation.sent || observation.received, observation.unreachable)
                    })
            } else {
                flow.filter(|flow| self.flow_live(flow)).map(|flow| {
                    let mut observation = flow.guest_observation;
                    observation.unreachable |= flow.host_observation.unreachable;
                    observation
                })
            };
            Member {
                id,
                name: member.name.clone(),
                role,
                recovering: link.is_none(),
                route_ready: observation.is_some(),
                observation: observation.unwrap_or_default(),
                rtt_ms: link.map(|link| link.connection.rtt().as_millis().min(u128::from(u32::MAX)) as u32),
                route: flow.map(|flow| flow.route),
            }
        }).collect();
        if let Some(room) = room.filter(|_| self.has_public_room()) {
            for (index, flow) in self.flows.values().enumerate() {
                let route_ready = self.flow_live(flow);
                members.push(Member {
                    id: flow.route.flow.guest,
                    name: format!("UDP {}", index + 1),
                    role: Role::Guest,
                    recovering: room.state == RoomState::Suspended,
                    route_ready,
                    observation: if route_ready {
                        Observation {
                            sent: flow.host_observation.received,
                            received: flow.host_observation.sent,
                            unreachable: flow.host_observation.unreachable,
                        }
                    } else {
                        Observation::default()
                    },
                    rtt_ms: None,
                    route: Some(flow.route),
                });
            }
        }
        Snapshot { room, members }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlowPhase {
    WaitingForGuest,
    WaitingForHost,
    Ready,
}

struct GuestFlow {
    route: Route,
    phase: FlowPhase,
    local_ready: bool,
    guest_observation: Observation,
    host_observation: Observation,
    to_host: DataLane,
    to_guest: DataLane,
    public: Option<PublicGuest>,
}

struct PublicGuest {
    source: SocketAddr,
    last_seen: Instant,
    sequence: u64,
}

impl GuestFlow {
    fn new(room: RoomId, guest: MemberId, generations: &mut Generations) -> Self {
        Self {
            route: Route {
                flow: Flow { room, guest, game: advance(&mut generations.game) },
                id: advance(&mut generations.route),
            },
            phase: FlowPhase::WaitingForGuest,
            local_ready: false,
            guest_observation: Observation::default(),
            host_observation: Observation::default(),
            to_host: DataLane::default(),
            to_guest: DataLane::default(),
            public: None,
        }
    }

    fn invalidate(&mut self, generations: &mut Generations, local_ready: bool) {
        self.route.id = advance(&mut generations.route);
        self.phase = FlowPhase::WaitingForGuest;
        self.local_ready = local_ready;
        self.guest_observation = Observation::default();
        self.host_observation = Observation::default();
        self.to_host = DataLane::default();
        self.to_guest = DataLane::default();
    }

    fn lane(&self, direction: Direction) -> &DataLane {
        match direction {
            Direction::ToHost => &self.to_host,
            Direction::ToGuest => &self.to_guest,
        }
    }

    fn lane_mut(&mut self, direction: Direction) -> &mut DataLane {
        match direction {
            Direction::ToHost => &mut self.to_host,
            Direction::ToGuest => &mut self.to_guest,
        }
    }

    fn packet_count(&self) -> usize {
        self.to_host.packet_count() + self.to_guest.packet_count()
    }

    fn data_bytes(&self) -> usize {
        self.to_host.data_bytes() + self.to_guest.data_bytes()
    }

    fn expire(&mut self, now: Instant) {
        self.to_host.expire(now);
        self.to_guest.expire(now);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    ToHost,
    ToGuest,
}

struct BufferedPacket {
    packet: Packet,
    expires_at: Instant,
}

#[derive(Default)]
struct DataLane {
    assembler: Assembler,
    packets: VecDeque<BufferedPacket>,
    packet_bytes: usize,
}

impl DataLane {
    fn enqueue(&mut self, packet: Packet, expires_at: Instant) {
        self.packet_bytes += packet.payload.len();
        self.packets.push_back(BufferedPacket { packet, expires_at });
    }

    fn pop(&mut self) -> Option<BufferedPacket> {
        let packet = self.packets.pop_front()?;
        self.packet_bytes -= packet.packet.payload.len();
        Some(packet)
    }

    fn packet_count(&self) -> usize {
        self.assembler.pending_len() + self.packets.len()
    }

    fn data_bytes(&self) -> usize {
        self.assembler.pending_bytes() + self.packet_bytes
    }

    fn expire(&mut self, now: Instant) {
        self.assembler.expire(now);
        while self.packets.front().is_some_and(|packet| packet.expires_at <= now) {
            self.pop();
        }
    }
}

enum Flush {
    Idle,
    Congested,
    Sent,
    Dropped,
}

#[cfg(test)]
mod tests {
    use std::{env, fs};

    use quinn::crypto::rustls::QuicClientConfig;
    use rustls::pki_types::CertificateDer;

    use super::*;

    const GROUP_A: Group = [1; 32];
    const GROUP_B: Group = [2; 32];
    const TLS_NAME: &str = "netburrow.test";
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    struct IdentityDir(PathBuf);

    impl IdentityDir {
        fn new() -> Self {
            let mut random = [0; 8];
            getrandom::fill(&mut random).unwrap();
            let directory = env::temp_dir().join(format!(
                "netburrow-lan-relay-{}-{:016x}",
                std::process::id(),
                u64::from_le_bytes(random)
            ));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }
    }

    impl Drop for IdentityDir {
        fn drop(&mut self) {
            for name in ["lan-cert.der", "lan-key.der", "lan-server.json"] {
                let _ = fs::remove_file(self.0.join(name));
            }
            let _ = fs::remove_dir(&self.0);
        }
    }

    struct Loopback {
        server: Endpoint,
        client: Endpoint,
        allowed: AllowedGroups,
        identity: IdentityDir,
    }

    impl Loopback {
        fn new() -> Self {
            let identity = IdentityDir::new();
            lan_identity::init_lan_identity(&identity.0, "127.0.0.1:24873", TLS_NAME).unwrap();
            let cert = identity.0.join("lan-cert.der");
            let allowed = AllowedGroups::parse(&format!(
                "NB1-{}\nNB1-{}\n",
                "01".repeat(32),
                "02".repeat(32)
            ))
            .unwrap();
            let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let mut roots = rustls::RootCertStore::empty();
            roots.add(CertificateDer::from(fs::read(&cert).unwrap())).unwrap();
            let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
            tls.alpn_protocols = vec![lan::ALPN.to_vec()];
            let mut client = Endpoint::client(bind).unwrap();
            client.set_default_client_config(quinn::ClientConfig::new(Arc::new(
                QuicClientConfig::try_from(tls).unwrap(),
            )));
            let server = Config {
                bind,
                allowed_groups: allowed.clone(),
                cert,
                key: identity.0.join("lan-key.der"),
                public: None,
            }
            .bind()
            .unwrap();
            Self { server, client, allowed, identity }
        }

        async fn connect(
            &self,
            state: &mut State,
            message: Message,
            now: Instant,
        ) -> Result<Peer, ErrorCode> {
            let pending = self.client.connect(self.server.local_addr().unwrap(), TLS_NAME).unwrap();
            let incoming = async { self.server.accept().await.unwrap().await.unwrap() };
            let (client, server) = time::timeout(TEST_TIMEOUT, async { tokio::join!(pending, incoming) })
                .await
                .expect("loopback TLS handshake timed out");
            let (outbound, mut controls) = mpsc::channel(MAX_CONTROL_QUEUE);
            let link = Link::new(server, outbound, Arc::new(Notify::new()));
            let existing_token = match &message {
                Message::Resume { token, .. } => Some(*token),
                _ => None,
            };
            let session = state.admit(message, link, &self.allowed, now)?;
            let token = match controls.try_recv().unwrap() {
                Message::Welcome { token, .. } => token,
                Message::Resumed { .. } => existing_token.unwrap(),
                _ => panic!("missing LAN admission reply"),
            };
            Ok(Peer { session, token, client: client.unwrap(), controls })
        }
    }

    struct Peer {
        session: Session,
        token: ResumeToken,
        client: Connection,
        controls: mpsc::Receiver<Message>,
    }

    impl Peer {
        fn resume(&self, group: Group) -> Message {
            Message::Resume {
                version: lan::VERSION,
                group,
                member: self.session.member,
                token: self.token,
            }
        }

        fn acknowledge(&self) -> Message {
            Message::ResumeAck { connection: self.session.generation }
        }

        fn message<T>(&mut self, mut matches: impl FnMut(Message) -> Option<T>) -> T {
            while let Ok(message) = self.controls.try_recv() {
                if let Some(value) = matches(message) {
                    return value;
                }
            }
            panic!("missing expected LAN control message");
        }

        async fn packet(&self) -> Packet {
            time::timeout(TEST_TIMEOUT, async {
                let mut assembler = Assembler::default();
                loop {
                    let bytes = self.client.read_datagram().await.unwrap();
                    if let Some(packet) = assembler.push(Fragment::decode(&bytes).unwrap(), Instant::now()).unwrap() {
                        return packet;
                    }
                }
            })
            .await
            .expect("loopback game datagram timed out")
        }
    }

    fn join(group: Group) -> Message {
        Message::Join { version: lan::VERSION, group, name: "Player".into() }
    }

    fn fragments(route: Route, payload: Vec<u8>) -> Vec<Vec<u8>> {
        lan::fragment_packet(&Packet { route, sequence: 1, payload }, lan::MIN_DATAGRAM_CAPACITY)
            .unwrap()
    }

    #[tokio::test]
    async fn lan_resume_replaces_generation_without_extending_held_seats() {
        let loopback = Loopback::new();
        let key = loopback.identity.0.join("lan-key.der");
        let saved_key = fs::read(&key).unwrap();
        let result = lan_identity::init_lan_identity(&loopback.identity.0, "127.0.0.1:24873", TLS_NAME);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(fs::read(key).unwrap() == saved_key, "existing LAN private key changed");

        let mut state = State::default();
        let now = Instant::now();
        let mut peers = Vec::new();
        for _ in 0..lan::MAX_MEMBERS {
            peers.push(loopback.connect(&mut state, join(GROUP_A), now).await.unwrap());
        }
        assert!(matches!(
            loopback.connect(&mut state, join([3; 32]), now).await,
            Err(ErrorCode::Unauthorized)
        ));
        let original = &mut peers[0];
        assert!(state.control(original.session, Message::OpenRoom { request: 1, expected_room: None }, now));
        let room = original.message(|message| match message {
            Message::RoomGranted { request: 1, room } => Some(room),
            _ => None,
        });
        assert!(state.control(original.session, Message::HostReady { room }, now));
        assert!(matches!(
            loopback.connect(&mut state, original.resume(GROUP_B), now).await,
            Err(ErrorCode::ResumeUnavailable)
        ));
        let mut wrong_token = original.token;
        wrong_token.0[0] ^= 1;
        let invalid = Message::Resume {
            version: lan::VERSION,
            group: GROUP_A,
            member: original.session.member,
            token: wrong_token,
        };
        assert!(matches!(
            loopback.connect(&mut state, invalid, now).await,
            Err(ErrorCode::ResumeUnavailable)
        ));
        let old_link = state.groups[&GROUP_A].online(original.session.member).unwrap().connection.clone();
        let restored = loopback.connect(&mut state, original.resume(GROUP_A), now).await.unwrap();
        assert!(old_link.close_reason().is_some(), "previous QUIC connection was not replaced");
        assert_ne!(restored.session.generation, original.session.generation);
        state.detach(original.session, now);
        assert!(!state.control(original.session, Message::Leave, now));
        assert!(state.groups[&GROUP_A].is_current(restored.session));
        assert!(state.groups[&GROUP_A].online(restored.session.member).is_none());
        assert!(state.groups[&GROUP_A].snapshot().room.is_some_and(|held| {
            held.id == room && held.host == restored.session.member && held.state == RoomState::Suspended
        }));
        assert!(matches!(
            loopback.connect(&mut state, join(GROUP_A), now).await,
            Err(ErrorCode::GroupFull)
        ));
        assert!(state.control(restored.session, restored.acknowledge(), now));
        assert!(state.groups[&GROUP_A].open_room().is_some_and(|restored| restored.id == room));

        let still_recovering = &peers[1];
        let first = loopback.connect(&mut state, still_recovering.resume(GROUP_A), now).await.unwrap();
        let deadline = now + lan::RESUME_TIMEOUT;
        let later = loopback.connect(
            &mut state, still_recovering.resume(GROUP_A), deadline - Duration::from_secs(1),
        ).await.unwrap();
        assert!(!state.control(first.session, first.acknowledge(), deadline - Duration::from_secs(1)));
        assert!(!state.control(later.session, later.acknowledge(), deadline));
        assert!(state.groups[&GROUP_A].online(restored.session.member).is_some());
        assert!(matches!(
            loopback.connect(&mut state, still_recovering.resume(GROUP_A), deadline).await,
            Err(ErrorCode::ResumeUnavailable)
        ));
        assert!(loopback.connect(&mut state, join(GROUP_A), deadline).await.is_ok());
    }

    #[tokio::test]
    async fn lan_host_handoff_and_restart_authorize_only_the_current_guest_route() {
        let loopback = Loopback::new();
        let mut state = State::default();
        let now = Instant::now();
        let mut host = loopback.connect(&mut state, join(GROUP_A), now).await.unwrap();
        let mut guest = loopback.connect(&mut state, join(GROUP_A), now).await.unwrap();
        let mut other_guest = loopback.connect(&mut state, join(GROUP_A), now).await.unwrap();
        let other_group = loopback.connect(&mut state, join(GROUP_B), now).await.unwrap();
        assert!(state.control(host.session, Message::OpenRoom { request: 1, expected_room: None }, now));
        let room = host.message(|message| match message {
            Message::RoomGranted { request: 1, room } => Some(room),
            _ => None,
        });
        assert!(state.control(other_guest.session, Message::OpenRoom { request: 2, expected_room: None }, now));
        other_guest.message(|message| match message {
            Message::Error { request: Some(2), code: ErrorCode::RoomTaken } => Some(()),
            _ => None,
        });
        assert!(state.control(guest.session, Message::LocalReady { room, ready: true }, now));
        let guest_id = guest.session.member;
        let pending = guest.message(|message| match message {
            Message::Members(snapshot) if snapshot.room.is_some_and(|room| room.state == RoomState::Preparing) => {
                snapshot.members.iter().find(|member| member.id == guest_id).and_then(|member| member.route)
            }
            _ => None,
        });
        let from_guest = vec![23; lan::MAX_PACKET_SIZE];
        let split = fragments(pending, from_guest.clone());
        state.receive(guest.session, Fragment::decode(&split[0]), now);
        assert!(matches!(state.flush(host.session, now), Flush::Idle));

        assert!(state.control(host.session, Message::HostReady { room }, now));
        let route = host.message(|message| match message {
            Message::GuestAdded { route } => Some(route),
            _ => None,
        });
        assert_eq!(pending, route);
        assert!(state.control(host.session, Message::HostFlowReady { route, ready: true }, now));
        guest.message(|message| match message {
            Message::GuestReady { route: ready } if ready == route => Some(()),
            _ => None,
        });

        for sender in [other_guest.session, other_group.session] {
            for frame in &split {
                state.receive(sender, Fragment::decode(frame), now);
            }
        }
        assert!(matches!(state.flush(host.session, now), Flush::Idle));
        state.receive(guest.session, Fragment::decode(&split[0]), now);
        assert!(matches!(state.flush(host.session, now), Flush::Idle));
        state.receive(guest.session, Fragment::decode(&split[1]), now);
        assert!(matches!(state.flush(host.session, now), Flush::Sent));
        let packet = host.packet().await;
        assert_eq!(packet.route, route);
        assert_eq!(packet.payload, from_guest);

        let reply = b"host reply";
        let response = fragments(route, reply.to_vec());
        state.receive(host.session, Fragment::decode(&response[0]), now);
        assert!(matches!(state.flush(other_guest.session, now), Flush::Idle));
        assert!(matches!(state.flush(guest.session, now), Flush::Sent));
        assert_eq!(guest.packet().await.payload.as_slice(), reply);

        assert!(state.control(host.session, Message::RestartRoom { request: 3, room }, now));
        let restarted = host.message(|message| match message {
            Message::RoomGranted { request: 3, room } => Some(room),
            _ => None,
        });
        assert_ne!(room, restarted);
        for frame in &split {
            state.receive(guest.session, Fragment::decode(frame), now);
        }
        assert!(matches!(state.flush(host.session, now), Flush::Idle));
        assert!(state.control(host.session, Message::HostReady { room }, now));
        host.message(|message| match message {
            Message::Error { request: None, code: ErrorCode::Stale } => Some(()),
            _ => None,
        });
        assert!(state.control(host.session, Message::HostReady { room: restarted }, now));
        assert!(state.control(guest.session, Message::LocalReady { room: restarted, ready: true }, now));
        let restarted_route = host.message(|message| match message {
            Message::GuestAdded { route } => Some(route),
            _ => None,
        });
        assert_eq!(restarted_route.flow.room, restarted);
        assert_ne!(restarted_route.flow, route.flow);
    }

    #[tokio::test]
    async fn public_udp_guests_have_isolated_routes_and_survive_host_resume() {
        let loopback = Loopback::new();
        let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let ingress = Arc::new(UdpSocket::bind(bind).await.unwrap());
        ingress.writable().await.unwrap();
        let address = ingress.local_addr().unwrap();
        let guests = [UdpSocket::bind(bind).await.unwrap(), UdpSocket::bind(bind).await.unwrap()];
        let mut state = State {
            public: Some(PublicIngress { socket: ingress.clone(), address, owner: None }),
            ..State::default()
        };
        let now = Instant::now();
        let mut host = loopback.connect(&mut state, join(GROUP_A), now).await.unwrap();
        let mut other = loopback.connect(&mut state, join(GROUP_B), now).await.unwrap();
        let open = Message::OpenDirectRoom { request: 1, expected_room: None };
        assert!(state.control(host.session, open.clone(), now));
        let room = host.message(|message| match message {
            Message::RoomGranted { request: 1, room } => Some(room),
            _ => None,
        });
        assert!(state.control(other.session, open.clone(), now));
        other.message(|message| match message {
            Message::Error { request: Some(1), code: ErrorCode::PublicBusy } => Some(()),
            _ => None,
        });
        assert!(matches!(loopback.connect(&mut state, join(GROUP_A), now).await, Err(ErrorCode::RoomTaken)));
        assert!(state.control(host.session, Message::HostReady { room }, now));
        host.message(|message| match message {
            Message::PublicEndpoint { room: announced, address: endpoint } if announced == room && endpoint == address => Some(()),
            _ => None,
        });

        let mut routes = Vec::new();
        let mut buffer = [0; lan::MAX_PACKET_SIZE];
        for (index, guest) in guests.iter().enumerate() {
            let payload = vec![index as u8 + 1; lan::MAX_PACKET_SIZE];
            guest.send_to(&payload, address).await.unwrap();
            let (length, source) = time::timeout(TEST_TIMEOUT, ingress.recv_from(&mut buffer)).await.unwrap().unwrap();
            state.receive_public(source, &buffer[..length], now);
            let route = host.message(|message| match message {
                Message::GuestAdded { route } => Some(route),
                _ => None,
            });
            routes.push(route);
            assert!(matches!(state.flush(host.session, now), Flush::Idle));
            assert!(state.control(host.session, Message::HostFlowReady { route, ready: true }, now));
            assert!(matches!(state.flush(host.session, now), Flush::Sent));
            let packet = host.packet().await;
            assert_eq!(packet.route, route);
            assert_eq!(packet.payload, payload);
        }
        assert_ne!(routes[0].flow.guest, routes[1].flow.guest);
        for (index, route) in routes.iter().copied().enumerate().rev() {
            let reply = vec![index as u8 + 7; lan::MAX_PACKET_SIZE];
            for frame in fragments(route, reply.clone()) {
                state.receive(host.session, Fragment::decode(&frame), now);
            }
            let (length, source) = time::timeout(TEST_TIMEOUT, guests[index].recv_from(&mut buffer)).await.unwrap().unwrap();
            assert_eq!(source, address);
            assert_eq!(&buffer[..length], reply.as_slice());
        }

        state.detach(host.session, now);
        state.receive_public(guests[0].local_addr().unwrap(), b"paused", now);
        assert_eq!(state.data_bytes, 0);
        let mut restored = loopback.connect(&mut state, host.resume(GROUP_A), now).await.unwrap();
        assert!(state.control(restored.session, restored.acknowledge(), now));
        let mut confirmed = false;
        restored.message(|message| match message {
            Message::Members(snapshot) => {
                confirmed = snapshot.room.is_some_and(|current| current.id == room && current.state == RoomState::Open)
                    && snapshot.members.len() == 3;
                None
            }
            Message::PublicEndpoint { room: announced, address: endpoint } if announced == room && endpoint == address => {
                assert!(confirmed);
                Some(())
            }
            _ => None,
        });
        let refreshed = restored.message(|message| match message {
            Message::GuestAdded { route } if route.flow == routes[0].flow => Some(route),
            _ => None,
        });
        assert_ne!(refreshed.id, routes[0].id);
        assert!(state.control(restored.session, Message::HostFlowReady { route: refreshed, ready: true }, now));
        assert!(matches!(state.flush(restored.session, now), Flush::Idle));

        assert!(state.control(restored.session, Message::CloseRoom { request: 2, room }, now));
        state.receive_public(guests[0].local_addr().unwrap(), b"closed", now);
        assert!(state.groups[&GROUP_A].flows.is_empty());
        assert!(state.control(other.session, open, now));
        other.message(|message| match message {
            Message::RoomGranted { request: 1, .. } => Some(()),
            _ => None,
        });
    }
}
