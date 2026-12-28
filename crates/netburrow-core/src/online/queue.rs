//! 客户端交接队列。兼容包与身份变化严格 FIFO；新版临时副本按对限流、过期即弃。
use super::{Fault, Frame, Grant, Lane, Message, Policy, Result, RoomCommand, RoomEvent, Session, State};
use crate::pairs::WriteProof;
use netburrow_protocol::{MAX_FRAME, MAX_PAYLOAD, Packet, delivery::Frame as Pair, encode, resume::Window};
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

const MAX_OLD: usize = 4 * 1024 * 1024;
const MAX_NEW: usize = 1024 * 1024;
const MAX_PAIR: usize = MAX_NEW / 3;
const MAX_QUEUED: usize = 512;

/// 各类都有固定轮次；控制消息的高频发送不能重置可靠/实时的成员游标。
#[derive(Default)]
struct Rotation {
    next: usize,
    last: [u64; 3],
}

impl Rotation {
    fn choose(&mut self, items: impl Iterator<Item = (u64, Lane)>) -> Option<usize> {
        let order = [Lane::Control, Lane::Realtime, Lane::Control, Lane::Reliable];
        let slot = |lane| match lane { Lane::Control => 0, Lane::Realtime => 1, Lane::Reliable => 2 };
        let (index, (peer, lane)) = items.enumerate().min_by_key(|(_, (peer, lane))| {
            let turn = (0..4).find(|n| order[(self.next + n) % 4] == *lane).unwrap();
            (turn, *peer <= self.last[slot(*lane)], *peer)
        })?;
        self.last[slot(lane)] = peer;
        self.next = (self.next + 1) % 4;
        Some(index)
    }
}

// 每对单独留出一条完整信令、就绪/确认控制以及另一条游戏通道的空间。
fn accepts(n: usize, used: usize, same: usize, same_bytes: usize, lane: Lane, cost: usize) -> bool {
    let (items, bytes) = match lane {
        Lane::Control => (24, 96 * 1024),
        Lane::Realtime => (24, 96 * 1024),
        Lane::Reliable => (32, MAX_PAIR - 192 * 1024),
    };
    n < 80 && used + cost <= MAX_PAIR && same < items && same_bytes + cost <= bytes
}

#[derive(Default)]
pub(super) struct Inbox {
    events: VecDeque<Event>,
    legacy_bytes: usize,
    volatile_bytes: usize,
    pub(super) written: (u64, u64),
    since_written: u8,
    rotation: Rotation,
}

struct Event {
    event: RoomEvent,
    cost: usize,
    peer: Option<u64>,
    expires: Option<Instant>,
    lane: Option<Lane>,
}

impl Inbox {
    pub(super) fn invalidate_game(&mut self) {
        self.events.retain(|e| match &e.event {
            RoomEvent::Ready { .. } | RoomEvent::Data { .. } => {
                self.volatile_bytes -= e.cost;
                false
            }
            RoomEvent::Compat(_) => {
                self.legacy_bytes -= e.cost;
                false
            }
            _ => true,
        });
    }

    pub fn retire(&mut self, peer: u64, path: bool) {
        self.events.retain(|e| {
            let drop = (e.peer == Some(peer) && (path || matches!(e.event, RoomEvent::Signal { .. })))
                || matches!(&e.event, RoomEvent::Grant { peer: id, grant: Some(_) } if *id == peer);
            if drop {
                self.volatile_bytes -= e.cost;
            }
            !drop
        });
    }

    pub fn written(&mut self, bytes: usize) {
        self.written.0 += 1;
        self.written.1 += bytes as u64;
    }

    pub fn push(&mut self, event: RoomEvent) -> Result<()> {
        if let RoomEvent::Grant { peer, grant: Some(next) } = &event
            && let Some(slot) = self.events.iter_mut().find(|e| {
                matches!(&e.event, RoomEvent::Grant { peer: id, grant: Some(old) }
                    if id == peer && next.authority.same(&old.authority))
            })
        {
            // 只在同一持续授权内合并，保留初次交付相对于信令的位置。
            slot.event = event;
            return Ok(());
        }
        if let RoomEvent::Grant { peer, grant: None } = &event {
            // 撤权只关闭已有通道，不打开任何新身份，可越过旧数据，但不改变成员屏障间的顺序。
            self.events
                .retain(|e| !matches!(&e.event, RoomEvent::Grant { peer: id, grant: None } if id == peer));
            if self.events.len() >= MAX_QUEUED * 2 {
                return Err(Fault::Network);
            }
            self.events.push_front(Event { event, cost: 0, peer: None, expires: None, lane: None });
            return Ok(());
        }
        let mut lane = Lane::Control;
        let (cost, peer, expires) = match &event {
            RoomEvent::Data { peer, bytes } => {
                let Ok(data) = Pair::decode(bytes) else { return Ok(()) };
                lane = data.lane();
                (bytes.len(), Some(*peer), Some(Instant::now() + ttl(lane)))
            }
            RoomEvent::Signal { peer, bytes, .. } => {
                (bytes.len(), Some(*peer), Some(Instant::now() + ttl(Lane::Control)))
            }
            RoomEvent::Compat(p) if p.send_type <= 1 => {
                (p.payload.len(), None, Some(Instant::now() + ttl(Lane::Realtime)))
            }
            RoomEvent::Compat(p) => (p.payload.len(), None, None),
            RoomEvent::Ready { from, .. } => {
                (64, Some(from.client_id), Some(Instant::now() + ttl(Lane::Control)))
            }
            _ => (0, None, None),
        };
        let legacy = self.events.iter().filter(|e| e.peer.is_none()).count();
        if let Some(id) = peer {
            let peers = self.events.iter().filter(|e| e.peer == Some(id));
            let (n, used) = peers.clone().fold((0, 0), |(n, b), e| (n + 1, b + e.cost));
            let (same, bytes) = peers.filter(|e| e.lane == Some(lane))
                .fold((0, 0), |(n, b), e| (n + 1, b + e.cost));
            if self.events.len() - legacy >= MAX_QUEUED / 2
                || !accepts(n, used, same, bytes, lane, cost)
                || self.volatile_bytes + cost > MAX_NEW
            {
                return Ok(());
            }
            self.volatile_bytes += cost;
        } else {
            if expires.is_some() {
                let (n, queued) = self
                    .events
                    .iter()
                    .filter(|e| e.peer.is_none() && e.expires.is_some())
                    .fold((0, 0), |(n, bytes), e| (n + 1, bytes + e.cost));
                if n >= 64 || queued + cost > MAX_PAYLOAD
                    || self.legacy_bytes + cost > MAX_OLD - MAX_PAYLOAD
                {
                    return Ok(());
                }
            }
            if matches!(event, RoomEvent::Statuses(_) | RoomEvent::Ping(_)) {
                self.events.retain(|e| std::mem::discriminant(&e.event) != std::mem::discriminant(&event));
            }
            let cap = if matches!(event, RoomEvent::Compat(_)) { MAX_QUEUED - 32 } else { MAX_QUEUED };
            if legacy >= cap || self.legacy_bytes + cost > MAX_OLD {
                // 兼容可靠包不能假接纳。让未推进的逐跳水位在恢复时补送。
                return match &event {
                    RoomEvent::Statuses(_) | RoomEvent::Ping(_) => Ok(()),
                    RoomEvent::Compat(p) if p.send_type <= 1 => Ok(()),
                    _ => Err(Fault::Network),
                };
            }
            self.legacy_bytes += cost;
        }
        self.events.push_back(Event { event, cost, peer, expires, lane: peer.map(|_| lane) });
        Ok(())
    }

    pub fn pop(&mut self) -> Option<RoomEvent> {
        if self.written.0 > 0 && self.since_written >= 8
            && self.events.front().is_some_and(|e| e.peer.is_some() || matches!(e.event, RoomEvent::Compat(_)))
        {
            self.since_written = 0;
            let (packets, bytes) = std::mem::take(&mut self.written);
            return Some(RoomEvent::Written { packets, bytes });
        }
        while !self.events.is_empty() {
            // 仅在当前身份屏障以内轮转。旧包、成员、授权本身始终按原顺序消费。
            let items = self.events.iter().map_while(|e| Some((e.peer?, e.lane?)));
            let i = self.rotation.choose(items).unwrap_or(0);
            let e = self.events.remove(i)?;
            if e.peer.is_some() {
                self.volatile_bytes -= e.cost;
            } else {
                self.legacy_bytes -= e.cost;
            }
            if e.expires.is_some_and(|until| Instant::now() >= until) {
                continue;
            }
            self.since_written = self.since_written.saturating_add(1);
            return Some(e.event);
        }
        if self.written.0 > 0 {
            self.since_written = 0;
            let (packets, bytes) = std::mem::take(&mut self.written);
            return Some(RoomEvent::Written { packets, bytes });
        }
        None
    }

    pub(super) fn recover_compatible(&mut self, session: &Session) -> Vec<Packet> {
        // 恢复已收到权威当前快照。先移除未交付的旧快照，再把仍属原映射的可靠包
        // 按原相对顺序挪到 Recovered + 新快照之后。它们的逐跳水位此前已经推进。
        let mut pending = Vec::new();
        let mut kept = VecDeque::new();
        for event in self.events.drain(..) {
            match event.event {
                RoomEvent::Compat(p) => {
                    if p.send_type >= 2 && session.compatible(&p, false) {
                        pending.push(p);
                    } else {
                        self.legacy_bytes -= event.cost;
                    }
                }
                RoomEvent::Members { .. } | RoomEvent::Recovered => {}
                _ => kept.push_back(event),
            }
        }
        self.events = kept;
        pending
    }

    pub(super) fn restore_compatible(&mut self, pending: Vec<Packet>) {
        // 已确认记录只搬位置，不重新申请名额。恢复本身占用的是预留的控制区。
        self.events.extend(pending.into_iter().map(|p| Event {
            cost: p.payload.len(),
            event: RoomEvent::Compat(p),
            peer: None,
            expires: None,
            lane: None,
        }));
    }

    pub fn disconnected(&mut self) {
        self.events.retain(|e| {
            if matches!(&e.event, RoomEvent::Compat(p) if p.send_type <= 1) {
                self.legacy_bytes -= e.cost;
                return false;
            }
            e.peer.is_none()
                && !matches!(
                    e.event,
                    RoomEvent::Grant { grant: Some(_), .. } | RoomEvent::Statuses(_) | RoomEvent::Ping(_)
                )
        });
        self.volatile_bytes = 0;
        self.events.push_back(Event { event: RoomEvent::Disconnected, peer: None, cost: 0, expires: None, lane: None });
    }

    pub fn fail(&mut self, reason: String) {
        self.events.clear();
        self.legacy_bytes = 0;
        self.volatile_bytes = 0;
        self.events.push_back(Event { event: RoomEvent::Failed(reason), cost: 0, peer: None, expires: None, lane: None });
    }
}

pub(super) struct Outbound {
    pub message: Message,
    pub metered: bool,
    gate: Option<Gate>,
    recorded: Option<Recorded>,
}

enum Recorded {
    Bind(u64, u64),
    Compatible { from: u64, epoch: u64, to: u64, projected: u64 },
}

#[derive(Default)]
struct Gate {
    peer: u64,
    connection: u64,
    expires: Option<Instant>,
    proof: Option<WriteProof>,
    grant: Option<Grant>,
}

impl Outbound {
    pub fn control(message: Message) -> Self {
        Self { message, metered: false, gate: None, recorded: None }
    }

    pub fn live(&self, state: &State, policy: Policy, started: bool) -> bool {
        let session = &state.session;
        if !state.connected {
            return false;
        }
        if let Message::Online(Frame::Lease { revision, nonce, smart, targets }) = &self.message {
            return *revision == policy.revision && *smart == (policy.smart && session.direct)
                && (!*smart || (*targets == state.targets() && state.requests.iter().any(|request| {
                    request.nonce == *nonce && request.deadline(netburrow_protocol::online::LEASE).is_some()
                })));
        }
        let Some(gate) = &self.gate else { return true };
        if gate.grant.is_none() && !state.current_game() {
            return false;
        }
        if ((!started || gate.grant.is_some()) && gate.expires.is_some_and(|expiry| expiry <= Instant::now()))
            || session.member(gate.peer).is_none_or(|m| !m.online || m.connection != gate.connection)
        {
            return false;
        }
        match &self.message {
            Message::Online(Frame::Data(bytes)) => {
                Pair::decode(bytes).is_ok_and(|f| session.valid(f.from(), f.to(), true))
                    // 同一编号可能在重发起写后已从另一方向得到 ACK。此时写完副本；
                    // 仅身份/路径硬撤销才值得放弃已经写到一半的连接。
                    && gate.proof.as_ref().is_some_and(|p| if started { p.authorized() } else { p.live() })
            }
            Message::Online(Frame::Ready { from, to }) => session.valid(from, to, true),
            Message::Online(Frame::Signal { from, to, series, .. }) => {
                session.me().endpoint() == *from
                    && session.member(to.id).is_some_and(|m| m.endpoint() == *to)
                    && state.series.get(&to.id) == Some(series)
                    && gate.grant.as_ref().is_some_and(|g| g.negotiable()
                        && state.grants.get(&to.id).is_some_and(|current| current.authority.same(&g.authority)))
                    && session.signal_valid(&state.grants, policy, to.id, from.revision, to.revision)
            }
            Message::Data(p) => session.compatible(p, true),
            _ => false,
        }
    }

    pub fn committing(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        Some(self.gate.as_ref()?.grant.as_ref()?.authority.sending())
    }

    pub fn written(&self) {
        if let Some(g) = &self.gate && let Some(proof) = &g.proof {
            proof.written();
        }
    }

    pub fn retired(&self, state: &State) -> bool {
        let Message::SessionFrame { sequence, .. } = &self.message else { return false };
        if *sequence <= state.retired_through {
            return true;
        }
        match self.recorded {
            Some(Recorded::Bind(0, 0)) => false,
            Some(Recorded::Bind(steam, epoch)) => state.game != Some((steam, epoch)),
            Some(Recorded::Compatible { from, epoch, to, projected }) => {
                !state.current_game() || state.game != Some((from, epoch))
                    || !state.session.roster.members.iter().any(|m| {
                        !m.secure && m.peer.steam_id == to && m.peer.epoch == projected
                    })
            }
            None => false,
        }
    }

    fn durable(sequence: u64, body: Vec<u8>, inner: Message) -> Self {
        let metered = matches!(inner, Message::Data(_));
        let recorded = match inner {
            Message::Bind { steam_id, epoch } => Some(Recorded::Bind(steam_id, epoch)),
            Message::Data(p) => Some(Recorded::Compatible {
                from: p.from, epoch: p.source_epoch, to: p.to, projected: p.target_epoch,
            }),
            _ => None,
        };
        Self { message: Message::SessionFrame { sequence, body }, metered, gate: None, recorded }
    }

    pub fn replay(sequence: u64, body: Vec<u8>) -> Result<Self> {
        let message = netburrow_protocol::decode_session_body(&body).map_err(|_| Fault::Protocol)?;
        Ok(Self::durable(sequence, body, message))
    }
}

struct Temporary {
    message: Message,
    gate: Gate,
    cost: usize,
    lane: Lane,
}

#[derive(Default)]
pub(super) struct Outbox {
    reliable: VecDeque<(Message, usize)>,
    stable_bytes: usize,
    temporary: VecDeque<Temporary>,
    status: Option<Message>,
    ack: Option<u64>,
    next: u64,
    rotation: Rotation,
    yielded_ack: bool,
}

fn ttl(lane: Lane) -> Duration {
    match lane {
        Lane::Control => Duration::from_secs(4),
        Lane::Reliable => Duration::from_secs(2),
        Lane::Realtime => Duration::from_millis(250),
    }
}

impl Session {
    pub fn compatible(&self, p: &Packet, outgoing: bool) -> bool {
        let (own, epoch, remote, projected) = if outgoing {
            (p.from, p.source_epoch, p.to, p.target_epoch)
        } else {
            (p.to, p.target_epoch, p.from, p.source_epoch)
        };
        let me = &self.me().peer;
        own != 0
            && remote != 0
            && own == me.steam_id
            && epoch == me.epoch
            && p.send_type <= 3
            && p.delivery.is_none()
            && self
                .roster
                .members
                .iter()
                .any(|m| !m.secure && m.peer.steam_id == remote && m.peer.epoch == projected)
    }

    pub fn signal_valid(
        &self,
        grants: &HashMap<u64, Grant>,
        policy: Policy,
        peer: u64,
        local: u64,
        remote: u64,
    ) -> bool {
        self.direct
            && policy.smart
            && policy.revision == local
            && self.me().smart
            && self.me().revision == local
            && self.member(peer).is_some_and(|m| m.secure && m.online && m.smart && m.revision == remote)
            && grants.get(&peer).is_some_and(|g| g.local == local && g.remote == remote && g.negotiable())
    }
}

impl Outbox {
    pub(super) fn invalidate_game(&mut self) {
        self.temporary.retain(|e| matches!(e.message, Message::Online(Frame::Signal { .. })));
        self.reliable.clear();
        self.stable_bytes = 0;
        self.status = None;
    }

    pub fn retire(&mut self, peer: u64, path: bool) {
        self.temporary.retain(|e| {
            e.gate.peer != peer || (!path && !matches!(e.message, Message::Online(Frame::Signal { .. })))
        });
    }

    pub fn disconnected(&mut self) {
        self.temporary.clear();
        self.ack = None;
        self.status = None;
    }

    pub fn ack(&mut self, sequence: u64) {
        self.ack = Some(self.ack.unwrap_or_default().max(sequence));
    }

    pub fn push(
        &mut self,
        session: &Session,
        policy: Policy,
        grants: &HashMap<u64, Grant>,
        series: &HashMap<u64, u64>,
        connected: bool,
        cmd: RoomCommand,
    ) -> bool {
        let mut gate = Gate::default();
        let (message, lane, peer) = match cmd {
            RoomCommand::Bind { steam_id, epoch } => {
                return self.stable(Message::Bind { steam_id, epoch });
            }
            RoomCommand::Compat(p) => {
                if !session.compatible(&p, true) {
                    return false;
                }
                if p.send_type >= 2 {
                    return self.stable(Message::Data(p));
                }
                let Some(remote) = session.roster.members.iter().find(|m| m.peer.steam_id == p.to) else {
                    return false;
                };
                (Message::Data(p), Lane::Realtime, remote.peer.client_id)
            }
            RoomCommand::Status(mut status) => {
                if !connected {
                    return false;
                }
                status.transport = 0;
                self.status = Some(Message::Status(status));
                return true;
            }
            RoomCommand::Ready { from, to } => {
                let target = to.client_id;
                (Message::Online(Frame::Ready { from, to }), Lane::Control, target)
            }
            RoomCommand::Data { peer, lane, bytes, proof } => {
                if !proof.live() || !Pair::decode(&bytes).is_ok_and(|f| {
                    f.lane() == lane && f.to().client_id == peer && session.valid(f.from(), f.to(), true)
                }) {
                    return false;
                }
                gate.proof = Some(proof);
                (Message::Online(Frame::Data(bytes)), lane, peer)
            }
            RoomCommand::Signal { peer, local, remote, bytes, grant } => {
                if !session.signal_valid(grants, policy, peer, local, remote)
                    || !grant.negotiable()
                    || !grants.get(&peer).is_some_and(|g| g.authority.same(&grant.authority))
                {
                    return false;
                }
                let Some(&series) = series.get(&peer) else { return false };
                gate.grant = Some(grant);
                let from = session.me().endpoint();
                let to = session.member(peer).expect("current permit").endpoint();
                (Message::Online(Frame::Signal { from, to, series, bytes }), Lane::Control, peer)
            }
            RoomCommand::RenewInvite => return false,
        };
        if !connected {
            return false;
        }
        let Some(target) = session.member(peer) else { return false };
        if !target.online {
            return false;
        }
        let Ok(bytes) = encode(&message) else { return false };
        let cost = bytes.len();
        let mut n = 0;
        let mut used = 0;
        let mut same = 0;
        let mut same_bytes = 0;
        let mut total = 0;
        let compatible = matches!(message, Message::Data(_));
        let mut count = 0;
        self.temporary.retain(|t| t.gate.expires.is_none_or(|until| until > Instant::now())
            && t.gate.proof.as_ref().is_none_or(WriteProof::live)
            && t.gate.grant.as_ref().is_none_or(Grant::negotiable));
        for item in &self.temporary {
            if matches!(item.message, Message::Data(_)) != compatible {
                continue;
            }
            count += 1;
            total += item.cost;
            if item.gate.peer == peer {
                n += 1;
                used += item.cost;
                if item.lane == lane {
                    same += 1;
                    same_bytes += item.cost;
                }
            }
        }
        if compatible {
            // 兼容端没有分块协议；一条完整的最大实时包可用自己的额度，不占逐对分块配额。
            if count >= 64 || total + cost > MAX_FRAME || self.stable_bytes + total + cost > MAX_OLD {
                return false;
            }
        } else if count >= 240
            || !accepts(n, used, same, same_bytes, lane, cost)
            || total + cost > MAX_NEW
        {
            return false;
        }
        gate.peer = peer;
        gate.connection = target.connection;
        gate.expires = Some(Instant::now() + ttl(lane));
        self.temporary.push_back(Temporary { message, lane, cost, gate });
        true
    }

    fn stable(&mut self, message: Message) -> bool {
        let Ok(bytes) = encode(&message) else { return false };
        let data = matches!(message, Message::Data(_));
        let cap = if data { MAX_QUEUED - 8 } else { MAX_QUEUED };
        let limit = if data { MAX_OLD - 4096 } else { MAX_OLD };
        if self.reliable.len() >= cap || self.stable_bytes + bytes.len() > limit {
            return false;
        }
        self.stable_bytes += bytes.len();
        if self.stable_bytes > MAX_OLD - MAX_FRAME {
            self.temporary.retain(|t| !matches!(t.message, Message::Data(_)));
        }
        self.reliable.push_back((message, bytes.len()));
        true
    }

    pub fn pop(
        &mut self,
        session: &Session,
        policy: Policy,
        grants: &HashMap<u64, Grant>,
        window: &mut Window,
    ) -> Result<Option<Outbound>> {
        if !self.yielded_ack && let Some(through) = self.ack.take() {
            self.yielded_ack = true;
            return Ok(Some(Outbound::control(Message::SessionAck(through))));
        }
        self.yielded_ack = false;
        if let Some(status) = self.status.take() {
            return Ok(Some(Outbound::control(status)));
        }
        let allow_stable = self.temporary.is_empty() || self.next % 3 == 0;
        self.next = self.next.wrapping_add(1);
        if allow_stable {
            while let Some((message, cost)) = self.reliable.front() {
                if matches!(message, Message::Data(p) if !session.compatible(p, true)) {
                    self.stable_bytes -= *cost;
                    self.reliable.pop_front();
                    continue;
                }
                // 不可撤的记录在真正出队时才占序号。窗口暂满等待 ACK，由其它队列继续前进。
                let body = encode(message).map_err(|_| Fault::Protocol)?;
                let sequence = match window.retain(body.clone()) {
                    Ok(n) => n,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => return Err(Fault::Protocol),
                };
                self.stable_bytes -= *cost;
                let (message, _) = self.reliable.pop_front().expect("front checked");
                return Ok(Some(Outbound::durable(sequence, body, message)));
            }
        }
        while !self.temporary.is_empty() {
            let index = self.rotation.choose(self.temporary.iter().map(|i| (i.gate.peer, i.lane)))
                .expect("nonempty");
            let item = self.temporary.remove(index).expect("selected frame");
            let peer = item.gate.peer;
            if item.gate.expires.is_some_and(|until| until <= Instant::now())
                || session.member(peer).is_none_or(|m| !m.online || m.connection != item.gate.connection)
                || item.gate.proof.as_ref().is_some_and(|p| !p.live())
                || item.gate.grant.as_ref().is_some_and(|g| !g.negotiable()
                    || grants.get(&peer).is_none_or(|current| !current.authority.same(&g.authority)))
            {
                continue;
            }
            let ok = match &item.message {
                Message::Online(Frame::Data(bytes)) => {
                    Pair::decode(bytes).is_ok_and(|f| session.valid(f.from(), f.to(), true))
                }
                Message::Online(Frame::Ready { from, to }) => session.valid(from, to, true),
                Message::Online(Frame::Signal { from, to, .. }) => {
                    session.signal_valid(grants, policy, peer, from.revision, to.revision)
                }
                Message::Data(p) => session.compatible(p, true),
                _ => false,
            };
            if ok {
                let metered = matches!(item.message, Message::Data(_) | Message::Online(Frame::Data(_)));
                return Ok(Some(Outbound { message: item.message, metered, gate: Some(item.gate), recorded: None }));
            }
        }
        if !allow_stable && !self.reliable.is_empty() {
            return self.pop(session, policy, grants, window);
        }
        if let Some(through) = self.ack.take() {
            return Ok(Some(Outbound::control(Message::SessionAck(through))));
        }
        Ok(None)
    }
}

pub(super) struct Signals {
    pub commands: Notify,
    pub events: Notify,
}

impl Default for Signals {
    fn default() -> Self {
        Self { commands: Notify::new(), events: Notify::new() }
    }
}
