//! LAN 控制流和不可靠游戏数据报的共享协议。

use std::{
    collections::{HashMap, hash_map::Entry},
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::{Duration, Instant},
};

use crate::{Group, SliceReader, invalid, put_u16, put_u32, put_u64};

pub const ALPN: &[u8] = b"netburrow-lan/1";
pub const VERSION: u16 = 1;
pub const MAX_CONTROL_FRAME: usize = 4096;
pub const MAX_NAME_CHARS: usize = 24;
pub const MAX_NAME_BYTES: usize = 4 * MAX_NAME_CHARS;
pub const MAX_MEMBERS: usize = 4;
pub const MAX_GUESTS: usize = MAX_MEMBERS - 1;
pub const RESUME_TIMEOUT: Duration = Duration::from_secs(30);
pub const HOST_READY_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_PACKET_SIZE: usize = 1200;
pub const MAX_FRAGMENTS: usize = 2;
pub const MAX_PENDING_PACKETS: usize = 64;
pub const MAX_PENDING_BYTES: usize = 128 * 1024;
pub const MAX_GLOBAL_BYTES: usize = 16 * 1024 * 1024;
pub const ASSEMBLY_TIMEOUT: Duration = Duration::from_millis(100);
pub const FRAGMENT_HEADER_SIZE: usize = 44;
pub const MIN_DATAGRAM_CAPACITY: usize =
    FRAGMENT_HEADER_SIZE + MAX_PACKET_SIZE.div_ceil(MAX_FRAGMENTS);

pub type MemberId = u64;
pub type ConnectionId = u64;
pub type RoomId = u64;
pub type GameId = u64;
pub type RouteId = u64;
pub type RequestId = u64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ResumeToken(pub [u8; 32]);

impl fmt::Debug for ResumeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResumeToken([redacted])")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Role {
    Pending = 0,
    Host = 1,
    Guest = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RoomState {
    Preparing = 0,
    Open = 1,
    Suspended = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Room {
    pub id: RoomId,
    pub host: MemberId,
    pub state: RoomState,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct Flow {
    pub room: RoomId,
    pub guest: MemberId,
    pub game: GameId,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct Route {
    pub flow: Flow,
    pub id: RouteId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    pub sent: bool,
    pub received: bool,
    pub unreachable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: MemberId,
    pub name: String,
    pub role: Role,
    pub recovering: bool,
    pub route_ready: bool,
    pub observation: Observation,
    pub rtt_ms: Option<u32>,
    /// 只有客机携带自己的路由。恢复中可保留关联，但还需重新确认就绪。
    pub route: Option<Route>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub room: Option<Room>,
    pub members: Vec<Member>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ErrorCode {
    Version = 1,
    Unauthorized = 2,
    GroupFull = 3,
    ResumeUnavailable = 4,
    RoomTaken = 5,
    Stale = 6,
    InvalidState = 7,
    Capacity = 8,
    Protocol = 9,
    DatagramUnavailable = 10,
    PublicUnavailable = 11,
    PublicBusy = 12,
}

// Join 与 Resume 包含组码，避免 Debug 输出原始消息。
#[derive(Clone, PartialEq, Eq)]
pub enum Message {
    Join {
        version: u16,
        group: Group,
        name: String,
    },
    Welcome {
        member: MemberId,
        token: ResumeToken,
        connection: ConnectionId,
        snapshot: Snapshot,
    },
    Resume {
        version: u16,
        group: Group,
        member: MemberId,
        token: ResumeToken,
    },
    Resumed {
        member: MemberId,
        connection: ConnectionId,
        snapshot: Snapshot,
    },
    ResumeAck {
        connection: ConnectionId,
    },
    OpenRoom {
        request: RequestId,
        expected_room: Option<RoomId>,
    },
    /// 显式申请普通 UDP 入口，旧客户端不会收到这一路径的扩展消息。
    OpenDirectRoom {
        request: RequestId,
        expected_room: Option<RoomId>,
    },
    PublicEndpoint {
        room: RoomId,
        address: SocketAddr,
    },
    RoomGranted {
        request: RequestId,
        room: RoomId,
    },
    HostReady {
        room: RoomId,
    },
    CloseRoom {
        request: RequestId,
        room: RoomId,
    },
    RestartRoom {
        request: RequestId,
        room: RoomId,
    },
    RoomOpened {
        request: Option<RequestId>,
        room: RoomId,
        host: MemberId,
    },
    RoomSuspended {
        room: RoomId,
    },
    RoomClosed {
        request: Option<RequestId>,
        room: RoomId,
    },
    LocalReady {
        room: RoomId,
        ready: bool,
    },
    GuestAdded {
        /// Relay 为准备中的映射分配路由代次，房主确认时需带回同一个值。
        route: Route,
    },
    HostFlowReady {
        route: Route,
        ready: bool,
    },
    GuestReady {
        route: Route,
    },
    ReplaceFlow {
        request: RequestId,
        previous: Flow,
    },
    FlowStatus {
        route: Route,
        observation: Observation,
        rtt_ms: Option<u32>,
    },
    Members(Snapshot),
    PeerLeft {
        member: MemberId,
    },
    Leave,
    Error {
        request: Option<RequestId>,
        code: ErrorCode,
    },
}

const JOIN: u8 = 1;
const WELCOME: u8 = 2;
const RESUME: u8 = 3;
const RESUMED: u8 = 4;
const RESUME_ACK: u8 = 5;
const OPEN_ROOM: u8 = 6;
const ROOM_GRANTED: u8 = 7;
const HOST_READY: u8 = 8;
const CLOSE_ROOM: u8 = 9;
const RESTART_ROOM: u8 = 10;
const ROOM_OPENED: u8 = 11;
const ROOM_SUSPENDED: u8 = 12;
const ROOM_CLOSED: u8 = 13;
const LOCAL_READY: u8 = 14;
const GUEST_ADDED: u8 = 15;
const HOST_FLOW_READY: u8 = 16;
const GUEST_READY: u8 = 17;
const REPLACE_FLOW: u8 = 18;
const FLOW_STATUS: u8 = 19;
const MEMBERS: u8 = 20;
const PEER_LEFT: u8 = 21;
const LEAVE: u8 = 22;
const ERROR: u8 = 23;
const OPEN_DIRECT_ROOM: u8 = 24;
const PUBLIC_ENDPOINT: u8 = 25;

/// 编码控制帧正文，调用方单独写入大端 u32 长度。
pub fn encode(message: &Message) -> io::Result<Vec<u8>> {
    use Message::*;

    let mut bytes = Vec::new();
    match message {
        Join { version, group, name } => {
            bytes.push(JOIN);
            put_u16(&mut bytes, *version);
            bytes.extend_from_slice(group);
            put_name(&mut bytes, name)?;
        }
        Welcome {
            member,
            token,
            connection,
            snapshot,
        } => {
            bytes.push(WELCOME);
            put_id(&mut bytes, *member)?;
            bytes.extend_from_slice(&token.0);
            put_id(&mut bytes, *connection)?;
            require_member(snapshot, *member)?;
            put_snapshot(&mut bytes, snapshot)?;
        }
        Resume {
            version,
            group,
            member,
            token,
        } => {
            bytes.push(RESUME);
            put_u16(&mut bytes, *version);
            bytes.extend_from_slice(group);
            put_id(&mut bytes, *member)?;
            bytes.extend_from_slice(&token.0);
        }
        Resumed {
            member,
            connection,
            snapshot,
        } => {
            bytes.push(RESUMED);
            put_id(&mut bytes, *member)?;
            put_id(&mut bytes, *connection)?;
            require_member(snapshot, *member)?;
            put_snapshot(&mut bytes, snapshot)?;
        }
        ResumeAck { connection } => {
            bytes.push(RESUME_ACK);
            put_id(&mut bytes, *connection)?;
        }
        OpenRoom {
            request,
            expected_room,
        } => {
            bytes.push(OPEN_ROOM);
            put_id(&mut bytes, *request)?;
            put_optional_id(&mut bytes, *expected_room)?;
        }
        OpenDirectRoom { request, expected_room } => {
            bytes.push(OPEN_DIRECT_ROOM);
            put_id(&mut bytes, *request)?;
            put_optional_id(&mut bytes, *expected_room)?;
        }
        PublicEndpoint { room, address } => {
            bytes.push(PUBLIC_ENDPOINT);
            put_id(&mut bytes, *room)?;
            put_public_address(&mut bytes, *address)?;
        }
        RoomGranted { request, room } => {
            bytes.push(ROOM_GRANTED);
            put_id(&mut bytes, *request)?;
            put_id(&mut bytes, *room)?;
        }
        HostReady { room } => {
            bytes.push(HOST_READY);
            put_id(&mut bytes, *room)?;
        }
        CloseRoom { request, room } => {
            bytes.push(CLOSE_ROOM);
            put_id(&mut bytes, *request)?;
            put_id(&mut bytes, *room)?;
        }
        RestartRoom { request, room } => {
            bytes.push(RESTART_ROOM);
            put_id(&mut bytes, *request)?;
            put_id(&mut bytes, *room)?;
        }
        RoomOpened { request, room, host } => {
            bytes.push(ROOM_OPENED);
            put_optional_id(&mut bytes, *request)?;
            put_id(&mut bytes, *room)?;
            put_id(&mut bytes, *host)?;
        }
        RoomSuspended { room } => {
            bytes.push(ROOM_SUSPENDED);
            put_id(&mut bytes, *room)?;
        }
        RoomClosed { request, room } => {
            bytes.push(ROOM_CLOSED);
            put_optional_id(&mut bytes, *request)?;
            put_id(&mut bytes, *room)?;
        }
        LocalReady { room, ready } => {
            bytes.push(LOCAL_READY);
            put_id(&mut bytes, *room)?;
            bytes.push(u8::from(*ready));
        }
        GuestAdded { route } => {
            bytes.push(GUEST_ADDED);
            put_route(&mut bytes, *route)?;
        }
        HostFlowReady { route, ready } => {
            bytes.push(HOST_FLOW_READY);
            put_route(&mut bytes, *route)?;
            bytes.push(u8::from(*ready));
        }
        GuestReady { route } => {
            bytes.push(GUEST_READY);
            put_route(&mut bytes, *route)?;
        }
        ReplaceFlow { request, previous } => {
            bytes.push(REPLACE_FLOW);
            put_id(&mut bytes, *request)?;
            put_flow(&mut bytes, *previous)?;
        }
        FlowStatus {
            route,
            observation,
            rtt_ms,
        } => {
            bytes.push(FLOW_STATUS);
            put_route(&mut bytes, *route)?;
            put_observation(&mut bytes, *observation);
            put_rtt(&mut bytes, *rtt_ms)?;
        }
        Members(snapshot) => {
            bytes.push(MEMBERS);
            put_snapshot(&mut bytes, snapshot)?;
        }
        PeerLeft { member } => {
            bytes.push(PEER_LEFT);
            put_id(&mut bytes, *member)?;
        }
        Leave => bytes.push(LEAVE),
        Error { request, code } => {
            bytes.push(ERROR);
            put_optional_id(&mut bytes, *request)?;
            bytes.push(*code as u8);
        }
    }
    if bytes.len() > MAX_CONTROL_FRAME {
        return Err(invalid("LAN control frame exceeds maximum"));
    }
    Ok(bytes)
}

pub fn decode(frame: &[u8]) -> io::Result<Message> {
    use Message::*;

    if !(1..=MAX_CONTROL_FRAME).contains(&frame.len()) {
        return Err(invalid("invalid LAN control frame length"));
    }
    let mut reader = SliceReader::new(frame);
    let message = match reader.u8()? {
        JOIN => Join {
            version: reader.u16()?,
            group: reader.take_array()?,
            name: take_name(&mut reader)?,
        },
        WELCOME => {
            let member = take_id(&mut reader)?;
            let token = ResumeToken(reader.take_array()?);
            let connection = take_id(&mut reader)?;
            let snapshot = take_snapshot(&mut reader)?;
            require_member(&snapshot, member)?;
            Welcome {
                member,
                token,
                connection,
                snapshot,
            }
        }
        RESUME => Resume {
            version: reader.u16()?,
            group: reader.take_array()?,
            member: take_id(&mut reader)?,
            token: ResumeToken(reader.take_array()?),
        },
        RESUMED => {
            let member = take_id(&mut reader)?;
            let connection = take_id(&mut reader)?;
            let snapshot = take_snapshot(&mut reader)?;
            require_member(&snapshot, member)?;
            Resumed {
                member,
                connection,
                snapshot,
            }
        }
        RESUME_ACK => ResumeAck {
            connection: take_id(&mut reader)?,
        },
        OPEN_ROOM => OpenRoom {
            request: take_id(&mut reader)?,
            expected_room: take_optional_id(&mut reader)?,
        },
        OPEN_DIRECT_ROOM => OpenDirectRoom {
            request: take_id(&mut reader)?,
            expected_room: take_optional_id(&mut reader)?,
        },
        PUBLIC_ENDPOINT => PublicEndpoint {
            room: take_id(&mut reader)?,
            address: take_public_address(&mut reader)?,
        },
        ROOM_GRANTED => RoomGranted {
            request: take_id(&mut reader)?,
            room: take_id(&mut reader)?,
        },
        HOST_READY => HostReady {
            room: take_id(&mut reader)?,
        },
        CLOSE_ROOM => CloseRoom {
            request: take_id(&mut reader)?,
            room: take_id(&mut reader)?,
        },
        RESTART_ROOM => RestartRoom {
            request: take_id(&mut reader)?,
            room: take_id(&mut reader)?,
        },
        ROOM_OPENED => RoomOpened {
            request: take_optional_id(&mut reader)?,
            room: take_id(&mut reader)?,
            host: take_id(&mut reader)?,
        },
        ROOM_SUSPENDED => RoomSuspended {
            room: take_id(&mut reader)?,
        },
        ROOM_CLOSED => RoomClosed {
            request: take_optional_id(&mut reader)?,
            room: take_id(&mut reader)?,
        },
        LOCAL_READY => LocalReady {
            room: take_id(&mut reader)?,
            ready: take_bool(&mut reader)?,
        },
        GUEST_ADDED => GuestAdded {
            route: take_route(&mut reader)?,
        },
        HOST_FLOW_READY => HostFlowReady {
            route: take_route(&mut reader)?,
            ready: take_bool(&mut reader)?,
        },
        GUEST_READY => GuestReady {
            route: take_route(&mut reader)?,
        },
        REPLACE_FLOW => ReplaceFlow {
            request: take_id(&mut reader)?,
            previous: take_flow(&mut reader)?,
        },
        FLOW_STATUS => FlowStatus {
            route: take_route(&mut reader)?,
            observation: take_observation(&mut reader)?,
            rtt_ms: take_rtt(&mut reader)?,
        },
        MEMBERS => Members(take_snapshot(&mut reader)?),
        PEER_LEFT => PeerLeft {
            member: take_id(&mut reader)?,
        },
        LEAVE => Leave,
        ERROR => Error {
            request: take_optional_id(&mut reader)?,
            code: take_error_code(&mut reader)?,
        },
        _ => return Err(invalid("unknown LAN control message")),
    };
    reader.finish()?;
    Ok(message)
}

pub fn valid_public_address(address: SocketAddr) -> bool {
    address.port() != 0 && !address.ip().is_unspecified() && !address.ip().is_multicast()
        && !matches!(address, SocketAddr::V6(value) if value.scope_id() != 0 || value.flowinfo() != 0)
        && address.ip() != IpAddr::V4(Ipv4Addr::BROADCAST)
}

fn put_public_address(bytes: &mut Vec<u8>, address: SocketAddr) -> io::Result<()> {
    if !valid_public_address(address) {
        return Err(invalid("invalid public UDP address"));
    }
    match address.ip() {
        IpAddr::V4(ip) => { bytes.push(4); bytes.extend_from_slice(&ip.octets()); }
        IpAddr::V6(ip) => { bytes.push(6); bytes.extend_from_slice(&ip.octets()); }
    }
    put_u16(bytes, address.port());
    Ok(())
}

fn take_public_address(reader: &mut SliceReader<'_>) -> io::Result<SocketAddr> {
    let ip = match reader.u8()? {
        4 => IpAddr::V4(Ipv4Addr::from(reader.take_array::<4>()?)),
        6 => IpAddr::V6(Ipv6Addr::from(reader.take_array::<16>()?)),
        _ => return Err(invalid("invalid public UDP address family")),
    };
    let address = SocketAddr::new(ip, reader.u16()?);
    if !valid_public_address(address) {
        return Err(invalid("invalid public UDP address"));
    }
    Ok(address)
}

fn put_id(bytes: &mut Vec<u8>, id: u64) -> io::Result<()> {
    if id == 0 {
        return Err(invalid("zero LAN identifier"));
    }
    put_u64(bytes, id);
    Ok(())
}

fn take_id(reader: &mut SliceReader<'_>) -> io::Result<u64> {
    let id = reader.u64()?;
    if id == 0 {
        return Err(invalid("zero LAN identifier"));
    }
    Ok(id)
}

fn put_optional_id(bytes: &mut Vec<u8>, id: Option<u64>) -> io::Result<()> {
    match id {
        Some(id) => put_id(bytes, id),
        None => {
            put_u64(bytes, 0);
            Ok(())
        }
    }
}

fn take_optional_id(reader: &mut SliceReader<'_>) -> io::Result<Option<u64>> {
    let id = reader.u64()?;
    Ok((id != 0).then_some(id))
}

fn take_bool(reader: &mut SliceReader<'_>) -> io::Result<bool> {
    match reader.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(invalid("invalid LAN boolean")),
    }
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.len() > MAX_NAME_BYTES
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(invalid("invalid LAN display name"));
    }
    Ok(())
}

fn put_name(bytes: &mut Vec<u8>, name: &str) -> io::Result<()> {
    validate_name(name)?;
    bytes.push(name.len() as u8);
    bytes.extend_from_slice(name.as_bytes());
    Ok(())
}

fn take_name(reader: &mut SliceReader<'_>) -> io::Result<String> {
    let len = usize::from(reader.u8()?);
    if len > MAX_NAME_BYTES {
        return Err(invalid("LAN display name exceeds maximum"));
    }
    let name = std::str::from_utf8(reader.bytes(len)?)
        .map_err(|_| invalid("invalid UTF-8 LAN display name"))?;
    validate_name(name)?;
    Ok(name.to_owned())
}

fn put_flow(bytes: &mut Vec<u8>, flow: Flow) -> io::Result<()> {
    put_id(bytes, flow.room)?;
    put_id(bytes, flow.guest)?;
    put_id(bytes, flow.game)
}

fn take_flow(reader: &mut SliceReader<'_>) -> io::Result<Flow> {
    Ok(Flow {
        room: take_id(reader)?,
        guest: take_id(reader)?,
        game: take_id(reader)?,
    })
}

fn put_route(bytes: &mut Vec<u8>, route: Route) -> io::Result<()> {
    put_flow(bytes, route.flow)?;
    put_id(bytes, route.id)
}

fn take_route(reader: &mut SliceReader<'_>) -> io::Result<Route> {
    Ok(Route {
        flow: take_flow(reader)?,
        id: take_id(reader)?,
    })
}

fn put_observation(bytes: &mut Vec<u8>, observation: Observation) {
    let bits = u8::from(observation.sent)
        | (u8::from(observation.received) << 1)
        | (u8::from(observation.unreachable) << 2);
    bytes.push(bits);
}

fn take_observation(reader: &mut SliceReader<'_>) -> io::Result<Observation> {
    let bits = reader.u8()?;
    if bits & !0b111 != 0 {
        return Err(invalid("invalid LAN observation"));
    }
    Ok(Observation {
        sent: bits & 1 != 0,
        received: bits & 2 != 0,
        unreachable: bits & 4 != 0,
    })
}

fn put_rtt(bytes: &mut Vec<u8>, rtt_ms: Option<u32>) -> io::Result<()> {
    if rtt_ms == Some(u32::MAX) {
        return Err(invalid("invalid LAN round-trip time"));
    }
    put_u32(bytes, rtt_ms.unwrap_or(u32::MAX));
    Ok(())
}

fn take_rtt(reader: &mut SliceReader<'_>) -> io::Result<Option<u32>> {
    let rtt_ms = reader.u32()?;
    Ok((rtt_ms != u32::MAX).then_some(rtt_ms))
}

fn put_snapshot(bytes: &mut Vec<u8>, snapshot: &Snapshot) -> io::Result<()> {
    validate_snapshot(snapshot)?;
    bytes.push(u8::from(snapshot.room.is_some()));
    if let Some(room) = snapshot.room {
        put_id(bytes, room.id)?;
        put_id(bytes, room.host)?;
        bytes.push(room.state as u8);
    }

    bytes.push(snapshot.members.len() as u8);
    for member in &snapshot.members {
        put_id(bytes, member.id)?;
        put_name(bytes, &member.name)?;
        bytes.push(member.role as u8);
        bytes.push(u8::from(member.recovering));
        bytes.push(u8::from(member.route_ready));
        put_observation(bytes, member.observation);
        put_rtt(bytes, member.rtt_ms)?;
        bytes.push(u8::from(member.route.is_some()));
        if let Some(route) = member.route {
            put_route(bytes, route)?;
        }
    }
    Ok(())
}

fn take_snapshot(reader: &mut SliceReader<'_>) -> io::Result<Snapshot> {
    let room = if take_bool(reader)? {
        Some(Room {
            id: take_id(reader)?,
            host: take_id(reader)?,
            state: match reader.u8()? {
                0 => RoomState::Preparing,
                1 => RoomState::Open,
                2 => RoomState::Suspended,
                _ => return Err(invalid("invalid LAN room state")),
            },
        })
    } else {
        None
    };

    let count = usize::from(reader.u8()?);
    if count > MAX_MEMBERS {
        return Err(invalid("LAN member count exceeds maximum"));
    }
    let mut members = Vec::with_capacity(count);
    for _ in 0..count {
        members.push(Member {
            id: take_id(reader)?,
            name: take_name(reader)?,
            role: match reader.u8()? {
                0 => Role::Pending,
                1 => Role::Host,
                2 => Role::Guest,
                _ => return Err(invalid("invalid LAN member role")),
            },
            recovering: take_bool(reader)?,
            route_ready: take_bool(reader)?,
            observation: take_observation(reader)?,
            rtt_ms: take_rtt(reader)?,
            route: if take_bool(reader)? {
                Some(take_route(reader)?)
            } else {
                None
            },
        });
    }
    let snapshot = Snapshot { room, members };
    validate_snapshot(&snapshot)?;
    Ok(snapshot)
}

fn validate_snapshot(snapshot: &Snapshot) -> io::Result<()> {
    if snapshot.members.len() > MAX_MEMBERS {
        return Err(invalid("LAN member count exceeds maximum"));
    }
    if let Some(room) = snapshot.room {
        require_member(snapshot, room.host)?;
    }

    for (index, member) in snapshot.members.iter().enumerate() {
        if snapshot.members[..index]
            .iter()
            .any(|other| other.id == member.id)
        {
            return Err(invalid("duplicate LAN member"));
        }
        let is_host = snapshot.room.is_some_and(|room| room.host == member.id);
        if (member.role == Role::Host) != is_host
            || (snapshot.room.is_none() && member.role != Role::Pending)
        {
            return Err(invalid("invalid LAN room membership"));
        }
        if let Some(route) = member.route {
            if member.role != Role::Guest
                || route.flow.guest != member.id
                || !snapshot.room.is_some_and(|room| room.id == route.flow.room)
            {
                return Err(invalid("invalid LAN member route"));
            }
        }
        if member.route_ready
            && (member.role == Role::Pending
                || (member.role == Role::Guest && member.route.is_none()))
        {
            return Err(invalid("invalid LAN member readiness"));
        }
    }
    Ok(())
}

fn require_member(snapshot: &Snapshot, id: MemberId) -> io::Result<()> {
    if snapshot.members.len() > MAX_MEMBERS || !snapshot.members.iter().any(|member| member.id == id)
    {
        return Err(invalid("LAN member missing from snapshot"));
    }
    Ok(())
}

fn take_error_code(reader: &mut SliceReader<'_>) -> io::Result<ErrorCode> {
    match reader.u8()? {
        1 => Ok(ErrorCode::Version),
        2 => Ok(ErrorCode::Unauthorized),
        3 => Ok(ErrorCode::GroupFull),
        4 => Ok(ErrorCode::ResumeUnavailable),
        5 => Ok(ErrorCode::RoomTaken),
        6 => Ok(ErrorCode::Stale),
        7 => Ok(ErrorCode::InvalidState),
        8 => Ok(ErrorCode::Capacity),
        9 => Ok(ErrorCode::Protocol),
        10 => Ok(ErrorCode::DatagramUnavailable),
        11 => Ok(ErrorCode::PublicUnavailable),
        12 => Ok(ErrorCode::PublicBusy),
        _ => Err(invalid("invalid LAN error code")),
    }
}

pub struct Packet {
    pub route: Route,
    /// 由发送方在本路由内递增，接收端允许乱序到达。
    pub sequence: u64,
    pub payload: Vec<u8>,
}

pub struct Fragment<'a> {
    pub route: Route,
    pub sequence: u64,
    pub index: u8,
    pub count: u8,
    pub total_len: u16,
    pub payload: &'a [u8],
}

impl<'a> Fragment<'a> {
    pub fn decode(data: &'a [u8]) -> io::Result<Self> {
        if !(FRAGMENT_HEADER_SIZE + 1..=FRAGMENT_HEADER_SIZE + MAX_PACKET_SIZE)
            .contains(&data.len())
        {
            return Err(invalid("invalid LAN fragment size"));
        }

        let mut reader = SliceReader::new(data);
        let fragment = Self {
            route: take_route(&mut reader)?,
            sequence: take_id(&mut reader)?,
            total_len: reader.u16()?,
            index: reader.u8()?,
            count: reader.u8()?,
            payload: reader.bytes(data.len() - FRAGMENT_HEADER_SIZE)?,
        };
        reader.finish()?;
        fragment.validate()?;
        Ok(fragment)
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let mut bytes = Vec::with_capacity(FRAGMENT_HEADER_SIZE + self.payload.len());
        put_route(&mut bytes, self.route)?;
        put_id(&mut bytes, self.sequence)?;
        put_u16(&mut bytes, self.total_len);
        bytes.push(self.index);
        bytes.push(self.count);
        bytes.extend_from_slice(self.payload);
        Ok(bytes)
    }

    fn validate(&self) -> io::Result<()> {
        let Route { flow, id } = self.route;
        if [flow.room, flow.guest, flow.game, id, self.sequence].contains(&0) {
            return Err(invalid("zero LAN fragment identifier"));
        }

        let total_len = usize::from(self.total_len);
        if !(1..=MAX_PACKET_SIZE).contains(&total_len) {
            return Err(invalid("invalid LAN packet size"));
        }
        // 两片时固定前片向上取整，收包时可以直接检查各片长度。
        let expected_len = match (self.count, self.index) {
            (1, 0) => total_len,
            (2, 0) if total_len > 1 => total_len.div_ceil(2),
            (2, 1) if total_len > 1 => total_len / 2,
            _ => return Err(invalid("invalid LAN fragment index or count")),
        };
        if self.payload.len() != expected_len {
            return Err(invalid("invalid LAN fragment payload length"));
        }
        Ok(())
    }
}

/// capacity 为当前 QUIC 路径允许的 DATAGRAM 载荷字节数，含分片头。
pub fn fragment_packet(packet: &Packet, capacity: usize) -> io::Result<Vec<Vec<u8>>> {
    let total_len = packet.payload.len();
    if !(1..=MAX_PACKET_SIZE).contains(&total_len) {
        return Err(invalid("invalid LAN packet size"));
    }

    let payload_capacity = capacity.saturating_sub(FRAGMENT_HEADER_SIZE);
    let (count, chunk_size) = if total_len <= payload_capacity {
        (1, total_len)
    } else {
        (MAX_FRAGMENTS as u8, total_len.div_ceil(MAX_FRAGMENTS))
    };
    if chunk_size > payload_capacity || usize::from(count) > total_len {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "LAN path cannot carry this packet in two fragments",
        ));
    }

    packet
        .payload
        .chunks(chunk_size)
        .enumerate()
        .map(|(index, payload)| {
            Fragment {
                route: packet.route,
                sequence: packet.sequence,
                index: index as u8,
                count,
                total_len: total_len as u16,
                payload,
            }
            .encode()
        })
        .collect()
}

/// 一个客机的一条收包方向。调用方先授权当前路由，换代或暂停时清空。
#[derive(Default)]
pub struct Assembler {
    route: Option<Route>,
    pending: HashMap<u64, PartialPacket>,
    pending_bytes: usize,
    closed: ClosedSequences,
}

struct PartialPacket {
    received_at: Instant,
    total_len: u16,
    index: u8,
    payload: Vec<u8>,
}

impl Assembler {
    pub fn push(&mut self, fragment: Fragment<'_>, now: Instant) -> io::Result<Option<Packet>> {
        fragment.validate()?;
        if *self.route.get_or_insert(fragment.route) != fragment.route {
            return Err(invalid("LAN fragment route changed during assembly"));
        }

        self.expire(now);
        let sequence = fragment.sequence;
        if self.closed.contains(sequence) {
            return Ok(None);
        }

        let pending_len = self.pending.len();
        let total_len = usize::from(fragment.total_len);
        let payload = match self.pending.entry(sequence) {
            Entry::Occupied(entry) => {
                let first = entry.get();
                let same_packet = fragment.count == 2 && first.total_len == fragment.total_len;
                if same_packet
                    && first.index == fragment.index
                    && first.payload.as_slice() == fragment.payload
                {
                    return Ok(None);
                }

                let first = entry.remove();
                self.pending_bytes -= usize::from(first.total_len);
                self.closed.insert(sequence);
                if !same_packet || first.index == fragment.index {
                    return Err(invalid("conflicting LAN fragments"));
                }

                let mut payload = Vec::with_capacity(total_len);
                if first.index == 0 {
                    payload.extend_from_slice(&first.payload);
                    payload.extend_from_slice(fragment.payload);
                } else {
                    payload.extend_from_slice(fragment.payload);
                    payload.extend_from_slice(&first.payload);
                }
                payload
            }
            Entry::Vacant(_) if fragment.count == 1 => {
                self.closed.insert(sequence);
                fragment.payload.to_vec()
            }
            Entry::Vacant(entry) => {
                if pending_len >= MAX_PENDING_PACKETS
                    || self.pending_bytes + total_len > MAX_PENDING_BYTES
                {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "LAN reassembly capacity exceeded",
                    ));
                }
                entry.insert(PartialPacket {
                    received_at: now,
                    total_len: fragment.total_len,
                    index: fragment.index,
                    payload: fragment.payload.to_vec(),
                });
                self.pending_bytes += total_len;
                return Ok(None);
            }
        };
        Ok(Some(Packet {
            route: fragment.route,
            sequence,
            payload,
        }))
    }

    pub fn expire(&mut self, now: Instant) {
        let closed = &mut self.closed;
        let pending_bytes = &mut self.pending_bytes;
        self.pending.retain(|sequence, partial| {
            if closed.contains(*sequence)
                || now.saturating_duration_since(partial.received_at) >= ASSEMBLY_TIMEOUT
            {
                *pending_bytes -= usize::from(partial.total_len);
                closed.insert(*sequence);
                false
            } else {
                true
            }
        });
    }

    pub fn clear(&mut self) {
        self.route = None;
        self.pending.clear();
        self.pending_bytes = 0;
        self.closed = ClosedSequences::default();
    }

    pub fn is_pending(&self, sequence: u64) -> bool {
        !self.closed.contains(sequence) && self.pending.contains_key(&sequence)
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// 按完整包大小计入预算，包含仍在等待的片。
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }
}

/// 记录完成或过期的数据报。超过窗口的序号直接丢弃，避免迟到片重新开组。
#[derive(Default)]
struct ClosedSequences {
    highest: u64,
    bits: u128,
}

impl ClosedSequences {
    fn contains(&self, sequence: u64) -> bool {
        if sequence > self.highest {
            return false;
        }
        let distance = self.highest - sequence;
        distance >= u64::from(u128::BITS) || self.bits & (1u128 << distance) != 0
    }

    fn insert(&mut self, sequence: u64) {
        if sequence > self.highest {
            let advance = sequence - self.highest;
            self.bits = if advance >= u64::from(u128::BITS) {
                1
            } else {
                (self.bits << advance) | 1
            };
            self.highest = sequence;
        } else {
            let distance = self.highest - sequence;
            if distance < u64::from(u128::BITS) {
                self.bits |= 1u128 << distance;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: RouteId) -> Route {
        Route {
            flow: Flow {
                room: 10,
                guest: 2,
                game: 20,
            },
            id,
        }
    }

    fn packet(route: Route, sequence: u64) -> Packet {
        Packet {
            route,
            sequence,
            payload: (0..1200).map(|index| (index % 251) as u8).collect(),
        }
    }

    #[test]
    fn control_frame_checks_snapshot_boundaries_and_redacts_credentials() {
        let route = route(30);
        let token = ResumeToken([0xd3; 32]);
        let guest = Member {
            id: route.flow.guest,
            name: "客机".to_owned(),
            role: Role::Guest,
            recovering: true,
            route_ready: false,
            observation: Observation::default(),
            rtt_ms: Some(27),
            route: Some(route),
        };
        let mut snapshot = Snapshot {
            room: Some(Room {
                id: route.flow.room,
                host: 1,
                state: RoomState::Suspended,
            }),
            members: vec![
                Member {
                    id: 1,
                    name: "房主".to_owned(),
                    role: Role::Host,
                    recovering: true,
                    route_ready: false,
                    observation: Observation::default(),
                    rtt_ms: None,
                    route: None,
                },
                guest.clone(),
            ],
        };
        let welcome = Message::Welcome {
            member: guest.id,
            token,
            connection: 40,
            snapshot: snapshot.clone(),
        };
        let mut frame = encode(&welcome).unwrap();
        assert!(decode(&frame).is_ok_and(|message| message == welcome));
        assert!(decode(&frame[..frame.len() - 1]).is_err());
        frame.push(0);
        assert!(decode(&frame).is_err());

        for message in [
            Message::OpenDirectRoom { request: 41, expected_room: None },
            Message::PublicEndpoint { room: 10, address: "192.0.2.1:29506".parse().unwrap() },
            Message::PublicEndpoint { room: 10, address: "[2001:db8::1]:29506".parse().unwrap() },
            Message::Error { request: Some(41), code: ErrorCode::PublicUnavailable },
            Message::Error { request: Some(41), code: ErrorCode::PublicBusy },
        ] {
            let mut frame = encode(&message).unwrap();
            assert!(decode(&frame).is_ok_and(|decoded| decoded == message));
            assert!(decode(&frame[..frame.len() - 1]).is_err());
            frame.push(0);
            assert!(decode(&frame).is_err());
        }
        assert!(encode(&Message::PublicEndpoint {
            room: 10, address: "0.0.0.0:29506".parse().unwrap(),
        }).is_err());

        let mut ready = encode(&Message::LocalReady {
            room: route.flow.room,
            ready: true,
        })
        .unwrap();
        *ready.last_mut().unwrap() = 2;
        assert!(decode(&ready).is_err());

        snapshot.members.push(guest);
        assert!(encode(&Message::Members(snapshot)).is_err());
        assert_eq!(format!("{:?}", Some(token)), "Some(ResumeToken([redacted]))");
    }

    #[test]
    fn largest_packet_reassembles_out_of_order_and_ignores_duplicates() {
        let packet = packet(route(30), 1);
        let parts = fragment_packet(&packet, MIN_DATAGRAM_CAPACITY).unwrap();
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|part| part.len() <= MIN_DATAGRAM_CAPACITY));
        assert_eq!(
            fragment_packet(&packet, MIN_DATAGRAM_CAPACITY - 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported,
        );

        let mut assembler = Assembler::default();
        let now = Instant::now();
        let first = || Fragment::decode(&parts[0]).unwrap();
        let second = || Fragment::decode(&parts[1]).unwrap();
        assert!(assembler.push(second(), now).unwrap().is_none());
        assert!(assembler.push(second(), now).unwrap().is_none());
        let complete = assembler.push(first(), now).unwrap().unwrap();
        assert_eq!(complete.route, packet.route);
        assert_eq!(complete.sequence, packet.sequence);
        assert_eq!(complete.payload, packet.payload);
        assert!(assembler.push(first(), now).unwrap().is_none());
        assert!(assembler.push(second(), now).unwrap().is_none());
    }

    #[test]
    fn expired_fragments_cannot_reopen_and_routes_cannot_mix() {
        let packet = packet(route(30), 1);
        let parts = fragment_packet(&packet, MIN_DATAGRAM_CAPACITY).unwrap();
        let first = || Fragment::decode(&parts[0]).unwrap();
        let second = || Fragment::decode(&parts[1]).unwrap();
        let mut assembler = Assembler::default();
        let now = Instant::now();
        assert!(assembler.push(first(), now).unwrap().is_none());

        let expired = now + ASSEMBLY_TIMEOUT;
        assert!(assembler.push(second(), expired).unwrap().is_none());
        assert!(assembler.push(first(), expired).unwrap().is_none());
        assert!(assembler.push(second(), expired).unwrap().is_none());
        assert_eq!(assembler.pending_len(), 0);

        let next_route_packet = Packet { route: route(31), ..packet };
        let next_parts = fragment_packet(&next_route_packet, MIN_DATAGRAM_CAPACITY).unwrap();
        let next_first = || Fragment::decode(&next_parts[0]).unwrap();
        let next_second = || Fragment::decode(&next_parts[1]).unwrap();
        assert!(assembler.push(next_first(), expired).is_err());
        assembler.clear();
        assert!(assembler.push(next_first(), expired).unwrap().is_none());
        assert!(assembler.push(next_second(), expired).unwrap().is_some());
    }

    #[test]
    fn full_reassembly_budget_accepts_remaining_parts_of_reserved_packets() {
        let mut packet = packet(route(30), 1);
        let mut assembler = Assembler::default();
        let now = Instant::now();
        for sequence in 1..=MAX_PENDING_PACKETS as u64 {
            packet.sequence = sequence;
            let parts = fragment_packet(&packet, MIN_DATAGRAM_CAPACITY).unwrap();
            let first = Fragment::decode(&parts[0]).unwrap();
            assert!(assembler.push(first, now).unwrap().is_none());
        }
        let full_bytes = MAX_PENDING_PACKETS * packet.payload.len();
        assert_eq!(assembler.pending_bytes(), full_bytes);

        let full_sequence = packet.sequence;
        packet.sequence += 1;
        let next_parts = fragment_packet(&packet, MIN_DATAGRAM_CAPACITY).unwrap();
        let next_first = || Fragment::decode(&next_parts[0]).unwrap();
        let overflow = assembler.push(next_first(), now).err().unwrap();
        assert_eq!(overflow.kind(), io::ErrorKind::WouldBlock);

        packet.sequence = full_sequence;
        let parts = fragment_packet(&packet, MIN_DATAGRAM_CAPACITY).unwrap();
        let second = Fragment::decode(&parts[1]).unwrap();
        let complete = assembler.push(second, now).unwrap().unwrap();
        assert_eq!(complete.payload, packet.payload);
        assert_eq!(assembler.pending_bytes(), full_bytes - packet.payload.len());
        assert!(assembler.push(next_first(), now).unwrap().is_none());
        assert_eq!(assembler.pending_bytes(), full_bytes);
    }
}
