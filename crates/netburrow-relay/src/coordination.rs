//! 由同一份 State 裁定原版成员。授权是临时的；对端工具才有权确认游戏数据。
//! 不可撤的成员屏障/兼容包与可撤的逐对副本绝不共用重放序号或同一队列额度。
use super::{Client, Config, Group, Message, Online, Peer, Priority as Class, State, increment, invalid};
use netburrow_protocol::{
    Packet,
    delivery::Frame as Pair,
    online::{Endpoint, LEASE, Member, Permit, Roster},
};
use std::{
    collections::{HashMap, VecDeque},
    io,
    pin::Pin,
    sync::{
        Arc, Mutex as BlockingMutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    io::AsyncWrite,
    sync::{Mutex, Notify},
};

pub(super) struct Transients {
    pub client_limit: usize,
    client_items: usize,
    group_limit: usize,
    total_limit: usize,
    total: Arc<AtomicUsize>,
    groups: HashMap<Group, Arc<AtomicUsize>>,
}

impl Transients {
    pub fn used(&self) -> usize {
        self.total.load(Ordering::Acquire)
    }

    pub fn validate(config: &Config, direct: bool) -> io::Result<()> {
        let group = config.total_outgoing_bytes / config.allowed_groups.len().max(1);
        let available = config.outgoing_bytes.min(group) / 5;
        let envelope = 9 + 2; // NBP1 长度、魔数、类型和安全帧版本/类型
        if available / 4 < netburrow_protocol::delivery::MAX_WIRE + envelope
            || (direct && available / 3 < netburrow_protocol::online::MAX_SIGNAL + envelope + 2 * 24 + 8)
            || config.outgoing_messages / 5 < 12
            || Class::Reliable.ceiling(config.outgoing_bytes.min(group) - available)
                < netburrow_protocol::MAX_FRAME + 64 * 1024
        {
            return Err(invalid("group or client budget too small for compatible reliable traffic and secure frames"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Request {
    nonce: u64,
    clock: Instant,
    wall: SystemTime,
}

impl Request {
    fn remaining(self) -> Option<Duration> {
        let elapsed = self.clock.elapsed();
        let wall = self.wall.elapsed().ok()?;
        if elapsed.abs_diff(wall) > Duration::from_millis(250) {
            return None;
        }
        LEASE.checked_sub(elapsed.max(wall)).filter(|t| !t.is_zero())
    }
}

#[derive(Default)]
pub(super) struct Access {
    revision: u64,
    smart: bool,
    request: Option<Request>,
    targets: Vec<Endpoint>,
    series: Vec<u64>,
    incoming: Arc<Inbox>,
    outgoing: Arc<AtomicUsize>,
    rate: Option<(Instant, u32)>,
}

impl Access {
    pub fn lost(&mut self) {
        self.request = None;
        self.targets.clear();
        self.series.clear();
        // 移除发送给该连接的待发副本。其它连接队列里的旧来源还会在取出时查代次。
        self.incoming = Arc::default();
    }

    fn admit_control(&mut self) -> bool {
        let now = Instant::now();
        let (start, count) = self.rate.get_or_insert((now, 0));
        if now.duration_since(*start) >= Duration::from_secs(1) {
            *start = now;
            *count = 0;
        }
        *count = count.saturating_add(1);
        *count <= 96
    }
}

#[derive(Default)]
struct Inbox {
    queue: BlockingMutex<VecDeque<Item>>,
    bytes: Arc<AtomicUsize>,
    wake: Notify,
}

pub(super) struct Item {
    pub message: Message,
    source: u64,
    generation: u64,
    class: Class,
    expires: Instant,
    wall: SystemTime,
    ttl: Duration,
    cost: usize,
    counts: [Arc<AtomicUsize>; 4],
}

impl Drop for Item {
    fn drop(&mut self) {
        for count in &self.counts {
            count.fetch_sub(self.cost, Ordering::AcqRel);
        }
    }
}

impl Item {
    fn fresh(&self) -> bool {
        Instant::now() < self.expires && self.wall.elapsed().is_ok_and(|elapsed| elapsed < self.ttl)
    }

    fn live(&self, state: &State, target: u64, generation: u64, started: bool) -> bool {
        let Message::Online(frame) = &self.message else { return false };
        if (!started || matches!(frame, Online::Signal { .. } | Online::Permit { .. })) && !self.fresh() {
            return false;
        }
        state.active(self.source).is_some_and(|c| c.generation == self.generation)
            && state.active(target).is_some_and(|c| c.generation == generation)
            && state.authorize(self.source, frame).is_some_and(|(id, _)| id == target)
    }
}

pub(super) struct Dispatch {
    item: Item,
    state: Arc<Mutex<State>>,
    target: u64,
    generation: u64,
}

impl Dispatch {
    pub async fn write(self, writer: &mut (impl AsyncWrite + Unpin)) -> io::Result<bool> {
        let bytes = netburrow_protocol::encode(&self.item.message)?;
        let mut offset = 0;
        loop {
            // 写端和读端由同一任务驱动，不能让一个尚未取出的公平锁等待者把读端
            // 堵在自己后面。竞争时退出 poll，绝不跨套接字等待持锁或保留排队资格。
            let step = std::future::poll_fn(|cx| loop {
                let Ok(state) = self.state.try_lock() else { return Poll::Ready(None) };
                if !self.item.live(&state, self.target, self.generation, offset != 0) {
                    return Poll::Ready(Some(if offset == 0 { Ok(false) }
                        else { Err(io::ErrorKind::Interrupted.into()) }));
                }
                let socket = Pin::new(&mut *writer);
                if offset == bytes.len() {
                    return socket.poll_flush(cx).map(|r| Some(r.map(|_| true)));
                }
                match socket.poll_write(cx, &bytes[offset..]) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Some(Err(e))),
                    Poll::Ready(Ok(0)) => return Poll::Ready(Some(Err(io::ErrorKind::WriteZero.into()))),
                    Poll::Ready(Ok(n)) => offset += n,
                }
            }).await;
            if let Some(result) = step {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

impl Class {
    fn ttl(self) -> Duration {
        match self {
            Self::Control => Duration::from_secs(4),
            Self::Reliable => Duration::from_secs(2),
            Self::Unreliable | Self::Telemetry => Duration::from_millis(250),
        }
    }
}

pub(super) struct SecureWriter {
    state: Arc<Mutex<State>>,
    id: u64,
    generation: u64,
    inbox: Arc<Inbox>,
    previous: [u64; 3],
    round: u64,
}

impl SecureWriter {
    pub fn new(state: Arc<Mutex<State>>, id: u64, generation: u64, access: &Access) -> Self {
        Self { state, id, generation, inbox: access.incoming.clone(), previous: [0; 3], round: 0 }
    }

    pub fn notifier(&self) -> impl Fn() + Send + use<> {
        let inbox = self.inbox.clone();
        move || inbox.wake.notify_one()
    }

    pub async fn next(&mut self) -> Option<Dispatch> {
        loop {
            let notified = self.inbox.wake.notified();
            {
                let Ok(state) = self.state.try_lock() else {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    continue;
                };
                let client = state.active(self.id)?;
                if client.generation != self.generation {
                    return None;
                }
                // 不准信令或逐对首包抢在有关的身份屏障之前；收到逐跳水位后被唤醒。
                if client.pending_members.load(Ordering::Acquire) == 0 {
                    let mut q = self.inbox.queue.lock().unwrap_or_else(|p| p.into_inner());
                    while !q.is_empty() {
                        let order = [Class::Control, Class::Unreliable, Class::Control, Class::Reliable];
                        let slot = |class| match class {
                            Class::Control => 0, Class::Unreliable => 1, _ => 2,
                        };
                        let i = q.iter().enumerate().min_by_key(|(_, m)| {
                            let turn = (0..4).find(|n| order[(self.round as usize + n) % 4] == m.class).unwrap();
                            (turn, m.source <= self.previous[slot(m.class)], m.source)
                        })?.0;
                        let mut item = q.remove(i)?;
                        self.previous[slot(item.class)] = item.source;
                        self.round = (self.round + 1) % 4;
                        if let Message::Online(Online::Permit { own, others, .. }) = &mut item.message {
                            // 排队不能给授权续期；单人退出也不应丢掉同批其他有效方向。
                            others.retain_mut(|p| {
                                let Some((series, left)) = state.pair_time(*own, p.endpoint) else { return false };
                                p.valid_ms = p.valid_ms.min(left);
                                p.series == series && p.valid_ms > 0
                            });
                        }
                        if item.live(&state, self.id, self.generation, false) {
                            return Some(Dispatch {
                                item, state: self.state.clone(), target: self.id, generation: self.generation,
                            });
                        }
                        increment(&state.stats.pair_rejected);
                    }
                }
            }
            notified.await;
        }
    }
}

impl Client {
    pub(super) fn visible_in_roster(&self) -> bool {
        // 旧客户端在收到本机 IpcReady 以前就会 Bind；身份存在不等于能接收首包。
        self.access.is_some() || self.legacy_ready
    }

    pub(super) fn visible_epoch(&self, other: &Client) -> u64 {
        if self.projection == 0
            || other.epoch == 0
            || std::ptr::eq(self, other)
            || (self.access.is_some() && other.access.is_some())
        {
            return other.epoch;
        }
        // 每次入组、换绑定都取同一服务进程的下一个序号。较新端的序号在任一端
        // 再变动时必然增大；旧协议同时核对 Steam ID，故无需保存 O(n²) 的关系表。
        self.projection.max(other.projection)
    }

    fn endpoint(&self, id: u64) -> Option<Endpoint> {
        let access = self.access.as_ref()?;
        if !access.smart || access.request?.remaining().is_none() {
            return None;
        }
        Some(Endpoint { id, revision: access.revision, connection: self.generation })
    }

    fn bound_to(&self, peer: &Peer) -> bool {
        self.steam_id != 0 && self.steam_id == peer.steam_id && self.epoch == peer.epoch
    }
}

impl State {
    pub(super) fn enable_secure(&mut self, config: &Config, direct: bool) -> io::Result<()> {
        self.direct = direct;
        let client_limit = config.outgoing_bytes / 5;
        let group_limit = self.group_queue_limit / 5;
        let total_limit = self.total_queue_limit / 5;
        // 给旧端和成员屏障固定预留 80%。默认每客户端仍可同时容下三个 1 MiB 包及封装。
        self.total_queue_limit -= total_limit;
        self.group_queue_limit -= group_limit;
        self.transients = Some(Transients {
            client_limit,
            group_limit,
            total_limit,
            client_items: (config.outgoing_messages / 5).max(1),
            total: Arc::default(),
            groups: HashMap::new(),
        });
        Ok(())
    }

    pub(super) fn advance(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    pub(super) fn translate(source: &Client, target: &Client, packet: &mut Packet) {
        // 只在 valid_target 校验发送者看到的原目标之后翻译，失效目标绝不改成现值。
        packet.source_epoch = target.visible_epoch(source);
        packet.target_epoch = target.epoch;
    }

    pub(super) fn roster(&self, id: u64) -> Roster {
        let origin = &self.clients[&id];
        let mut members: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| c.group == origin.group)
            .map(|(&other, c)| Member {
                peer: Peer {
                    client_id: other,
                    steam_id: if c.visible_in_roster() { c.steam_id } else { 0 },
                    epoch: if c.visible_in_roster() { origin.visible_epoch(c) } else { 0 },
                },
                secure: c.access.is_some(),
                online: c.detached_until.is_none() && !c.resume_failed.load(Ordering::Acquire),
                smart: c.access.as_ref().is_some_and(|a| a.smart),
                revision: c.access.as_ref().map_or(0, |a| a.revision),
                connection: c.generation,
            })
            .collect();
        members.sort_unstable_by_key(|m| m.peer.client_id);
        Roster { serial: self.revision, members }
    }

    pub(super) fn notify_secure(&mut self, id: u64) {
        if self.transients.is_none() {
            return;
        }
        self.advance();
        let group = self.clients[&id].group;
        for (&other, c) in &self.clients {
            if c.group == group && c.access.is_some() && c.detached_until.is_none() {
                let _ = self.enqueue(other, Message::Online(Online::Roster(self.roster(other))));
            }
        }
    }

    pub(super) fn confirm_legacy_receiver(&mut self, id: u64) {
        let Some(c) = self.clients.get_mut(&id) else { return };
        if c.access.is_some() || c.legacy_ready || c.epoch == 0 || c.detached_until.is_some() {
            return;
        }
        c.legacy_ready = true;
        let group = c.group;
        self.advance();
        // 旧端的本机绑定始终可见，故双方可独立完成 IPC 握手。首次可接收证明
        // 与后续首包在同一成员锁内按序投递，不能只更新新版成员的名单。
        self.notices(self.notices_for_group(group, Some(id)));
    }

    fn active(&self, id: u64) -> Option<&Client> {
        self.clients.get(&id).filter(|c| {
            c.access.is_some()
                && c.detached_until.is_none()
                && !*c.closing.borrow()
                && !c.resume_failed.load(Ordering::Acquire)
        })
    }

    fn matches_endpoint(&self, group: Group, endpoint: Endpoint) -> bool {
        self.active(endpoint.id).is_some_and(|c| c.group == group && c.endpoint(endpoint.id) == Some(endpoint))
    }

    /// 两端都必须在自己的新鲜请求里点名当前对方；不能用入组前的租约批准新关系。
    fn pair_time(&self, a: Endpoint, b: Endpoint) -> Option<(u64, u16)> {
        let one_way = |owner: Endpoint, peer: Endpoint| {
            let c = self.active(owner.id)?;
            let access = c.access.as_ref()?;
            if c.endpoint(owner.id)? != owner {
                return None;
            }
            let i = access.targets.binary_search_by_key(&peer.id, |e| e.id).ok()?;
            (access.targets[i] == peer).then_some((c.group, access.series[i], access.request?.remaining()?))
        };
        let (group_a, series_a, a_left) = one_way(a, b)?;
        let (group_b, series_b, b_left) = one_way(b, a)?;
        let left = a_left.min(b_left).as_millis();
        (group_a == group_b && a.id != b.id && left > 0)
            .then_some((series_a.max(series_b), left.min(u16::MAX as u128) as u16))
    }

    fn authorize(&self, id: u64, frame: &Online) -> Option<(u64, Class)> {
        let c = self.active(id)?;
        let game = |from: &Peer, to: &Peer, class| {
            let target = self.active(to.client_id)?;
            (from.client_id == id
                && to.client_id != id
                && c.group == target.group
                && c.bound_to(from)
                && target.bound_to(to))
            .then_some((to.client_id, class))
        };
        match frame {
            Online::Signal { from, to, series, .. } => {
                (self.direct && from.id == id && to.id != id
                    && self.pair_time(*from, *to).is_some_and(|(s, _)| s == *series))
                    .then_some((to.id, Class::Control))
            }
            Online::Ready { from, to } => game(from, to, Class::Control),
            Online::Data(bytes) => {
                let data = Pair::decode(bytes).ok()?;
                game(data.from(), data.to(), Class::for_lane(data.lane()))
            }
            Online::Permit { nonce, own, others } => (self.direct
                && own.id == id
                && self.matches_endpoint(c.group, *own)
                && c.access.as_ref()?.request?.nonce == *nonce
                && !others.is_empty()
                && others.iter().all(|grant| self.pair_time(*own, grant.endpoint)
                    .is_some_and(|(s, _)| s == grant.series)))
            .then_some((id, Class::Control)),
            _ => None,
        }
    }

    fn lease(&mut self, id: u64, revision: u64, smart: bool, nonce: u64, mut targets: Vec<Endpoint>) {
        let smart = smart && self.direct;
        let group = self.clients[&id].group;
        targets.retain(|&e| {
            smart
                && e.id != id
                && self.active(e.id).is_some_and(|c| {
                    c.group == group
                        && c.generation == e.connection
                        && c.access.as_ref().is_some_and(|a| a.smart && a.revision == e.revision)
                })
        });
        targets.sort_unstable_by_key(|e| e.id);
        targets.dedup_by_key(|e| e.id);
        let next_series = self.advance();
        let Some(c) = self.clients.get_mut(&id) else { return };
        let Some(access) = &mut c.access else { return };
        if revision < access.revision || (revision == access.revision && smart != access.smart) {
            return;
        }
        let changed = revision > access.revision;
        let continuing = !changed && access.request.is_some_and(|request| request.remaining().is_some());
        let introducing = !continuing || access.targets != targets;
        // 在同一连接上下线、撤销后再次许可，即使策略数字碰巧没变，也不能复用旧信令。
        // 正常续约与第三人的进出不改变持续许可的玩家对。
        access.series = targets.iter().map(|target| {
            if continuing && let Ok(i) = access.targets.binary_search_by_key(&target.id, |e| e.id)
                && access.targets[i] == *target
            {
                access.series[i]
            } else {
                next_series
            }
        }).collect();
        access.revision = revision;
        access.smart = smart;
        access.targets = targets;
        access.request = smart.then(|| Request { nonce, clock: Instant::now(), wall: SystemTime::now() });
        if changed {
            self.notify_secure(id);
        }
        if !smart {
            return;
        }

        // 新成员同意时，也可用另一端尚在期限内的原请求回应，绝不替它重置时钟。
        let Some(source) = self.clients[&id].endpoint(id) else { return };
        let mut receivers = vec![source];
        if introducing {
            receivers.extend(
                self.clients[&id]
                    .access
                    .as_ref()
                    .unwrap()
                    .targets
                    .iter()
                    .copied()
                    .filter(|&e| self.pair_time(source, e).is_some()),
            );
        }
        for own in receivers {
            let Some(request) = self.clients[&own.id].access.as_ref().and_then(|a| a.request) else {
                continue;
            };
            let others: Vec<_> = self.clients[&own.id]
                .access
                .as_ref()
                .unwrap()
                .targets
                .iter()
                .filter_map(|&endpoint| {
                    let (series, valid_ms) = self.pair_time(own, endpoint)?;
                    Some(Permit { endpoint, series, valid_ms })
                })
                .collect();
            if !others.is_empty() {
                self.submit(own.id, Online::Permit { nonce: request.nonce, own, others });
            }
        }
    }

    pub(super) fn coordinate(&mut self, id: u64, frame: Online) {
        if self.active(id).is_none() {
            return;
        }
        if matches!(frame, Online::Signal { .. } | Online::Lease { .. }) {
            let c = self.clients.get_mut(&id).expect("active member");
            if !c.access.as_mut().expect("secure entry").admit_control() {
                // 高频策略滥用不能挤掉全组的成员屏障；包括收紧在内都以终止该源处理。
                c.resume_failed.store(true, Ordering::Release);
                c.closing.send_replace(true);
                return;
            }
        }
        match frame {
            Online::Lease { nonce, revision, smart, targets } => {
                self.lease(id, revision, smart, nonce, targets)
            }
            Online::Signal { .. } | Online::Ready { .. } | Online::Data(_) => self.submit(id, frame),
            _ => increment(&self.stats.protocol_rejected),
        }
    }

    fn submit(&mut self, id: u64, frame: Online) {
        increment(&self.stats.pair_received);
        if self.try_submit(id, frame).is_none() {
            // 只有逐对投递层持有可靠原件。这里不回复接纳，也不因一对拥堵断开整条旧通路。
            increment(&self.stats.pair_rejected);
        }
    }

    fn try_submit(&mut self, id: u64, frame: Online) -> Option<()> {
        let (target, class) = self.authorize(id, &frame)?;
        let ttl = match &frame {
            Online::Signal { from, to, .. } => {
                let (_, ms) = self.pair_time(*from, *to)?;
                class.ttl().min(Duration::from_millis(ms.into()))
            }
            Online::Permit { others, .. } => class.ttl().min(Duration::from_millis(
                others.iter().map(|p| u64::from(p.valid_ms)).min()?,
            )),
            _ => class.ttl(),
        };
        let expires = Instant::now() + ttl;
        let cost = frame.encode().ok()?.len() + 9;
        let source = self.clients.get(&id)?;
        let receiver = self.clients.get(&target)?;
        let sink = &receiver.access.as_ref()?.incoming;
        let mut q = sink.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.retain(|m| {
            if !m.fresh() { return false; }
            match &m.message {
                Message::Online(Online::Permit { .. }) => !matches!(frame, Online::Permit { .. }),
                Message::Online(Online::Signal { .. }) => m.live(self, target, receiver.generation, false),
                _ => self.active(m.source).is_some_and(|src| src.generation == m.generation),
            }
        });
        let t = self.transients.as_mut()?;
        let counts = [
            source.access.as_ref()?.outgoing.clone(),
            sink.bytes.clone(),
            t.groups.entry(source.group).or_default().clone(),
            t.total.clone(),
        ];
        let ceiling = |limit: usize| if class == Class::Control { limit } else { limit - limit / 4 };
        if q.len() >= ceiling(t.client_items) {
            return None;
        }
        // 三个并行方向分别保留轮转机会；任一方向内，控制/实时/可靠也不准互相挤满。
        let slots = (t.client_items - 1) / 3;
        let pair = t.client_limit.min(t.group_limit) / 3;
        let (items, bytes) = match class {
            Class::Control => (slots / 3, pair / 3),
            Class::Unreliable => (slots / 3, pair / 4),
            _ => (slots - 2 * (slots / 3), pair - pair / 3 - pair / 4),
        };
        let (n, used) = q.iter().filter(|m| m.source == id && m.class == class)
            .fold((0, 0), |(n, bytes), m| (n + 1, bytes + m.cost));
        if n >= items || used + cost > bytes.max(cost) {
            return None;
        }
        // 唯一申请者持有 State；写完或作废时独立 Drop 只归还一次。
        for (count, limit) in counts.iter().zip([t.client_limit, t.client_limit, t.group_limit, t.total_limit])
        {
            if count.load(Ordering::Acquire) + cost > ceiling(limit) {
                return None;
            }
        }
        for count in &counts {
            count.fetch_add(cost, Ordering::AcqRel);
        }
        q.push_back(Item {
            message: Message::Online(frame),
            source: id,
            generation: source.generation,
            class,
            expires,
            wall: SystemTime::now(),
            ttl,
            cost,
            counts,
        });
        drop(q);
        sink.wake.notify_one();
        Some(())
    }
}
