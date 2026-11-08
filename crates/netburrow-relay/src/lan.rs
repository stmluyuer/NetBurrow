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

pub struct Config {
    pub bind: SocketAddr,
    pub allowed_groups: AllowedGroups,
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Config {
    pub(crate) fn validate(&self) -> io::Result<()> {
        self.server_config().map(|_| ())
    }

    fn server_config(&self) -> io::Result<quinn::ServerConfig> {
        if self.allowed_groups.is_empty() {
            return Err(invalid("a nonempty LAN allowed-groups file is required"));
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
}

pub(crate) async fn run(
    endpoint: Endpoint,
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
    let state = Arc::new(Mutex::new(State::default()));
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

#[derive(Default)]
struct State {
    groups: HashMap<Group, GroupState>,
    generations: Generations,
    member_count: usize,
    data_bytes: usize,
    stats: Stats,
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
        let result = self.with_group(session.group, |room, generations, _| {
            room.expire(generations, now);
            room.control(session, message, generations, now)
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
            self.with_group(session.group, |room, _, used_outside_room| {
                room.receive(session, fragment, used_outside_room, now)
            })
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
}

impl RoomSlot {
    fn new(id: RoomId, host: MemberId, now: Instant) -> Self {
        Self {
            id,
            host,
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
                flow.invalidate(generations, false);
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
            self.prepare_guests();
        }
        Ok(Control::Resumed)
    }

    fn expire(&mut self, generations: &mut Generations, now: Instant) {
        for flow in self.flows.values_mut() {
            flow.expire(now);
        }
        let expired: Vec<_> = self.members.iter()
            .filter(|(_, member)| member.resume_until.is_some_and(|deadline| now >= deadline))
            .map(|(id, _)| *id)
            .collect();
        let mut changed = !expired.is_empty();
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
            | Message::CloseRoom { request, .. }
            | Message::RestartRoom { request, .. }
            | Message::ReplaceFlow { request, .. } => Some(*request),
            _ => None,
        };
        match self.apply_control(session, message, generations, now) {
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
            Message::OpenRoom { request, expected_room } => {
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
                self.grant_room(id, request, generations, now);
            }
            Message::HostReady { room } => {
                let slot = self.require_host(id, room)?;
                if slot.preparation.take().is_some() {
                    self.broadcast(Message::RoomOpened { request: None, room, host: id });
                    self.publish();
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
                self.grant_room(id, request, generations, now);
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

    fn grant_room(&mut self, host: MemberId, request: RequestId, generations: &mut Generations, now: Instant) {
        let room = advance(&mut generations.room);
        self.flows.clear();
        self.last_guest_sent = 0;
        self.room = Some(RoomSlot::new(room, host, now));
        self.send(host, Message::RoomGranted { request, room });
        self.publish();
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
        if slot.host == id {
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
        if self.online(guest).is_none() {
            return false;
        }
        let Some(flow) = self.flows.get(&guest).filter(|flow| {
            flow.local_ready && flow.phase == FlowPhase::WaitingForGuest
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
        if self.online(guest).is_none() {
            return Ok(());
        }
        if ready && flow.phase == FlowPhase::Ready {
            return Ok(());
        }
        let ready = ready
            && self.send(guest, Message::GuestReady { route })
            && self.send(host, Message::GuestReady { route });
        if let Some(flow) = self.flows.get_mut(&guest) {
            if ready {
                flow.phase = FlowPhase::Ready;
            } else {
                flow.invalidate(generations, true);
            }
        }
        self.publish();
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
            && self.online(flow.route.flow.guest).is_some()
    }

    fn data_bytes(&self) -> usize {
        self.flows.values().map(GuestFlow::data_bytes).sum()
    }

    fn receive(
        &mut self,
        session: Session,
        fragment: Fragment<'_>,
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
        let lane = flow.lane_mut(direction);
        match lane.assembler.push(fragment, now) {
            Ok(Some(packet)) => {
                lane.enqueue(packet, now);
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
        let members = self.members.iter().map(|(&id, member)| {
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
    fn enqueue(&mut self, packet: Packet, now: Instant) {
        self.packet_bytes += packet.payload.len();
        self.packets.push_back(BufferedPacket { packet, expires_at: now + lan::ASSEMBLY_TIMEOUT });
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
