//! 原版房共用的逐对 WebRTC 引擎。许可不排在游戏队列后面：更新授权同步到每一个
//! 真正读写 UDP 的出口；WebRTC 自己的 ICE、SCTP 重传也不能绕过它。
#[cfg_attr(target_os = "macos", path = "direct/net_macos.rs")]
mod net;
mod rtc;
mod socket;

pub(crate) use net::valid_endpoint;
pub use net::{interfaces, Interface};

use crate::{
    mesh::{Authority, DirectCommand, DirectEvent, Grant, Policy},
    Room, StartRequest,
};
use netburrow_protocol::{
    delivery::{Frame, Lane, MAX_WIRE},
    random_epoch,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::{interval, sleep, timeout, MissedTickBehavior},
};

/// 本地房只向非公网单播地址开放。此检查独立于所选接口和路由校验；
/// 即便 VPN 用 /32、/128 等细分路由接管公网流量，也不能把它当成本地组成员。
pub(crate) fn local_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_link_local()
                || v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1])
        }
        std::net::IpAddr::V6(v6) => v6.octets()[0] & 0xfe == 0xfc,
    }
}

pub fn local_eligible(nic: &Interface) -> bool {
    local_address(nic.ip) && nic.has_local_route()
}

const MAX_SIGNAL: usize = 64 * 1024;
const MAX_PEERS: usize = 3;
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|p| p.into_inner())
}

struct Scope {
    interface: Option<Interface>,
    local: bool,
    stun: Vec<SocketAddr>,
}

#[derive(Default)]
struct Metrics(Mutex<(u64, u64)>);
impl Metrics {
    fn written(&self, size: usize) {
        let mut counters = lock(&self.0);
        counters.0 += 1;
        counters.1 += size as u64;
    }
}

struct Shared {
    scope: Scope,
    stopped: watch::Receiver<bool>,
    policy: watch::Receiver<Policy>,
    next: AtomicU64,
    offline: AtomicBool,
    metrics: Metrics,
}

struct Lease {
    own: u64,
    peer: u64,
    local: u64,
    remote: u64,
    shared: Arc<Shared>,
    authority: Authority,
    deadline: Mutex<Grant>,
    peer_offline: AtomicBool,
    coordination: AtomicU64,
    retired: watch::Sender<bool>,
    active: Mutex<Option<Outgoing>>,
    generation: AtomicU64,
}

impl Lease {
    fn live(&self) -> bool {
        let policy = *self.shared.policy.borrow();
        policy.smart
            && policy.revision == self.local
            && !*self.retired.borrow()
            && !*self.shared.stopped.borrow()
            && lock(&self.deadline).live()
    }

    fn frozen(&self) -> bool {
        !self.authority.open()
            || self.shared.offline.load(Ordering::Acquire)
            || self.peer_offline.load(Ordering::Acquire)
    }

    fn retire(&self) {
        self.retired.send_replace(true);
        lock(&self.active).take();
    }

    fn renew(&self, own: u64, grant: &Grant) -> bool {
        if self.own != own
            || self.local != grant.local
            || self.remote != grant.remote
            || !self.authority.same(&grant.authority)
            || !self.live()
        {
            return false;
        }
        let mut old = lock(&self.deadline);
        if !old.live() {
            return false;
        }
        // 不接受队列里倒退的应答，也不从收到应答时起重算期限。
        if old.expires < grant.expires {
            *old = grant.clone();
        }
        true
    }

    // 顺序固定为 policy → stop → retired → 通信门。闭包内只做同步提交，
    // 不再借用 watch，不取 active；Grant::live 只读时钟和门状态原子值。
    fn commit<T>(&self, op: impl FnOnce(&Grant) -> io::Result<T>) -> io::Result<T> {
        let policy = self.shared.policy.borrow();
        let stop = self.shared.stopped.borrow();
        let retired = self.retired.borrow();
        let _authority = self.authority.sending();
        let grant = lock(&self.deadline).clone();
        if !policy.smart || policy.revision != self.local || *stop || *retired || !grant.live() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        op(&grant)
    }
}

#[derive(Clone, Copy)]
enum Stage {
    Negotiating,
    Datagram, // ICE/DTLS 可在建连前使用；冻结时只保留已建连且已锁定的路径。
    Established,
}

struct Attempt {
    lease: Arc<Lease>,
    generation: u64,
    coordination: u64,
    ended: AtomicBool,
    connected: AtomicBool,
}

impl Attempt {
    fn may_negotiate(&self) -> bool {
        !self.lease.frozen() && self.coordination == self.lease.coordination.load(Ordering::Acquire)
    }
    fn live(&self) -> bool {
        !self.ended.load(Ordering::Acquire)
            && self.lease.live()
            && self.generation == self.lease.generation.load(Ordering::Acquire)
            && (self.connected.load(Ordering::Acquire) || self.may_negotiate())
    }
    fn open(&self) -> bool {
        self.connected.load(Ordering::Acquire) && self.live()
    }
    fn end(&self) {
        let _commit = self.lease.authority.sending();
        self.ended.store(true, Ordering::Release);
    }

    fn commit<T>(&self, stage: Stage, op: impl FnOnce(&Grant) -> io::Result<T>) -> io::Result<T> {
        self.lease.commit(|grant| {
            let connected = self.connected.load(Ordering::Acquire);
            let eligible = match stage {
                Stage::Negotiating => !connected && self.may_negotiate(),
                Stage::Datagram => connected || self.may_negotiate(),
                Stage::Established => connected,
            };
            if !eligible
                || self.ended.load(Ordering::Acquire)
                || self.generation != self.lease.generation.load(Ordering::Acquire)
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            op(grant)
        })
    }
}

struct Queued {
    proof: crate::pairs::WriteProof,
    bytes: Vec<u8>,
    submitted: Instant,
}

struct Outgoing {
    generation: u64,
    control: mpsc::Sender<Queued>,
    reliable: mpsc::Sender<Queued>,
    realtime: mpsc::Sender<Queued>,
}

struct Queues {
    control: mpsc::Receiver<Queued>,
    reliable: mpsc::Receiver<Queued>,
    realtime: mpsc::Receiver<Queued>,
}
impl Queues {
    fn install(attempt: &Attempt) -> Self {
        // 每个方向最多排队 32 个 <=16 KiB 副本；小包和确认单独保留发送机会。
        let (ct, control) = mpsc::channel(8);
        let (rt, reliable) = mpsc::channel(12);
        let (ut, realtime) = mpsc::channel(12);
        lock(&attempt.lease.active).replace(Outgoing {
            generation: attempt.generation,
            control: ct,
            reliable: rt,
            realtime: ut,
        });
        Self {
            control,
            reliable,
            realtime,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Signal {
    // 响应端每次只接受自己当前等待的挑战。延迟到达的旧 offer 不能复活上一轮。
    Ask {
        attempt: u64,
    },
    Await {
        attempt: u64,
        challenge: u64,
        choices: [u16; 2],
    },
    Offer {
        challenge: u64,
        attempt: u64,
        spec: rtc::Description,
        adapter: Option<u16>,
    },
    Answer {
        challenge: u64,
        attempt: u64,
        spec: rtc::Description,
    },
}

struct Slot {
    lease: Arc<Lease>,
    signal: mpsc::Sender<Vec<u8>>,
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.lease.retire();
    }
}

#[derive(Default)]
struct Registry {
    members: BTreeMap<u64, Slot>,
    jobs: JoinSet<()>,
}

struct Tagged {
    _budget: Option<tokio::sync::OwnedSemaphorePermit>,
    attempt: Arc<Attempt>,
    event: DirectEvent,
}
#[derive(Clone)]
struct Sink {
    events: mpsc::Sender<Tagged>,
    messages: mpsc::Sender<Tagged>,
}

impl Sink {
    fn post(&self, attempt: &Arc<Attempt>, event: DirectEvent) -> Result<(), ()> {
        self.events
            .try_send(Tagged {
                _budget: None,
                attempt: attempt.clone(),
                event,
            })
            .map_err(|_| ())
    }

    fn signal(&self, attempt: &Arc<Attempt>, signal: Signal) -> Result<(), ()> {
        let l = &attempt.lease;
        let bytes = serde_json::to_vec(&signal).map_err(|_| ())?;
        if bytes.len() > MAX_SIGNAL {
            return Err(());
        }
        attempt
            .commit(Stage::Negotiating, |grant| {
                self.post(
                    attempt,
                    DirectEvent::Signal {
                        peer: l.peer,
                        local: l.local,
                        remote: l.remote,
                        bytes,
                        grant: grant.clone(),
                    },
                )
                .map_err(|_| io::ErrorKind::WouldBlock.into())
            })
            .map_err(|_| ())
    }

    fn notice(&self, attempt: &Arc<Attempt>, detail: &str) {
        let l = &attempt.lease;
        if self.events.capacity() > 12 {
            let _ = self.post(
                attempt,
                DirectEvent::Notice {
                    peer: l.peer,
                    local: l.local,
                    remote: l.remote,
                    detail: detail.into(),
                },
            );
        }
    }
}

pub(crate) struct Engine {
    shared: Arc<Shared>,
    sink: Sink,
    registry: Mutex<Registry>,
    events: mpsc::Receiver<Tagged>,
    messages: mpsc::Receiver<Tagged>,
}

impl Engine {
    pub(crate) fn new(
        request: &StartRequest,
        policy: watch::Receiver<Policy>,
        stop: watch::Receiver<bool>,
    ) -> Self {
        let scope = match &request.room {
            Room::Local { interface, .. } => Scope {
                interface: Some(interface.clone()),
                local: true,
                stun: vec![],
            },
            Room::Trusted {
                server, interface, ..
            } => Scope {
                interface: interface.clone(),
                local: false,
                stun: server.stun.clone(),
            },
            Room::Legacy => Scope {
                interface: None,
                local: true,
                stun: vec![],
            },
        };
        let shared = Arc::new(Shared {
            scope,
            stopped: stop,
            policy,
            next: AtomicU64::new(1),
            offline: AtomicBool::new(false),
            metrics: Metrics::default(),
        });
        let (event_tx, events) = mpsc::channel(64);
        let (message_tx, messages) = mpsc::channel(72);
        Self {
            shared,
            sink: Sink {
                events: event_tx,
                messages: message_tx,
            },
            registry: Mutex::default(),
            events,
            messages,
        }
    }

    pub(crate) fn send(&self, cmd: DirectCommand) -> bool {
        match cmd {
            DirectCommand::Offline(offline) => {
                let registry = lock(&self.registry);
                if offline && !self.shared.offline.load(Ordering::Acquire) {
                    for slot in registry.members.values() {
                        slot.lease.authority.freeze();
                        slot.lease.coordination.fetch_add(1, Ordering::AcqRel);
                    }
                }
                // 先逐对在通信门内冻结。登记表串行覆盖全体，期间不能插入新许可。
                self.shared.offline.store(offline, Ordering::Release);
                true
            }
            DirectCommand::PeerOffline { peer, offline } => {
                if let Some(slot) = lock(&self.registry).members.get(&peer) {
                    if offline && !slot.lease.peer_offline.load(Ordering::Acquire) {
                        slot.lease.authority.freeze();
                        slot.lease.coordination.fetch_add(1, Ordering::AcqRel);
                    }
                    slot.lease.peer_offline.store(offline, Ordering::Release);
                }
                true
            }
            DirectCommand::Grant { own, peer, grant } => {
                let mut registry = lock(&self.registry);
                while registry.jobs.try_join_next().is_some() {}
                let Some(grant) = grant else {
                    registry.members.remove(&peer);
                    return true;
                };
                let policy = *self.shared.policy.borrow();
                if *self.shared.stopped.borrow()
                    || !policy.smart
                    || grant.local != policy.revision
                    || own == 0
                    || peer == 0
                    || own == peer
                    || grant.remote == 0
                    || self.shared.offline.load(Ordering::Acquire)
                {
                    return false;
                }
                if !grant.negotiable() {
                    return false;
                }
                if let Some(slot) = registry.members.get(&peer) {
                    if slot.lease.renew(own, &grant) {
                        return true;
                    }
                }
                registry.members.remove(&peer);
                if registry.members.len() >= MAX_PEERS {
                    return false;
                }
                let (retired, canceled) = watch::channel(false);
                let (signal, input) = mpsc::channel(8);
                let lease = Arc::new(Lease {
                    shared: self.shared.clone(),
                    own,
                    peer,
                    local: grant.local,
                    remote: grant.remote,
                    authority: grant.authority.clone(),
                    deadline: Mutex::new(grant),
                    active: Mutex::new(None),
                    retired,
                    coordination: AtomicU64::new(1),
                    peer_offline: AtomicBool::new(false),
                    generation: AtomicU64::new(0),
                });
                registry.members.insert(
                    peer,
                    Slot {
                        lease: lease.clone(),
                        signal,
                    },
                );
                registry
                    .jobs
                    .spawn(serve(lease, self.sink.clone(), input, canceled));
                true
            }
            DirectCommand::Signal {
                peer,
                local,
                remote,
                bytes,
            } => {
                let registry = lock(&self.registry);
                registry.members.get(&peer).is_some_and(|slot| {
                    bytes.len() <= MAX_SIGNAL
                        && slot.lease.local == local
                        && slot.lease.remote == remote
                        && slot
                            .lease
                            .commit(|_| Ok(!slot.lease.frozen() && slot.signal.try_send(bytes).is_ok()))
                            .unwrap_or(false)
                })
            }
            DirectCommand::Data {
                peer,
                generation,
                lane,
                bytes,
                proof,
            } => {
                if !proof.live() || bytes.len() > MAX_WIRE {
                    return false;
                }
                let registry = lock(&self.registry);
                let Some(slot) = registry.members.get(&peer).filter(|s| s.lease.live()) else {
                    return false;
                };
                let active = lock(&slot.lease.active);
                let Some(tx) = active.as_ref().filter(|tx| tx.generation == generation) else {
                    return false;
                };
                let channel = match lane {
                    Lane::Control => &tx.control,
                    Lane::Reliable => &tx.reliable,
                    Lane::Realtime => &tx.realtime,
                };
                channel
                    .try_send(Queued {
                        bytes,
                        submitted: Instant::now(),
                        proof,
                    })
                    .is_ok()
            }
        }
    }

    /// 实际成功提交给 UDP 的数据报（包括 STUN、ICE、DTLS、SCTP），不是通道接纳数。
    /// 包数与字节数按同一快照取走，退出前最后一轮也不依赖异步事件队列。
    pub(crate) fn take_writes(&self) -> (u64, u64) {
        std::mem::take(&mut *lock(&self.shared.metrics.0))
    }

    pub(crate) async fn recv(&mut self) -> Option<DirectEvent> {
        loop {
            let tagged = tokio::select! {
                biased;
                event = self.events.recv() => event?,
                event = self.messages.recv() => event?,
            };
            let current = match &tagged.event {
                DirectEvent::Down { .. } => true, // 主循环只用它关闭同 generation 的路。
                DirectEvent::Signal { grant, .. } => {
                    grant.negotiable()
                        && grant.authority.same(&tagged.attempt.lease.authority)
                        && tagged.attempt.commit(Stage::Negotiating, |_| Ok(())).is_ok()
                }
                DirectEvent::Notice { .. } => {
                    tagged.attempt.lease.live()
                        && tagged.attempt.lease.generation.load(Ordering::Acquire)
                            == tagged.attempt.generation
                }
                _ => tagged.attempt.commit(Stage::Established, |_| Ok(())).is_ok(),
            };
            if current {
                return Some(tagged.event);
            }
        }
    }

    pub(crate) async fn shutdown(&mut self) {
        self.events.close();
        self.messages.close();
        let registry = self.registry.get_mut().unwrap_or_else(|p| p.into_inner());
        registry.members.clear();
        while registry.jobs.join_next().await.is_some() {}
    }
}

pub(crate) fn local_signal_matches(bytes: &[u8], ip: std::net::IpAddr) -> bool {
    match serde_json::from_slice::<Signal>(bytes) {
        Ok(Signal::Offer { spec, adapter, .. }) => adapter.is_none() && spec.local_only(ip),
        Ok(Signal::Answer { spec, .. }) => spec.local_only(ip),
        Ok(Signal::Ask { .. } | Signal::Await { .. }) => true,
        Err(_) => false,
    }
}

// 首轮沿系统排序并行收集。若最优路由不可达（例如 VPN 抢占默认路由），
// 各族依次重试允许的单接口组合。轮次只随真实的 Offer 尝试前进，
// 不取决于两端各自的超时次数，也不会在退避计数饱和时永久固定某一族。
fn choose(ours: [u16; 2], theirs: [u16; 2], round: u64) -> Option<(bool, Option<u16>, Option<u16>)> {
    let mut available = (0..2).filter(|&i| ours[i] != 0 && theirs[i] != 0);
    let first = available.next()?;
    let (family, step) = if let Some(second) = available.next() {
        (if round % 2 == 0 { first } else { second }, round / 2)
    } else {
        (first, round)
    };
    let m = u64::from(ours[family]);
    let n = u64::from(theirs[family]);
    let k = step % (1 + m * n);
    if k == 0 || m * n == 1 {
        return Some((family == 0, None, None));
    }
    let left = (k - 1) % m;
    let right = ((k - 1) / m + left) % n;
    Some((family == 0, Some(left as u16), Some(right as u16)))
}

async fn handshake(
    attempt: &Arc<Attempt>,
    sink: &Sink,
    input: &mut mpsc::Receiver<Vec<u8>>,
    round: u64,
) -> Result<rtc::Exchange, ()> {
    let scope = &attempt.lease.shared.scope;
    let cards = match &scope.interface {
        Some(nic) if nic.present() => vec![nic.clone()],
        None if !scope.local => interfaces().map_err(|_| ())?,
        _ => return Err(()),
    };
    let mut choices = [0u16; 2];
    for card in &cards {
        let n = &mut choices[usize::from(card.ip.is_ipv6())];
        *n = n.saturating_add(1);
    }
    if choices == [0, 0] {
        return Err(());
    }
    let offerer = attempt.lease.own < attempt.lease.peer;
    let nonce = random_epoch().map_err(|_| ())?;
    let mut advertise = interval(Duration::from_secs(1));
    advertise.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut answered = None;
    loop {
        tokio::select! {
            _ = advertise.tick(), if offerer => sink.signal(attempt, Signal::Ask { attempt: nonce })?,
            bytes = input.recv() => {
                let bytes = bytes.ok_or(())?;
                match serde_json::from_slice::<Signal>(&bytes) {
                    Ok(Signal::Ask { attempt: query }) if !offerer && query != 0 => {
                        answered = Some(query);
                        sink.signal(attempt, Signal::Await { attempt: query, challenge: nonce, choices })?;
                    }
                    Ok(Signal::Await { attempt: query, challenge, choices: remote })
                        if offerer && nonce == query && challenge != 0 =>
                    {
                        let (v4, adapter, target) = choose(choices, remote, round).ok_or(())?;
                        return Ok(rtc::Exchange { challenge, attempt: nonce, offer: None, v4, adapter, target, cards });
                    }
                    Ok(Signal::Offer { challenge, attempt, spec, adapter })
                        if !offerer && nonce == challenge && answered == Some(attempt) =>
                    {
                        let v4 = spec.family().ok_or(())?;
                        let count = choices[usize::from(!v4)];
                        if count == 0 || adapter.is_some_and(|i| i >= count) { return Err(()); }
                        return Ok(rtc::Exchange { challenge, attempt, offer: Some(spec), v4, adapter, target: None, cards });
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn invalidated(attempt: &Attempt, canceled: &mut watch::Receiver<bool>) {
    let mut stop = attempt.lease.shared.stopped.clone();
    let mut policy = attempt.lease.shared.policy.clone();
    while attempt.live() {
        tokio::select! {
            _ = sleep(CHECK_INTERVAL) => {}
            _ = canceled.changed() => return,
            _ = stop.changed() => return,
            changed = policy.changed() => if changed.is_err() { return; },
        }
    }
}

async fn serve(
    lease: Arc<Lease>,
    sink: Sink,
    mut input: mpsc::Receiver<Vec<u8>>,
    mut canceled: watch::Receiver<bool>,
) {
    let mut failures = 0u8;
    let mut round = 0u64;
    while lease.live() {
        let Ok(attempt) = lease.commit(|_| {
            if lease.frozen() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let generation = lease.shared.next.fetch_add(1, Ordering::AcqRel);
            lease.generation.store(generation, Ordering::Release);
            Ok(Arc::new(Attempt {
                lease: lease.clone(),
                generation,
                coordination: lease.coordination.load(Ordering::Acquire),
                ended: AtomicBool::new(false),
                connected: AtomicBool::new(false),
            }))
        }) else {
            tokio::select! {
                _ = canceled.changed() => break,
                _ = sleep(CHECK_INTERVAL) => continue,
            }
        };
        let generation = attempt.generation;
        let mut session = rtc::Session::default();
        let run = async {
            let exchange = timeout(
                Duration::from_secs(14),
                handshake(&attempt, &sink, &mut input, round),
            )
            .await
            .map_err(|_| ())??;
            round = round.wrapping_add(1);
            let (sockets, remote) = timeout(
                Duration::from_secs(10),
                session.connect(&attempt, &sink, exchange, &mut input),
            )
            .await
            .map_err(|_| ())??;
            // 先建未公布代次的空队列。最终选路、connected 和 Up 与冻结/撤销互斥；
            // 若建连提交失败，下方统一退役，绝不把协商中的通道当作既有连接。
            let queues = Queues::install(&attempt);
            sockets.select(remote, |kind| {
                attempt.connected.store(true, Ordering::Release);
                let posted = sink.post(
                    &attempt,
                    DirectEvent::Up {
                        peer: lease.peer,
                        generation,
                        kind,
                        local: lease.local,
                        remote: lease.remote,
                    },
                );
                if posted.is_err() {
                    attempt.connected.store(false, Ordering::Release);
                    attempt.ended.store(true, Ordering::Release);
                }
                posted
            })?;
            session.run(&attempt, queues, &mut input).await;
            Ok::<_, ()>(())
        };
        tokio::select! {
            biased;
            _ = invalidated(&attempt, &mut canceled) => {}
            _ = run => {}
        }
        attempt.end();
        lock(&lease.active).take();
        if attempt.connected.load(Ordering::Acquire) {
            failures = 0;
            round = 0;
            let _ = sink
                .events
                .send(Tagged {
                    _budget: None,
                    attempt: attempt.clone(),
                    event: DirectEvent::Down {
                        peer: lease.peer,
                        generation,
                    },
                })
                .await;
        } else if lease.live() && !lease.frozen() {
            failures = failures.saturating_add(1);
            let detail = if lease.shared.scope.local {
                crate::text!(
                    "本机与此成员暂未直连。请核对双方物理或虚拟网卡、路由及 UDP 可达性；其他成员不会代转。",
                    "No direct link to this member. Check both adapters, routes and UDP access. Other members cannot relay traffic."
                )
            } else {
                crate::text!(
                    "直连暂不可用；若中继可达，将继续使用中继并在后台重试。",
                    "Direct path currently unavailable. Using relay if reachable and retrying in the background."
                )
            };
            sink.notice(&attempt, detail);
        }
        session.close().await;
        if !lease.live() {
            break;
        }
        // 旧协商副本不能变成新建连的触发条件。下一轮由响应端重新发送无地址挑战。
        while input.try_recv().is_ok() {}
        let delay = Duration::from_millis(500 << failures.min(4));
        tokio::select! {
            _ = canceled.changed() => break,
            _ = sleep(delay) => {}
        }
    }
    lease.retire();
}
