//! 房间中的逐对进度：由 Core 主循环独占。传输任务只能提交有界的片，
//! 不拥有顺序号、重组缓冲或 IPC 接纳点。停用某条路线不删除关系。
mod quality;
mod report;
mod rx;
mod tx;
mod writes;

use crate::PacketCount;
use netburrow_protocol::{
    MAX_PAYLOAD, Packet, Peer,
    delivery::{Body, Fragment, Frame, Lane},
    is_reliable,
};
use quality::{Probe, Router};
pub use report::{PairSnapshot, Path, Reason};
pub(crate) use writes::WriteProof;
use std::time::{Duration, Instant};

fn elapsed_ms(now: Instant, earlier: Instant) -> u64 {
    now.saturating_duration_since(earlier).as_millis() as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Relay(u64),
    Direct(u64),
}

impl Route {
    fn path(self) -> Path {
        match self {
            Self::Relay(_) => Path::Relay,
            Self::Direct(_) => Path::Direct,
        }
    }
    fn index(self) -> usize {
        self.path().index()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Acceptance {
    Queued,
    Deferred,
    Expired,
    Dropped,
    Failed,
}

pub(crate) enum Action {
    Wire { id: u64, route: Route, lane: Lane, bytes: Vec<u8>, proof: WriteProof },
    Deliver { id: u64, packet: Packet },
    Failed { id: u64 },
}

enum Ticket {
    Fragment(tx::Ticket),
    Probe(Probe),
    Receipt,
    Blocked,
    Fault,
    FaultReceipt,
}

enum Pending {
    Write(u64, Route, Ticket, usize, WriteProof),
    Admit(u64, Fragment),
}

impl Pending {
    fn member(&self) -> u64 {
        match self {
            Self::Write(id, ..) | Self::Admit(id, ..) => *id,
        }
    }
}

// 一次探测轮次最多 3 对 × 2 路 × 双向 × (2048 + 61) B；超额记为失败，
// 而不是把探测挤到下一窗或与游戏数据共享无界待发队列。
#[derive(Default)]
struct ProbeBudget {
    start: Option<Instant>,
    used: usize,
}
impl ProbeBudget {
    fn reserve(&mut self, now: Instant, cost: usize) -> bool {
        if self.start.is_none_or(|at| elapsed_ms(now, at) >= 1000) {
            self.start = Some(now);
            self.used = 0;
        }
        if self.used + cost > 48 * 1024 {
            return false;
        }
        self.used += cost;
        true
    }
}

/// 终止通知和它的确认都属于这一对游戏绑定，不进入传输层重放。
/// 即使双方同时隔离，也只回复 Fault，绝不回复 FaultReceipt。
struct TerminalNotice {
    pending: bool,
    attempts: u8,
    expires: Instant,
    next: Instant,
    preferred: Option<Route>,
    previous: Option<Route>,
}

impl TerminalNotice {
    fn new(now: Instant) -> Self {
        Self {
            pending: true,
            attempts: 0,
            expires: now + Duration::from_secs(36),
            next: now,
            preferred: None,
            previous: None,
        }
    }

    fn route(&self, paths: &Router, now: Instant) -> Option<Route> {
        if !self.pending || self.attempts >= 9 || now >= self.expires || now < self.next {
            return None;
        }
        paths.feedback_path(self.preferred, self.previous)
    }

    fn attempted(&mut self, route: Route, now: Instant, reply_sent: bool) {
        self.previous = Some(route);
        self.attempts += 1;
        self.pending = !reply_sent;
        // 回复成功后也限制重复 Fault 的回包速率。重复请求不重置次数及总期限。
        let delay = if reply_sent { 250 } else { 250u64 << (self.attempts - 1).min(4) };
        self.next = now + Duration::from_millis(delay);
    }
}

struct Link {
    local: Peer,
    remote: Peer,
    router: Router,
    tx: tx::Sender,
    rx: rx::Receiver,
    failure: Option<Reason>,
    fault: Option<TerminalNotice>,
    fault_receipt: Option<TerminalNotice>,
    tell_local: bool,
    prefer_wire: bool,
    controls_after: Instant,
    ack_after: Instant,
    last_receipt: Option<(u64, Route)>,
    blocked_after: Instant,
    last_blocked: Option<(u64, Route)>,
    received: Option<(Route, Instant)>,
    submitted: [PacketCount; 2],
}

impl Link {
    fn new(local: Peer, remote: Peer) -> Self {
        let now = Instant::now();
        Self {
            router: Router::new(remote.client_id, now),
            local,
            remote,
            tx: Default::default(),
            rx: Default::default(),
            failure: None,
            fault: None,
            fault_receipt: None,
            tell_local: false,
            prefer_wire: false,
            controls_after: now,
            ack_after: now,
            last_receipt: None,
            blocked_after: now,
            last_blocked: None,
            received: None,
            submitted: Default::default(),
        }
    }

    fn stop(&mut self, reason: Reason) {
        if self.failure.is_some() {
            return;
        }
        self.failure = Some(reason);
        if reason != Reason::RemoteFault && reason != Reason::Stale {
            self.fault = Some(TerminalNotice::new(Instant::now()));
        }
        self.tell_local = true;
        self.tx.stop();
        self.rx.stop();
    }

    fn paths(&mut self, relay: Option<u64>, direct: Option<u64>, now: Instant) {
        let previous = self.router.selected;
        self.tx.writes.paths(relay, direct);
        self.router.paths(relay, direct, now);
        if previous != self.router.selected {
            self.controls_after = now;
        }
        if let Some((n, route)) = self.last_receipt
            && n == self.rx.accepted
            && !self.router.valid(route)
        {
            // 已排队的回执可能随路径撤销而作废。有新出口时主动补一次。
            self.rx.receipt_via.get_or_insert(route);
            self.last_receipt = None;
            self.ack_after = now;
        }
        if self.received.is_some_and(|(route, _)| !self.router.valid(route)) {
            self.received = None;
        }
        if self.failure.is_none()
            && let Err(reason) = self.tx.tick(now, self.router.selected)
        {
            self.stop(reason);
        }
    }

    fn send(&mut self, packet: Packet, now: Instant) -> bool {
        if self.failure.is_some()
            || (packet.from, packet.source_epoch) != (self.local.steam_id, self.local.epoch)
            || (packet.to, packet.target_epoch) != (self.remote.steam_id, self.remote.epoch)
        {
            return false;
        }
        if packet.send_type > 3 || packet.payload.len() > MAX_PAYLOAD {
            if is_reliable(packet.send_type) {
                self.stop(Reason::Limit);
            }
            return false;
        }
        if self.router.selected.is_none() && !is_reliable(packet.send_type) {
            self.tx.dropped += 1;
            return false;
        }
        match self.tx.queue(packet, now) {
            Ok(admitted) => admitted,
            Err(reason) => {
                self.stop(reason);
                false
            }
        }
    }

    fn recv(&mut self, route: Route, bytes: &[u8], now: Instant) {
        if !self.router.valid(route) {
            return;
        }
        let Ok(frame) = Frame::decode(bytes) else {
            return;
        };
        if frame.source != self.remote || frame.target != self.local {
            return;
        }
        match frame.body {
            Body::Fault => {
                self.stop(Reason::RemoteFault);
                // 同时终止时对端已经知道该关系不可继续，只需回执。
                self.fault = None;
                let receipt = self.fault_receipt.get_or_insert_with(|| TerminalNotice::new(now));
                receipt.pending = true;
                receipt.preferred = Some(route);
            }
            Body::FaultReceipt => {
                if self.fault.as_ref().is_some_and(|n| n.attempts != 0) {
                    self.fault = None;
                }
            }
            _ if self.failure.is_some() => {}
            Body::Receipt(n) => {
                if let Some(stalled) = self.tx.acknowledge(n, route, now) {
                    self.router.ack(route, stalled, now);
                }
            }
            Body::Blocked(n) => self.tx.blocked(n, now),
            Body::Data(meta, data) => {
                if self.rx.insert(meta, &data, route, now) {
                    self.received = Some((route, now));
                }
            }
            Body::Probe { nonce, reply, padding } => self.router.receive(route, nonce, padding, reply, now),
        }
    }

    fn tick(&mut self, now: Instant) {
        if self.failure.is_some() {
            return;
        }
        let old = self.router.selected;
        self.router.tick(&self.tx, now);
        if old != self.router.selected {
            self.controls_after = now;
        }
        if let Err(reason) = self.tx.tick(now, self.router.selected).and_then(|_| self.rx.tick(now)) {
            self.stop(reason);
        }
    }

    fn offer(&mut self, route: Route, body: Body, ticket: Ticket) -> Option<(Action, Option<Pending>)> {
        let frame = Frame { source: self.local.clone(), target: self.remote.clone(), body };
        let Ok(bytes) = frame.encode() else {
            self.stop(Reason::Rejected);
            return None;
        };
        let id = self.remote.client_id;
        let proof = self.tx.writes.issue(route, &ticket, bytes.len());
        let feedback = Some(Pending::Write(id, route, ticket, bytes.len(), proof.clone()));
        self.prefer_wire = false;
        Some((Action::Wire { id, route, lane: frame.lane(), bytes, proof }, feedback))
    }

    fn deliver(&mut self, now: Instant) -> Option<(Action, Option<Pending>)> {
        let (packet, fragment) = self.rx.next(&self.remote, &self.local, now)?;
        let id = self.remote.client_id;
        self.prefer_wire = true;
        Some((Action::Deliver { id, packet }, Some(Pending::Admit(id, fragment))))
    }

    fn poll(&mut self, now: Instant, budget: &mut ProbeBudget) -> Option<(Action, Option<Pending>)> {
        if self.failure.is_some() {
            if std::mem::take(&mut self.tell_local) {
                return Some((Action::Failed { id: self.remote.client_id }, None));
            }
            if let Some(route) = self.fault_receipt.as_ref().and_then(|n| n.route(&self.router, now)) {
                return self.offer(route, Body::FaultReceipt, Ticket::FaultReceipt);
            }
            if let Some(route) = self.fault.as_ref().and_then(|n| n.route(&self.router, now)) {
                return self.offer(route, Body::Fault, Ticket::Fault);
            }
            return None;
        }
        let route = self.router.selected?;
        if !self.prefer_wire
            && let Some(next) = self.deliver(now)
        {
            return Some(next);
        }
        if now >= self.controls_after {
            if let Some(via) = self.rx.receipt_via && now >= self.ack_after {
                // 7 从中继补来时，即使本机仍在用直连发游戏，也能经中继补确认。
                // 同一接纳点连续漏回或队列拒绝，则试另一条仍然有效的回路。
                let previous = self.last_receipt.filter(|(n, _)| *n == self.rx.accepted).map(|(_, r)| r);
                let feedback = self.router.feedback_path(Some(via), previous)?;
                return self.offer(feedback, Body::Receipt(self.rx.accepted), Ticket::Receipt);
            }
            if let Some(via) = self.rx.blocked_via() && now >= self.blocked_after {
                // IPC 暂缓也尽量沿有效来路告知，不能把接收侧排队误作线路停滞。
                let number = self.rx.accepted + 1;
                let previous = self.last_blocked.filter(|(n, _)| *n == number).map(|(_, r)| r);
                let feedback = self.router.feedback_path(Some(via), previous)?;
                return self.offer(feedback, Body::Blocked(number), Ticket::Blocked);
            }
            while let Some(probe) = self.router.next(now) {
                if budget.reserve(now, 61 + probe.padding as usize) {
                    let body = Body::Probe { nonce: probe.nonce, reply: probe.reply, padding: probe.padding };
                    return self.offer(probe.route, body, Ticket::Probe(probe));
                }
                self.router.probed(probe, false, now);
            }
        }
        match self.tx.next(route, now) {
            Ok(Some((body, ticket))) => return self.offer(route, body, Ticket::Fragment(ticket)),
            Err(reason) => {
                self.stop(reason);
                return None;
            }
            Ok(None) => {}
        }
        if self.prefer_wire {
            return self.deliver(now);
        }
        None
    }

    fn submitted(&mut self, route: Route, ticket: Ticket, len: usize, ok: bool, now: Instant) {
        if !self.router.valid(route) {
            return;
        }
        if ok {
            self.submitted[route.index()].add(len);
        }
        if matches!(ticket, Ticket::Fault | Ticket::FaultReceipt) {
            let reply = matches!(ticket, Ticket::FaultReceipt);
            let signal = if reply { &mut self.fault_receipt } else { &mut self.fault };
            if let Some(notice) = signal {
                notice.attempted(route, now, reply && ok);
            }
            return;
        }
        if let Ticket::Fragment(data) = ticket {
            self.router.data_queued(route, ok, len, now);
            self.tx.submitted(data, route, ok, now, self.router.rtt(route.path(), now));
            return;
        }
        if !ok {
            self.controls_after = now + Duration::from_millis(8);
        }
        if let Ticket::Probe(probe) = ticket {
            self.router.probed(probe, ok, now);
        } else if matches!(ticket, Ticket::Receipt) {
            let repeated = self.last_receipt.is_some_and(|(n, _)| n == self.rx.accepted);
            self.last_receipt = Some((self.rx.accepted, route));
            if ok {
                self.rx.receipt_via = None;
                // 重发大包的每一块都能触发补确认，但不必逐片回包。
                self.ack_after = now + Duration::from_millis(if repeated { 25 } else { 1 });
            }
        } else if matches!(ticket, Ticket::Blocked) {
            self.last_blocked = Some((self.rx.accepted + 1, route));
            if ok {
                self.blocked_after = now + Duration::from_millis(500);
            }
        }
    }
}

/// 只有一笔未反馈的本地操作。主循环须在 poll 后立即反馈；操作间不能 await 或切换房间。
#[derive(Default)]
pub(crate) struct Pairs {
    links: Vec<Link>,
    next: usize,
    pending: Option<Pending>,
    budget: ProbeBudget,
    unknown: PacketCount,
}

impl Pairs {
    fn link(&mut self, id: u64) -> Option<&mut Link> {
        self.links.iter_mut().find(|p| p.remote.client_id == id)
    }

    pub fn bind(&mut self, local: Peer, remote: Peer) -> bool {
        if local.client_id == remote.client_id
            || local.steam_id == remote.steam_id
            || [&local, &remote].iter().any(|p| p.client_id == 0 || p.steam_id == 0 || p.epoch == 0)
        {
            return false;
        }
        let id = remote.client_id;
        if let Some(link) = self.link(id) {
            if link.local == local && link.remote == remote {
                return link.failure.is_none();
            }
            self.remove(id);
        }
        if self.links.len() >= 3 {
            return false;
        }
        self.links.push(Link::new(local, remote));
        true
    }

    pub fn remove(&mut self, id: u64) {
        if self.pending.as_ref().is_some_and(|p| p.member() == id) {
            self.pending = None;
        }
        if let Some(i) = self.links.iter().position(|p| p.remote.client_id == id) {
            let retired = self.links.remove(i).tx.pending();
            self.unknown.packets += retired.packets;
            self.unknown.bytes += retired.bytes;
        }
    }

    pub fn clear(&mut self) {
        while let Some(link) = self.links.last() {
            self.remove(link.remote.client_id);
        }
    }

    pub fn take_unknown(&mut self) -> PacketCount {
        std::mem::take(&mut self.unknown)
    }

    pub fn paths(&mut self, id: u64, relay: Option<u64>, direct: Option<u64>) {
        if let Some(link) = self.link(id) {
            link.paths(relay, direct, Instant::now());
        }
    }

    pub fn send(&mut self, id: u64, packet: Packet) -> bool {
        self.link(id).is_some_and(|p| p.send(packet, Instant::now()))
    }

    pub fn recv(&mut self, id: u64, route: Route, bytes: &[u8]) {
        if let Some(link) = self.link(id) {
            link.recv(route, bytes, Instant::now());
        }
    }

    pub fn fail(&mut self, id: u64) {
        if let Some(link) = self.link(id) {
            link.stop(Reason::Rejected);
        }
    }

    pub fn tick(&mut self) {
        let now = Instant::now();
        for link in &mut self.links {
            link.tick(now);
        }
    }

    pub fn poll(&mut self) -> Option<Action> {
        if self.pending.is_some() {
            return None;
        }
        let now = Instant::now();
        for _ in 0..self.links.len() {
            self.next %= self.links.len();
            let current = self.next;
            self.next += 1;
            if let Some((action, pending)) = self.links[current].poll(now, &mut self.budget) {
                self.pending = pending;
                return Some(action);
            }
        }
        None
    }

    pub fn submitted(&mut self, queued: bool) {
        if let Some(Pending::Write(id, route, kind, bytes, proof)) = self.pending.take()
            && let Some(link) = self.link(id)
        {
            if !queued {
                proof.cancel();
            }
            link.submitted(route, kind, bytes, queued, Instant::now());
        }
    }

    pub fn admitted(&mut self, result: Acceptance) {
        if let Some(Pending::Admit(id, fragment)) = self.pending.take()
            && let Some(link) = self.link(id)
            && let Err(reason) = link.rx.admitted(fragment, result, Instant::now())
        {
            link.stop(reason);
        }
    }

    pub fn snapshot(&self) -> Vec<PairSnapshot> {
        let now = Instant::now();
        self.links.iter().map(|p| p.summary(now)).collect()
    }
}
