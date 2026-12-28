//! 原版局域网房：每个人都是独立的介绍入口，成员间只交换自己的绑定和 WebRTC 信令。
//! 介绍不等于接纳。确认后不再依赖介绍人，任何玩家均不能为另一对代转游戏流量。
mod wire;

use crate::{
    mesh::{Authority, Awake, Grant, RoomCommand, RoomEvent, RoomMember},
    Interface, LocalInvitation, Room, StartRequest,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use netburrow_protocol::{random_epoch, random_group, random_token, MemberStatus, Peer, PeerStatus};
use quinn::{Connection, Endpoint};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{interval, timeout, MissedTickBehavior},
};
use wire::{Control, Fault, Hello, Keys, Link, Status};

const INTRO_LIFETIME: Duration = Duration::from_secs(30 * 60);
const HEARTBEAT: Duration = Duration::from_secs(2);
const LIVE: Duration = Duration::from_secs(8);
const HANDSHAKE: Duration = Duration::from_secs(5);
const PENDING: Duration = Duration::from_secs(18);
const RETAIN: Duration = Duration::from_secs(120);
const MAX_SIGNAL: usize = 64 * 1024;
const MAX_OTHERS: usize = 3;
const SETTLE: Duration = Duration::from_millis(500);
type Challenge = [u8; 16];
type SessionId = [Challenge; 2];

// 换票与确认在这把锁上定序。UI 已成功提交换票后，旧申请即使先从另一条队列
// 取出也不再可提交。锁内没有异步网络等待。
type Issuance = Arc<Mutex<u64>>;

type Command = (Instant, RoomCommand, Option<Grant>);

pub(crate) struct RoomLink {
    commands: mpsc::Sender<Command>,
    delivered: BTreeMap<u64, Grant>,
    events: mpsc::Receiver<RoomEvent>,
    halt: watch::Sender<bool>,
    worker: Option<JoinHandle<()>>,
    issuance: Issuance,
}

impl RoomLink {
    pub(crate) fn send(&self, cmd: RoomCommand) -> bool {
        if matches!(&cmd, RoomCommand::Data { .. } | RoomCommand::Compat(_)) {
            return false;
        }
        if matches!(cmd, RoomCommand::RenewInvite) {
            let mut generation = self.issuance.lock().unwrap_or_else(|p| p.into_inner());
            if self.commands.try_send((Instant::now(), cmd, None)).is_err() {
                return false;
            }
            *generation += 1;
            return true;
        }
        // 即使房间成员号和双方游戏号都相同，长分区后也可能是一份新会话。
        // 只沿主循环已经收到的许可发送 Ready，不由后台用新许可修补旧命令。
        let guard = if let RoomCommand::Ready { to, .. } = &cmd {
            let Some(grant) = self.delivered.get(&to.client_id).filter(|g| g.negotiable()) else {
                return false;
            };
            Some(grant.clone())
        } else {
            None
        };
        self.commands.try_send((Instant::now(), cmd, guard)).is_ok()
    }

    pub(crate) async fn recv(&mut self) -> Option<RoomEvent> {
        loop {
            let event = self.events.recv().await?;
            match &event {
                RoomEvent::Grant { peer, grant: Some(g) } => {
                    if !g.negotiable() {
                        continue;
                    }
                    self.delivered.insert(*peer, g.clone());
                }
                RoomEvent::Grant { peer, grant: None } => {
                    self.delivered.remove(peer);
                }
                RoomEvent::Ready { from, .. }
                    if !self.delivered.get(&from.client_id).is_some_and(Grant::negotiable) =>
                {
                    continue
                }
                RoomEvent::Signal { peer, .. }
                    if !self.delivered.get(peer).is_some_and(Grant::negotiable) =>
                {
                    continue
                }
                _ => {}
            }
            return Some(event);
        }
    }

    pub(crate) async fn shutdown(&mut self) {
        self.events.close();
        self.halt.send_replace(true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}
impl Drop for RoomLink {
    fn drop(&mut self) {
        self.halt.send_replace(true);
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    id: u64,
    endpoint: SocketAddr,
    certificate: Vec<u8>,
}

fn now_secs() -> wire::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| Fault::Expired)
}

fn issue(room: [u8; 16], me: &Identity) -> wire::Result<LocalInvitation> {
    Ok(LocalInvitation {
        member: me.id,
        room,
        endpoint: me.endpoint,
        certificate: me.certificate.clone(),
        ticket: random_group().map_err(|_| Fault::Confidential)?,
        expires: now_secs()?.saturating_add(INTRO_LIFETIME.as_secs()),
    })
}

pub(crate) async fn connect(
    request: &StartRequest,
    mut stop: watch::Receiver<bool>,
) -> Result<RoomLink, String> {
    let Room::Local { interface, invite } = &request.room else {
        return Err(Fault::Invalid.hint());
    };
    if *stop.borrow() || !interface.present() {
        return Err(Fault::Unreachable.hint());
    }
    if !crate::direct::local_eligible(interface) {
        return Err(crate::text!(
            "本地房需使用具有局域网路由的私有、共享或链路本地 IPv4 地址，或唯一本地 IPv6 地址。",
            "Local rooms require a local route and a private, shared or link-local IPv4 address, or a unique-local IPv6 address."
        ).into());
    }
    if let Some(invite) = invite {
        invite.validate()?;
        if !interface.permits_local(invite.endpoint) {
            return Err(crate::text!(
                "所选网卡没有通往邀请入口的局域网路由。请核对物理或虚拟网卡。",
                "No local route to the invitation endpoint on this adapter. Check the selected physical or virtual adapter."
            ).into());
        }
    }

    let (events, rx) = mpsc::channel(96);
    let (commands, cmd) = mpsc::channel(32);
    let (halt, mut halted) = watch::channel(false);
    let (start, mut started) = oneshot::channel();
    let mut room = State::open(
        interface.clone(),
        invite.as_ref(),
        request.settings.display_name.trim().to_owned(),
        stop.clone(),
        start,
        events.clone(),
    )
    .map_err(Fault::hint)?;
    let issuance = room.issuance.clone();
    let mut stopping = stop.clone();
    let invitation = invite.clone();
    let worker = tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            _ = halted.changed() => Ok(()),
            _ = stopping.changed() => Ok(()),
            result = room.run(cmd, invitation) => result,
        };
        if let Err(fault) = result {
            if let Some(start) = room.start.take() {
                let _ = start.send(Err(fault));
            } else {
                let _ = events.try_send(RoomEvent::Failed(fault.hint()));
            }
        }
        if let Some(ep) = room.endpoint.take() {
            ep.close(wire::LEAVE, b"");
            room.jobs.shutdown().await;
            let _ = timeout(Duration::from_millis(200), ep.wait_idle()).await;
        } else {
            room.jobs.shutdown().await;
        }
    });
    let mut link = RoomLink {
        commands,
        events: rx,
        halt,
        worker: Some(worker),
        issuance,
        delivered: BTreeMap::new(),
    };
    let outcome = tokio::select! {
        biased;
        _ = stop.changed() => Err(Fault::Unreachable),
        result = timeout(PENDING, &mut started) => result.ok().and_then(Result::ok).unwrap_or(Err(Fault::Unreachable)),
    };
    match outcome {
        Ok(()) => Ok(link),
        Err(e) => {
            link.shutdown().await;
            Err(e.hint())
        }
    }
}

// mTLS 只证明临时密钥归属。双方在同一条流上回显对方的新挑战、确认同一
// 投递会话；持票加入者还必须收到邀请端在最终验票后发送的明确准入。
#[derive(Clone, Copy)]
enum Phase {
    Hail,
    Confirm(SessionId),
    WaitAdmission(SessionId),
    Authorized(SessionId),
}

struct Outgoing {
    control: Control,
    guard: Option<Grant>,
}

struct Active {
    challenge: Challenge,
    phase: Phase,
    connection: Connection,
    authority: Authority,
    serial: u64,
    outgoing: mpsc::Sender<Outgoing>,
    started: Instant,
    last_state: Instant,
    synced: bool,
}

impl Active {
    fn enqueue(&self, control: Control, guard: Option<Grant>) -> bool {
        if self.outgoing.try_send(Outgoing { control, guard }).is_ok() {
            true
        } else {
            self.authority.close();
            self.connection.close(0u32.into(), b"");
            false
        }
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        // 断开相互认证的信令关系时先封住现有 UDP 出口，独立于事件队列。
        self.authority.close();
    }
}

#[derive(Clone, Copy)]
enum Introduction {
    // 本人持票到达；换票时尚未完成的互证也必须撤销。
    Ticket {
        expires: u64,
        claim: Challenge,
        generation: u64,
    },
    Inviter {
        expires: u64,
        claim: Challenge,
    },
    // 仅由已认证的在线成员转述，没有自己的票据和授权。
    Clue,
    Confirmed,
    // 分区超过投递记录期限，只保留互认证书作为重联线索；不占在线席位。
    Dormant,
}

impl Introduction {
    fn claim(self) -> Option<Challenge> {
        match self {
            Self::Ticket { claim, .. } | Self::Inviter { claim, .. } => Some(claim),
            _ => None,
        }
    }
}

struct Contact {
    session: Option<SessionId>,
    claimed: Peer,
    claim_since: Instant,
    identity: Identity,
    source: Introduction,
    touched: Instant,
    last_wall: SystemTime,
    missing_since: Instant,
    online: Option<Active>,
    dialing: bool,
    next_try: Instant,
    failures: u8,
    waiting_route: bool,
    prompts: u8,
    last_hint: Option<Instant>,
    binding: Peer,
    retired_games: Vec<(u64, u64)>,
    conflict: bool,
    status: Option<Status>,
    warned: bool,
}

impl Contact {
    fn new(identity: Identity, source: Introduction) -> Self {
        let now = Instant::now();
        let binding = Peer {
            client_id: identity.id,
            steam_id: 0,
            epoch: 0,
        };
        Self {
            session: None,
            claimed: binding.clone(),
            claim_since: now,
            identity,
            source,
            touched: now,
            last_wall: SystemTime::now(),
            missing_since: now,
            online: None,
            dialing: false,
            next_try: now,
            failures: 0,
            waiting_route: false,
            prompts: 0,
            last_hint: None,
            binding,
            retired_games: Vec::new(),
            conflict: false,
            status: None,
            warned: false,
        }
    }

    fn retired(&self, now: Instant) -> bool {
        let age = now.saturating_duration_since(self.touched);
        match self.source {
            Introduction::Confirmed => {
                self.online.as_ref().is_none_or(|a| !a.synced)
                    && (age >= RETAIN || !self.last_wall.elapsed().is_ok_and(|elapsed| elapsed < RETAIN))
            }
            Introduction::Clue => self.online.is_none() && age >= PENDING,
            Introduction::Dormant => false,
            Introduction::Inviter { expires, .. } | Introduction::Ticket { expires, .. } => {
                age >= PENDING || !now_secs().is_ok_and(|t| t < expires)
            }
        }
    }

    fn occupies_slot(&self) -> bool {
        !matches!(self.source, Introduction::Dormant) || self.online.is_some()
    }

    fn established(&self) -> bool {
        self.online.as_ref().is_some_and(|a| {
            a.synced && a.last_state.elapsed() < LIVE && a.connection.close_reason().is_none()
        })
    }
}

enum Outcome {
    Accepted(Link, Hello),
    Dialed(Identity, wire::Result<Link>),
    Lost(u64, u64, bool),
    Done,
}

struct Update {
    sender: u64,
    serial: u64,
    message: Control,
}

struct State {
    awake: Awake,
    listener: Authority,
    check_network: Instant,
    retries: u8,
    stop: watch::Receiver<bool>,
    issuance: Issuance,
    issue_generation: u64,
    endpoint: Option<Endpoint>,
    keys: Arc<Keys>,
    interface: Interface,
    room: [u8; 16],
    me: Identity,
    own: Peer,
    status: Status,
    invitation: LocalInvitation,
    issued: Instant,
    peers: BTreeMap<u64, Contact>,
    retired: VecDeque<u64>,
    jobs: JoinSet<Outcome>,
    events: mpsc::Sender<RoomEvent>,
    updates: mpsc::Sender<Update>,
    incoming: mpsc::Receiver<Update>,
    start: Option<oneshot::Sender<wire::Result<()>>>,
    serial: u64,
    heartbeat: Instant,
    changed: bool,
}

impl State {
    fn open(
        interface: Interface,
        invite: Option<&LocalInvitation>,
        name: String,
        stop: watch::Receiver<bool>,
        start: oneshot::Sender<wire::Result<()>>,
        events: mpsc::Sender<RoomEvent>,
    ) -> wire::Result<Self> {
        let keys = Arc::new(Keys::new()?);
        let awake = Awake::now();
        if !awake.valid() {
            return Err(Fault::Unreachable);
        }
        let bound = interface.bind_udp(0).map_err(|_| Fault::Unreachable)?;
        let listener = Authority::default();
        let endpoint = keys.endpoint(interface.clone(), bound, stop.clone(), awake, listener.clone())?;
        let id = random_epoch().map_err(|_| Fault::Confidential)?;
        if id == 0 || invite.is_some_and(|i| i.member == id) {
            return Err(Fault::Identity);
        }
        let me = Identity {
            id,
            endpoint: endpoint.local_addr().map_err(|_| Fault::Unreachable)?,
            certificate: keys.public(),
        };
        let room = match invite {
            Some(i) => i.room,
            None => random_token().map_err(|_| Fault::Confidential)?,
        };
        let invitation = issue(room, &me)?;
        let (updates, incoming) = mpsc::channel(24);
        Ok(Self {
            awake,
            listener,
            check_network: Instant::now(),
            retries: 0,
            stop,
            issuance: Issuance::default(),
            issue_generation: 0,
            endpoint: Some(endpoint),
            keys,
            interface,
            room,
            own: Peer {
                client_id: id,
                steam_id: 0,
                epoch: 0,
            },
            me,
            status: Status {
                name,
                phase: 1,
                sent: 0,
                received: 0,
            },
            invitation,
            issued: Instant::now(),
            peers: BTreeMap::new(),
            retired: VecDeque::new(),
            jobs: JoinSet::new(),
            events,
            updates,
            incoming,
            start: Some(start),
            serial: 0,
            heartbeat: Instant::now(),
            changed: true,
        })
    }

    async fn run(
        &mut self,
        mut commands: mpsc::Receiver<Command>,
        invitation: Option<LocalInvitation>,
    ) -> wire::Result<()> {
        if let Some(invite) = invitation {
            let inviter = Identity {
                id: invite.member,
                endpoint: invite.endpoint,
                certificate: invite.certificate.clone(),
            };
            let claim = random_token().map_err(|_| Fault::Confidential)?;
            timeout(
                HANDSHAKE,
                wire::introduce(
                    self.endpoint.as_ref().ok_or(Fault::Unreachable)?,
                    &self.keys,
                    &self.me,
                    &inviter,
                    &invite,
                    claim,
                ),
            )
            .await
            .map_err(|_| Fault::Unreachable)??;
            if !self.awake.valid() || now_secs()? >= invite.expires {
                return Err(Fault::Expired);
            }
            self.remember(
                inviter,
                Introduction::Inviter {
                    expires: invite.expires,
                    claim,
                },
            )?;
        } else {
            self.enter()?;
        }
        let mut clock = interval(Duration::from_millis(250));
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        enum Next {
            Command(Command),
            Update(Update),
            Task(Outcome),
            Connection(Option<quinn::Incoming>),
            Tick,
        }
        loop {
            let event = tokio::select! {
                cmd = commands.recv() => match cmd {
                    Some(cmd) => Next::Command(cmd),
                    None => return Ok(()),
                },
                Some(update) = self.incoming.recv() => Next::Update(update),
                Some(outcome) = self.jobs.join_next() => Next::Task(outcome.map_err(|_| Fault::Invalid)?),
                incoming = async { self.endpoint.as_ref().unwrap().accept().await },
                    if self.endpoint.is_some() => Next::Connection(incoming),
                _ = clock.tick() => Next::Tick,
            };
            let now = Instant::now();
            let lost = self.endpoint.is_some()
                && (!self.awake.valid()
                    || !self.listener.open()
                    || matches!(&event, Next::Connection(None))
                    || (matches!(
                        &event,
                        Next::Tick | Next::Command((_, RoomCommand::RenewInvite, _))
                    ) && !self.listener_current(now)));
            if lost {
                self.suspend().await?;
            }
            match event {
                // 本机游戏的绑定/撤绑在网卡断开时仍要原样提交给主循环。
                Next::Command((submitted, command, guard)) => self.command(submitted, command, guard)?,
                Next::Tick => {
                    if self.endpoint.is_none() && now >= self.check_network {
                        self.reopen(now)?;
                    }
                    self.tick()?;
                }
                _ if lost || self.endpoint.is_none() => {}
                Next::Update(update) => self.input(update)?,
                Next::Task(outcome) => self.complete(outcome)?,
                Next::Connection(Some(incoming)) => self.accept(incoming),
                Next::Connection(None) => {}
            }
            if self.changed {
                self.changed = false;
                self.advertise();
                if self.start.is_none() {
                    self.members()?;
                }
            }
        }
    }

    fn listener_current(&mut self, now: Instant) -> bool {
        if !self.interface.present() {
            return false;
        }
        if now < self.check_network {
            return true;
        }
        self.check_network = now + Duration::from_secs(1);
        self.interface.local_routes_present()
    }

    async fn suspend(&mut self) -> wire::Result<()> {
        if self.start.is_some() {
            // 入房还没有完成，不能把半份介绍带过休眠。
            return Err(Fault::Unreachable);
        }
        // 先封旧入口和已签发的全部许可，再回收旧 QUIC 任务。保留房间、绑定和
        // 本机 IPC，断网期间仍消费 Bind，原有保留期限不因重试而重新起算。
        self.listener.close();
        for v in self.peers.values() {
            if let Some(a) = &v.online {
                a.authority.close();
            }
        }
        self.push(RoomEvent::InvitationUnavailable(crate::text!(
            "本地网卡暂不可用，正在等待原接口和路由恢复。旧邀请已失效。",
            "Local adapter unavailable. Waiting for the original adapter and routes. The previous invitation is no longer valid."
        ).into()))?;
        if let Some(ep) = self.endpoint.take() {
            ep.close(0u32.into(), b"");
        }
        self.jobs.shutdown().await;
        while self.incoming.try_recv().is_ok() {}
        for id in self.peers.keys().copied().collect::<Vec<_>>() {
            self.disconnect(id)?;
            let Some(v) = self.peers.get_mut(&id) else {
                continue;
            };
            v.dialing = false;
            v.waiting_route |= matches!(v.source, Introduction::Confirmed);
            v.next_try = Instant::now();
            if !matches!(v.source, Introduction::Confirmed | Introduction::Dormant) {
                self.remove(id, false)?;
            } else if v.retired(Instant::now()) {
                self.dormant(id)?;
            }
        }
        self.check_network = Instant::now() + Duration::from_millis(250);
        self.retries = 0;
        self.changed = true;
        Ok(())
    }

    fn bind_original(&self, awake: Awake, gate: Authority) -> wire::Result<Endpoint> {
        // Windows 重新分配同一地址时要重认地址代次；与 RTC 共用同一份
        // 选择快照，绝不把休眠期间新增的网段并入本地授权。
        #[cfg(windows)]
        let eligible = self.interface.reclaim_local();
        #[cfg(target_os = "macos")]
        let eligible = self.interface.local_routes_present();
        if !awake.valid() || !eligible {
            return Err(Fault::Unreachable);
        }
        let socket = self
            .interface
            .bind_udp(self.me.endpoint.port())
            .map_err(|_| Fault::Unreachable)?;
        let ep = self
            .keys
            .endpoint(self.interface.clone(), socket, self.stop.clone(), awake, gate)?;
        if ep.local_addr().ok() != Some(self.me.endpoint) || !self.interface.present() || !awake.valid() {
            return Err(Fault::Unreachable);
        }
        Ok(ep)
    }

    fn reopen(&mut self, now: Instant) -> wire::Result<()> {
        let awake = Awake::now();
        let gate = Authority::default();
        let Ok(endpoint) = self.bind_original(awake, gate.clone()) else {
            gate.close();
            if self.retries == 4 {
                self.push(RoomEvent::InvitationUnavailable(crate::text!(
                    "原网卡、地址、路由或端口尚不可用。将继续等待；若网络已更换，请重新选择网卡并加入。",
                    "The original adapter, address, route or port is still unavailable. Retrying. If the network changed, select an adapter and rejoin."
                ).into()))?;
            }
            self.check_network = now + Duration::from_millis(500 << self.retries.min(3));
            self.retries = self.retries.saturating_add(1);
            return Ok(());
        };
        self.listener = gate;
        self.endpoint = Some(endpoint);
        self.awake = awake;
        self.check_network = now + Duration::from_secs(1);
        self.invitation = issue(self.room, &self.me)?;
        self.issued = now;
        self.push(RoomEvent::Invitation(self.invitation.clone()))?;
        self.heartbeat = now;
        self.changed = true;
        Ok(())
    }

    fn enter(&mut self) -> wire::Result<()> {
        if let Some(start) = self.start.take() {
            self.push(RoomEvent::Invitation(self.invitation.clone()))?;
            self.changed = true;
            start.send(Ok(())).map_err(|_| Fault::Unreachable)?;
        }
        Ok(())
    }

    fn push(&self, event: RoomEvent) -> wire::Result<()> {
        self.events.try_send(event).map_err(|_| Fault::Unreachable)
    }

    fn notice(&self, id: u64, detail: String) {
        if self.events.capacity() > 12 {
            let _ = self.events.try_send(RoomEvent::Notice {
                peer: Some(id),
                detail,
            });
        }
    }

    fn remember(&mut self, identity: Identity, source: Introduction) -> wire::Result<()> {
        let id = identity.id;
        if id == self.me.id
            || id == 0
            || identity.endpoint == self.me.endpoint
            || identity.certificate == self.me.certificate
            || self.retired.contains(&id)
            || !crate::direct::valid_endpoint(identity.endpoint)
            || !crate::direct::local_address(identity.endpoint.ip())
            || identity.endpoint.is_ipv4() != self.interface.ip.is_ipv4()
        {
            return Err(Fault::Identity);
        }
        if let Some(old) = self.peers.get_mut(&id) {
            if old.identity != identity || source.claim().is_some() {
                return Err(Fault::Identity);
            }
            if matches!(old.source, Introduction::Clue) {
                old.touched = Instant::now();
            } else if matches!(old.source, Introduction::Dormant) {
                // 只有一次新的在线介绍会触发一小轮互证，重复心跳不重置机会。
                if old.last_hint.is_none_or(|at| at.elapsed() > LIVE) {
                    old.prompts = 2;
                    old.next_try = Instant::now();
                }
                old.last_hint = Some(Instant::now());
            }
            return Ok(());
        }
        if self.full() || self.peers.len() >= 2 * MAX_OTHERS {
            return Err(
                if self
                    .peers
                    .values()
                    .any(|v| matches!(v.source, Introduction::Confirmed) && !v.established())
                {
                    Fault::Reserved
                } else {
                    Fault::Full
                },
            );
        }
        if self.peers.values().any(|v| {
            v.identity.endpoint == identity.endpoint || v.identity.certificate == identity.certificate
        }) {
            return Err(Fault::Identity);
        }
        wire::roots(&identity.certificate)?;
        self.peers.insert(id, Contact::new(identity, source));
        self.changed = true;
        Ok(())
    }

    fn full(&self) -> bool {
        self.peers.values().filter(|v| v.occupies_slot()).count() >= MAX_OTHERS
    }

    fn accept(&mut self, incoming: quinn::Incoming) {
        if self.jobs.len() >= 12 || !self.interface.permits_local(incoming.remote_address()) {
            incoming.ignore();
            return;
        }
        let expected = self
            .peers
            .values()
            .find(|v| v.identity.endpoint == incoming.remote_address())
            .map(|v| v.identity.clone());
        if expected.is_none() && self.start.is_some() {
            incoming.ignore();
            return;
        }
        let keys = self.keys.clone();
        self.jobs.spawn(async move {
            match timeout(HANDSHAKE, wire::accept(incoming, keys, expected)).await {
                Ok(Ok((link, hello))) => Outcome::Accepted(link, hello),
                _ => Outcome::Done,
            }
        });
    }

    fn reply(&mut self, mut link: Link, result: wire::Result<()>) {
        self.jobs.spawn(async move {
            if matches!(timeout(HANDSHAKE, link.reply(result)).await, Ok(Ok(()))) {
                link.finish().await;
            }
            Outcome::Done
        });
    }

    fn complete(&mut self, outcome: Outcome) -> wire::Result<()> {
        match outcome {
            Outcome::Accepted(
                link,
                Hello::Introduce {
                    room,
                    to,
                    guest,
                    ticket,
                    expires,
                    claim,
                },
            ) => {
                let issuance = self.issuance.clone();
                let generation = *issuance.lock().unwrap_or_else(|p| p.into_inner());
                let result = if self.start.is_some() || room != self.room || to != self.me.id {
                    Err(Fault::Identity)
                } else if generation != self.issue_generation
                    || self.issued.elapsed() >= INTRO_LIFETIME
                    || expires != self.invitation.expires
                    || now_secs()? >= expires
                    || ticket != self.invitation.ticket
                {
                    Err(Fault::Expired)
                } else {
                    self.remember(
                        guest,
                        Introduction::Ticket {
                            expires,
                            claim,
                            generation,
                        },
                    )
                };
                self.reply(link, result);
            }
            Outcome::Accepted(link, Hello::Knock { room, from, to }) => {
                // 大编号只能提醒小编号。不能由提醒创建成员、改变既有绑定、续期或接受数据。
                if room == self.room
                    && to == self.me.id
                    && from > self.me.id
                    && self.can_open(from, &link)
                    && let Some(v) = self.peers.get_mut(&from)
                    && matches!(v.source, Introduction::Confirmed | Introduction::Dormant)
                {
                    v.prompts = 2;
                    v.next_try = Instant::now();
                    self.reply(link, Ok(()));
                } else {
                    self.reply(link, Err(Fault::Identity));
                }
            }
            Outcome::Accepted(link, Hello::Pair { room, from, to }) => {
                // 小编号主动拨号，大编号只接受已知证书；旧任务完成时再查当前实例。
                if room != self.room || to != self.me.id || from >= self.me.id || !self.can_open(from, &link)
                {
                    self.reply(link, Err(Fault::Identity));
                } else {
                    self.activate(from, link, true)?;
                }
            }
            Outcome::Dialed(expected, result) => {
                let id = expected.id;
                let Some(v) = self.peers.get_mut(&id).filter(|v| v.identity == expected) else {
                    return Ok(());
                };
                v.dialing = false;
                match result {
                    Ok(link) if self.can_open(id, &link) => self.activate(id, link, false)?,
                    Err(fault) => {
                        if let Some(v) = self.peers.get_mut(&id) {
                            v.failures = v.failures.saturating_add(1);
                            v.next_try = Instant::now() + Duration::from_millis(350 << v.failures.min(4));
                            if fault == Fault::Identity && matches!(v.source, Introduction::Dormant) {
                                v.prompts = 0;
                            }
                            if matches!(v.source, Introduction::Inviter { .. }) && fault == Fault::Identity {
                                return Err(fault);
                            }
                            if v.failures == 1 {
                                self.notice(id, fault.hint());
                            }
                        }
                    }
                    _ => {}
                }
            }
            Outcome::Lost(id, serial, left) => {
                if self.active(id, serial) {
                    if left {
                        self.remove(id, true)?;
                    } else {
                        self.disconnect(id)?;
                    }
                }
            }
            Outcome::Done => {}
        }
        Ok(())
    }

    fn can_open(&self, id: u64, link: &Link) -> bool {
        self.peers.get(&id).is_some_and(|v| {
            v.online.is_none()
                && (v.occupies_slot() || !self.full())
                && link.connection.close_reason().is_none()
                && !v.retired(Instant::now())
                && self.interface.permits_local(v.identity.endpoint)
                && wire::verify_link(&link.connection, &v.identity).is_ok()
        })
    }

    fn activate(&mut self, id: u64, link: Link, reply: bool) -> wire::Result<()> {
        let (outgoing, rx) = mpsc::channel(12);
        let challenge = random_token().map_err(|_| Fault::Confidential)?;
        let v = self.peers.get_mut(&id).unwrap();
        let hail = Control::Hail {
            room: self.room,
            from: self.me.id,
            to: id,
            challenge,
            retained: v.session,
            claim: v.source.claim(),
        };
        outgoing
            .try_send(Outgoing {
                control: hail,
                guard: None,
            })
            .map_err(|_| Fault::Unreachable)?;
        let connection = link.connection.clone();
        self.serial += 1;
        let serial = self.serial;
        v.online = Some(Active {
            challenge,
            phase: Phase::Hail,
            connection,
            serial,
            outgoing,
            authority: Authority::default(),
            started: Instant::now(),
            last_state: Instant::now(),
            synced: false,
        });
        let updates = self.updates.clone();
        self.jobs
            .spawn(control_loop(id, serial, link, reply, rx, updates));
        Ok(())
    }

    fn active(&self, id: u64, serial: u64) -> bool {
        self.peers
            .get(&id)
            .and_then(|v| v.online.as_ref())
            .is_some_and(|a| a.serial == serial)
    }

    fn disconnect(&mut self, id: u64) -> wire::Result<()> {
        if let Some(v) = self.peers.get_mut(&id) {
            if let Some(a) = v.online.take() {
                let retained = matches!(v.source, Introduction::Confirmed);
                a.authority.close();
                a.connection.close(0u32.into(), b"");
                v.missing_since = Instant::now();
                v.next_try = Instant::now() + Duration::from_millis(500);
                self.changed = true;
                self.push(RoomEvent::Grant {
                    peer: id,
                    grant: None,
                })?;
                self.notice(
                    id,
                    if retained {
                        Fault::Reserved.hint()
                    } else {
                        Fault::Unreachable.hint()
                    },
                );
            }
        }
        Ok(())
    }

    fn remove(&mut self, id: u64, explicit: bool) -> wire::Result<()> {
        let Some(contact) = self.peers.remove(&id) else {
            return Ok(());
        };
        if let Introduction::Inviter { expires, .. } = contact.source {
            return Err(if now_secs()? >= expires {
                Fault::Expired
            } else {
                Fault::Unreachable
            });
        }
        if let Some(a) = contact.online {
            a.authority.close();
            a.connection.close(0u32.into(), b"");
        }
        self.push(RoomEvent::Grant {
            peer: id,
            grant: None,
        })?;
        if explicit || matches!(contact.source, Introduction::Confirmed) {
            // 主动离开后忽略其他成员尚未刷新的线索。历史快照有界；
            // 即使被淘汰，旧证书也不能代替新一轮双向挑战。
            if self.retired.len() == 256 {
                self.retired.pop_front();
            }
            self.retired.push_back(id);
        }
        self.changed = true;
        Ok(())
    }

    fn dormant(&mut self, id: u64) -> wire::Result<()> {
        // 后续恢复仍需 mTLS，本地不再声称持有原投递记录，也不占用活动席位。
        // 只缓存最近失联的三张证书；更早的也可经在房成员再次介绍。
        let dormant = self
            .peers
            .iter()
            .filter(|(_, v)| matches!(v.source, Introduction::Dormant));
        if dormant.clone().count() >= MAX_OTHERS
            && let Some((&old, _)) = dormant
                .filter(|(_, v)| !v.occupies_slot())
                .min_by_key(|(_, v)| v.touched)
        {
            self.peers.remove(&old);
        }
        let v = self.peers.get_mut(&id).unwrap();
        v.source = Introduction::Dormant;
        v.prompts = 0;
        v.last_hint = None;
        v.session = None;
        v.status = None;
        v.conflict = false;
        v.binding = Peer {
            client_id: id,
            steam_id: 0,
            epoch: 0,
        };
        v.claimed = v.binding.clone();
        v.next_try = Instant::now();
        self.changed = true;
        self.push(RoomEvent::Grant {
            peer: id,
            grant: None,
        })
    }

    fn tick(&mut self) -> wire::Result<()> {
        let now = Instant::now();
        let room = self.room;
        let own = self.me.id;
        for id in self.peers.keys().copied().collect::<Vec<_>>() {
            let Some(v) = self.peers.get(&id) else { continue };
            if v.retired(now) {
                if matches!(v.source, Introduction::Confirmed) {
                    self.disconnect(id)?;
                    self.dormant(id)?;
                } else {
                    self.remove(id, false)?;
                }
                continue;
            }
            let Some(ep) = &self.endpoint else { continue };
            let reachable = self.interface.permits_local(v.identity.endpoint);
            if !reachable && matches!(v.source, Introduction::Confirmed) {
                self.peers.get_mut(&id).unwrap().waiting_route = true;
                self.disconnect(id)?;
                continue;
            }
            if let Some(a) = &v.online {
                if now.saturating_duration_since(a.last_state) >= LIVE || !reachable {
                    self.disconnect(id)?;
                }
                continue;
            }
            let dormant = matches!(v.source, Introduction::Dormant);
            if dormant && (self.full() || !reachable) {
                continue;
            }
            let v = self.peers.get_mut(&id).unwrap();
            if v.waiting_route && reachable {
                v.waiting_route = false;
                v.prompts = 2;
                v.next_try = now;
            }
            // 缓存证书并不意味着永久探测权。过期席位静默等待一次真实的路由恢复、
            // 经确认的在房同伴重新介绍，或对方使用原证书主动发来的新互证请求。
            if dormant && v.prompts == 0 {
                continue;
            }
            if !v.warned && (!reachable || now.saturating_duration_since(v.missing_since) >= HANDSHAKE) {
                v.warned = true;
                self.notice(id, Fault::Unreachable.hint());
            }
            let v = self.peers.get_mut(&id).unwrap();
            if !reachable || v.dialing || v.next_try > now {
                continue;
            }
            if own > id {
                if v.prompts != 0 {
                    v.prompts -= 1;
                    v.next_try = now + LIVE;
                    let (ep, keys, peer) = (ep.clone(), self.keys.clone(), v.identity.clone());
                    self.jobs.spawn(async move {
                        let _ = timeout(HANDSHAKE, wire::knock(&ep, &keys, own, &peer, room)).await;
                        Outcome::Done
                    });
                }
            } else {
                v.prompts = v.prompts.saturating_sub(1);
                v.dialing = true;
                let (ep, keys, peer) = (ep.clone(), self.keys.clone(), v.identity.clone());
                self.jobs.spawn(async move {
                    let result = timeout(HANDSHAKE, wire::pair(&ep, &keys, own, &peer, room))
                        .await
                        .unwrap_or(Err(Fault::Unreachable));
                    Outcome::Dialed(peer, result)
                });
            }
        }
        self.reconcile()?;
        if now.saturating_duration_since(self.heartbeat) >= HEARTBEAT {
            self.heartbeat = now;
            self.advertise();
            if self.start.is_none() {
                self.statuses();
            }
        }
        Ok(())
    }

    fn members(&self) -> wire::Result<()> {
        self.members_except(None)
    }

    fn members_except(&self, exclude: Option<u64>) -> wire::Result<()> {
        let mut peers = vec![RoomMember {
            peer: self.own.clone(),
            connection: 0,
            compatible: false,
            online: true,
            smart: true,
        }];
        for v in self.peers.values() {
            if exclude == Some(v.identity.id)
                || !matches!(v.source, Introduction::Confirmed | Introduction::Clue)
            {
                continue;
            }
            peers.push(RoomMember {
                peer: v.binding.clone(),
                connection: v.online.as_ref().map_or(0, |a| a.serial),
                compatible: false,
                online: v.established() && !v.conflict,
                smart: true,
            });
        }
        self.push(RoomEvent::Members {
            own: self.me.id,
            peers,
        })
    }

    fn statuses(&self) {
        if self.events.capacity() < 12 {
            return;
        }
        let convert = |peer: &Peer, s: &Status, age_ms: u32| PeerStatus {
            client_id: peer.client_id,
            game_epoch: peer.epoch,
            age_ms,
            status: MemberStatus {
                name: s.name.clone(),
                phase: s.phase,
                sent: s.sent,
                received: s.received,
                transport: 0,
                ping_ms: None,
            },
        };
        let mut list = vec![convert(&self.own, &self.status, 0)];
        for v in self.peers.values() {
            if !v.established() {
                continue;
            }
            if let (Some(a), Some(status)) = (&v.online, &v.status) {
                list.push(convert(
                    &v.binding,
                    status,
                    a.last_state.elapsed().as_millis().min(u32::MAX as u128) as u32,
                ));
            }
        }
        let _ = self.events.try_send(RoomEvent::Statuses(list));
    }

    fn advertise(&self) {
        self.advertise_to(None);
    }

    fn advertise_to(&self, recipient: Option<u64>) {
        for (&id, v) in &self.peers {
            if recipient.is_some_and(|only| id != only) {
                continue;
            }
            // 持票者须先送到自己的 State，邀请端才能最终验票并授予准入。
            if matches!(v.source, Introduction::Ticket { .. }) {
                continue;
            }
            let Some(a) = &v.online else { continue };
            if let Phase::Authorized(session) | Phase::WaitAdmission(session) = a.phase {
                let clues = if a.synced && !v.conflict && self.start.is_none() {
                    self.peers
                        .values()
                        .filter(|p| p.established() && !p.conflict && p.identity.id != id)
                        .map(|p| p.identity.clone())
                        .collect()
                } else {
                    Vec::new()
                };
                a.enqueue(
                    Control::State {
                        session,
                        steam_id: self.own.steam_id,
                        epoch: self.own.epoch,
                        status: self.status.clone(),
                        clues,
                    },
                    None,
                );
            }
        }
    }

    fn send_control(&self, submitted: Instant, id: u64, message: Control, grant: Option<Grant>) {
        if let Some(v) = self.peers.get(&id).filter(|p| p.established() && !p.conflict)
            && let Some(a) = &v.online
        {
            // 短断后即使是同一对成员，旧 QUIC 会话排队的协商副本也不能交接。
            if submitted < a.started
                || submitted.elapsed() > HEARTBEAT
                || grant
                    .as_ref()
                    .is_some_and(|g| !g.negotiable() || !g.authority.same(&a.authority))
            {
                return;
            }
            a.enqueue(message, grant);
        }
    }

    fn reconcile(&mut self) -> wire::Result<()> {
        // 只看互证的本人声明，不采纳第三方声称的 Steam 身份。
        // 既有绑定优先。若没有既有绑定，近同时出现的冲突声明一起暂停，
        // 不按遍历先后挑一个；冲突消失后再开放当前声明。
        let mut counts = BTreeMap::<u64, usize>::new();
        for v in self.peers.values() {
            if v.claimed.steam_id != 0 {
                *counts.entry(v.claimed.steam_id).or_default() += 1;
            }
        }
        let mut conflicts = Vec::new();
        for (&id, v) in &mut self.peers {
            let claim = &v.claimed;
            let installed = v.binding == *claim;
            let conflict = claim.steam_id != 0
                && (claim.steam_id == self.own.steam_id
                    || v.retired_games.contains(&(claim.steam_id, claim.epoch))
                    || (!installed && counts[&claim.steam_id] > 1));
            if !installed && !conflict && v.established() && v.claim_since.elapsed() >= SETTLE {
                v.binding = claim.clone();
                self.changed = true;
            }
            if conflict != v.conflict {
                if conflict {
                    if let Some(a) = &mut v.online {
                        std::mem::take(&mut a.authority).close();
                    }
                    conflicts.push(id);
                }
                self.changed = true;
                v.conflict = conflict;
            }
        }
        for id in conflicts {
            self.push(RoomEvent::Grant {
                peer: id,
                grant: None,
            })?;
            self.notice(id, Fault::Identity.hint());
        }
        Ok(())
    }

    fn command(
        &mut self,
        submitted: Instant,
        command: RoomCommand,
        guard: Option<Grant>,
    ) -> wire::Result<()> {
        match command {
            RoomCommand::Bind { steam_id, epoch } => {
                if (steam_id == 0) != (epoch == 0) {
                    return Err(Fault::Invalid);
                }
                // 幂等撤绑也要返回确切的成员快照，不能让 IPC 等待不存在的状态变化。
                if (self.own.steam_id, self.own.epoch) == (steam_id, epoch) {
                    return self.members();
                }
                self.own = Peer {
                    client_id: self.me.id,
                    steam_id,
                    epoch,
                };
                self.changed = true;
                self.reconcile()?;
            }
            RoomCommand::Status(s) => {
                self.status = Status {
                    name: s.name,
                    phase: s.phase,
                    sent: s.sent,
                    received: s.received,
                };
            }
            RoomCommand::Ready { from, to }
                if guard.is_some()
                    && from == self.own
                    && from.steam_id != 0
                    && to.steam_id != 0
                    && self.peers.get(&to.client_id).is_some_and(|p| p.binding == to) =>
            {
                self.send_control(
                    submitted,
                    to.client_id,
                    Control::Ready {
                        steam_id: from.steam_id,
                        epoch: from.epoch,
                        target: to.steam_id,
                        target_epoch: to.epoch,
                    },
                    guard,
                );
            }
            RoomCommand::Signal {
                peer,
                local: 1,
                remote: 1,
                bytes,
                grant,
            } if bytes.len() <= MAX_SIGNAL => {
                self.send_control(
                    submitted,
                    peer,
                    Control::Signal(STANDARD.encode(bytes)),
                    Some(grant),
                );
            }
            RoomCommand::RenewInvite => {
                if self.endpoint.is_none() {
                    self.issue_generation += 1;
                    return Ok(());
                }
                let invitation = issue(self.room, &self.me)?;
                let pending = self
                    .peers
                    .iter()
                    .filter(|(_, v)| matches!(v.source, Introduction::Ticket { .. }))
                    .map(|(&id, _)| id)
                    .collect::<Vec<_>>();
                for id in pending {
                    self.remove(id, false)?;
                }
                self.issued = Instant::now();
                self.issue_generation += 1;
                self.invitation = invitation;
                self.push(RoomEvent::Invitation(self.invitation.clone()))?;
            }
            _ => {}
        }
        Ok(())
    }

    fn input(&mut self, update: Update) -> wire::Result<()> {
        let id = update.sender;
        if !self.active(id, update.serial) {
            return Ok(());
        }
        let current = &self.peers[&id];
        if let Some(reason) = current.online.as_ref().and_then(|a| a.connection.close_reason()) {
            return if matches!(reason, quinn::ConnectionError::ApplicationClosed(reason) if reason.error_code == wire::LEAVE)
            {
                self.remove(id, true)
            } else {
                self.disconnect(id)
            };
        }
        if current.retired(Instant::now())
            || current
                .online
                .as_ref()
                .is_none_or(|a| a.last_state.elapsed() >= LIVE)
            || (matches!(current.source, Introduction::Ticket { .. })
                && self.issued.elapsed() >= INTRO_LIFETIME)
            || !self.interface.permits_local(current.identity.endpoint)
        {
            return self.disconnect(id);
        }
        let active = current.online.as_ref().unwrap();
        match update.message {
            Control::Hail {
                room,
                from,
                to,
                challenge,
                retained,
                claim,
            } => {
                if room != self.room
                    || from != id
                    || to != self.me.id
                    || claim != current.source.claim()
                    || !matches!(active.phase, Phase::Hail)
                {
                    return self.disconnect(id);
                }
                // 任一侧遗失记录即使用双方本轮的新随机数（按公开编号排序），
                // 每一方都能确认新会话包含本轮自己生成的标识。
                let fresh = if self.me.id < id {
                    [active.challenge, challenge]
                } else {
                    [challenge, active.challenge]
                };
                let session = current.session.filter(|s| retained == Some(*s)).unwrap_or(fresh);
                if !active.enqueue(
                    Control::Confirm {
                        echo: challenge,
                        session,
                    },
                    None,
                ) {
                    return self.disconnect(id);
                }
                self.peers.get_mut(&id).unwrap().online.as_mut().unwrap().phase = Phase::Confirm(session);
            }
            Control::Confirm { echo, session } => {
                if echo != active.challenge || !matches!(active.phase, Phase::Confirm(s) if s == session) {
                    return self.disconnect(id);
                }
                let phase = if matches!(current.source, Introduction::Inviter { .. }) {
                    Phase::WaitAdmission(session)
                } else {
                    Phase::Authorized(session)
                };
                self.peers.get_mut(&id).unwrap().online.as_mut().unwrap().phase = phase;
                self.advertise_to(Some(id));
            }
            Control::Admitted { session } => {
                if !matches!(active.phase, Phase::WaitAdmission(s) if s == session)
                    || !matches!(current.source, Introduction::Inviter { .. })
                    || self.start.is_none()
                {
                    return self.disconnect(id);
                }
                self.peers.get_mut(&id).unwrap().online.as_mut().unwrap().phase = Phase::Authorized(session);
            }
            Control::State {
                session,
                steam_id,
                epoch,
                status,
                clues,
            } => {
                if !matches!(active.phase, Phase::Authorized(s) if s == session)
                    || (steam_id == 0) != (epoch == 0)
                    || status.phase > 6
                    || status.name.chars().count() > 24
                    || status.name.chars().any(char::is_control)
                    || clues.len() > MAX_OTHERS - 1
                {
                    return self.disconnect(id);
                }
                let previous = (current.claimed.steam_id, current.claimed.epoch);
                let changed_game = previous != (steam_id, epoch);
                if changed_game && previous.0 != 0 && current.retired_games.len() >= 256 {
                    self.notice(id, Fault::Identity.hint());
                    return self.remove(id, true);
                }

                let entering = matches!(current.source, Introduction::Inviter { .. });
                let replacement = current.session.is_some_and(|old| old != session);
                // 分区两端可能只有一侧遗失记录。仍保有旧进度的一侧也必须先发
                // 一次单成员移除屏障，主循环才能废弃旧投递水位和 Hook 投影。
                if replacement {
                    self.push(RoomEvent::Grant {
                        peer: id,
                        grant: None,
                    })?;
                    self.members_except(Some(id))?;
                }
                let issuance = self.issuance.clone();
                let guard = if let Introduction::Ticket {
                    generation, expires, ..
                } = current.source
                {
                    let guard = issuance.lock().unwrap_or_else(|p| p.into_inner());
                    if *guard != generation
                        || generation != self.issue_generation
                        || expires != self.invitation.expires
                        || now_secs()? >= expires
                        || self.issued.elapsed() >= INTRO_LIFETIME
                        || !self.awake.valid()
                        || !clues.is_empty()
                        || active.connection.close_reason().is_some()
                    {
                        drop(guard);
                        return self.remove(id, false);
                    }
                    if !active.enqueue(Control::Admitted { session }, None) {
                        drop(guard);
                        return self.disconnect(id);
                    }
                    Some(guard)
                } else {
                    None
                };
                if entering && current.retired(Instant::now()) {
                    return Err(Fault::Expired);
                }
                let v = self.peers.get_mut(&id).unwrap();
                let a = v.online.as_mut().unwrap();
                self.changed |= !a.synced || changed_game || replacement;
                if changed_game || replacement {
                    if changed_game && previous.0 != 0 {
                        v.retired_games.push(previous);
                    }
                    v.binding = Peer {
                        client_id: id,
                        steam_id: 0,
                        epoch: 0,
                    };
                    v.claimed = Peer {
                        client_id: id,
                        steam_id,
                        epoch,
                    };
                    v.claim_since = Instant::now();
                }
                a.synced = true;
                a.last_state = Instant::now();
                v.touched = a.last_state;
                v.last_wall = SystemTime::now();
                v.session = Some(session);
                v.source = Introduction::Confirmed;
                v.prompts = 0;
                v.waiting_route = false;
                v.failures = 0;
                v.warned = false;
                v.status = Some(status);
                drop(guard);
                if entering {
                    self.enter()?;
                }
                self.reconcile()?;
                if !self.peers[&id].conflict {
                    for clue in clues {
                        if clue.id == self.me.id || clue.id == id || self.retired.contains(&clue.id) {
                            continue;
                        }
                        let clue_id = clue.id;
                        if let Err(fault) = self.remember(clue, Introduction::Clue) {
                            self.notice(id, fault.hint());
                        } else if !self
                            .interface
                            .permits_local(self.peers[&clue_id].identity.endpoint)
                        {
                            self.notice(clue_id, Fault::Unreachable.hint());
                        }
                    }
                }
                if self.changed {
                    // 先投递成员和绑定，再发本代许可，最后才接收此连接的后续 Ready/信令。
                    self.members()?;
                    self.advertise();
                    self.changed = false;
                    self.statuses();
                }
                let v = &self.peers[&id];
                if !v.conflict && v.established() && self.events.capacity() > 12 {
                    let a = v.online.as_ref().unwrap();
                    self.push(RoomEvent::Grant {
                        peer: id,
                        grant: Some(Grant::new(1, 1, a.last_state + LIVE, a.authority.clone())),
                    })?;
                }
            }
            Control::Ready {
                steam_id,
                epoch,
                target,
                target_epoch,
            } => {
                if current.established()
                    && !current.conflict
                    && steam_id != 0
                    && target != 0
                    && (steam_id, epoch) == (current.binding.steam_id, current.binding.epoch)
                    && (target, target_epoch) == (self.own.steam_id, self.own.epoch)
                    && self.events.capacity() > 12
                {
                    self.push(RoomEvent::Ready {
                        from: current.binding.clone(),
                        to: self.own.clone(),
                    })?;
                }
            }
            Control::Signal(data) => {
                if current.established() && !current.conflict && self.events.capacity() > 12 {
                    let Ok(bytes) = STANDARD.decode(data) else {
                        return self.disconnect(id);
                    };
                    if bytes.len() > MAX_SIGNAL
                        || !crate::direct::local_signal_matches(&bytes, current.identity.endpoint.ip())
                    {
                        return self.disconnect(id);
                    }
                    self.push(RoomEvent::Signal {
                        peer: id,
                        local: 1,
                        remote: 1,
                        bytes,
                    })?;
                }
            }
        }
        Ok(())
    }
}

async fn control_loop(
    id: u64,
    serial: u64,
    mut link: Link,
    reply: bool,
    mut queue: mpsc::Receiver<Outgoing>,
    updates: mpsc::Sender<Update>,
) -> Outcome {
    if reply && !matches!(timeout(HANDSHAKE, link.reply(Ok(()))).await, Ok(Ok(()))) {
        return Outcome::Lost(id, serial, false);
    }
    let read = async {
        let mut started = Instant::now();
        let mut messages = 0;
        let mut states = 0;
        loop {
            let Ok(Ok(message)) = timeout(LIVE, wire::recv_control(&mut link.rx)).await else {
                break;
            };
            if started.elapsed() >= Duration::from_secs(1) {
                started = Instant::now();
                messages = 0;
                states = 0;
            }
            messages += 1;
            states += usize::from(matches!(message, Control::State { .. }));
            if messages > 32 || states > 12 {
                break;
            }
            if updates
                .send(Update {
                    sender: id,
                    serial,
                    message,
                })
                .await
                .is_err()
            {
                break;
            }
        }
    };
    let write = async {
        while let Some(Outgoing { control, guard }) = queue.recv().await {
            let mut writing = std::pin::pin!(wire::send_control(&mut link.tx, &control));
            let mut started = false;
            let sending = std::future::poll_fn(|cx| {
                let _permit = guard.as_ref().map(|g| g.authority.sending());
                if guard.as_ref().is_some_and(|g| !g.negotiable()) {
                    // 半帧已交 QUIC 时不可拼接下一条；整条流重建再协商。
                    return std::task::Poll::Ready(if started { Err(Fault::Expired) } else { Ok(()) });
                }
                started = true;
                writing.as_mut().poll(cx)
            });
            if !matches!(timeout(Duration::from_secs(2), sending).await, Ok(Ok(()))) {
                break;
            }
        }
    };
    tokio::select! { _ = read => {}, _ = write => {}, _ = link.connection.closed() => {} }
    let left = matches!(link.connection.close_reason(), Some(quinn::ConnectionError::ApplicationClosed(ref reason))
        if reason.error_code == wire::LEAVE);
    Outcome::Lost(id, serial, left)
}
