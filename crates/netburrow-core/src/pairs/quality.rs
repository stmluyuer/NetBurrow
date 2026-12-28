//! 同对、同窗、同尺寸、原路回显。回执可以走另一条路，但绝不当作 RTT 样本。
use super::{Path, Reason, Route, elapsed_ms, tx::Sender};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(5);
const HISTORY: Duration = Duration::from_secs(10);
const FRESH: Duration = Duration::from_secs(4);
const PROBE_TTL: Duration = Duration::from_millis(300);
const MAX_PADDING: usize = 2048;

#[derive(Clone, Copy)]
pub(super) struct Probe {
    pub route: Route,
    pub nonce: u64,
    pub padding: u16,
    pub reply: bool,
    queued_at: Instant,
    /// None 为保活/故障探测，Some 表示同期比较及采样时本方向是否有游戏负载。
    measuring: Option<bool>,
}

struct Attempt {
    nonce: u64,
    padding: u16,
    sent: Instant,
    queued: bool,
    reply: Option<Instant>,
    measuring: Option<bool>,
}

impl Attempt {
    fn elapsed(&self) -> Option<u64> {
        self.reply.map(|end| elapsed_ms(end, self.sent))
    }
}

struct Load {
    start: Instant,
    peak: usize,
    bytes: usize,
}

#[derive(Default)]
struct History {
    attempts: VecDeque<Attempt>,
    // 只记正向游戏提交，反向游戏、回执和空闲探测都不计入负载。
    load: VecDeque<Load>,
    last_echo: Option<Instant>,
    blocked_since: Option<Instant>,
    rejected_at: Option<Instant>,
    congestion_at: Option<Instant>,
    stalled_at: Option<Instant>,
    rejects: u64,
    failures: u64,
    issued: u64,
}

impl History {
    fn record(&mut self, task: Probe, ok: bool, now: Instant) {
        self.issued += 1;
        self.attempts.push_back(Attempt {
            sent: now,
            nonce: task.nonce,
            padding: task.padding,
            queued: ok,
            reply: None,
            measuring: task.measuring,
        });
        if self.attempts.len() > 20 && self.attempts.pop_front().is_some_and(|x| x.reply.is_none()) {
            self.failures += 1;
        }
    }

    fn echo(&mut self, nonce: u64, padding: u16, now: Instant) {
        if let Some(request) = self.attempts.iter_mut().find(|p| {
            p.nonce == nonce
                && p.padding == padding
                && p.queued
                && p.reply.is_none()
                && now.saturating_duration_since(p.sent) < FRESH
        }) {
            request.reply = Some(now);
        }
    }

    fn submission(&mut self, ok: bool, bytes: usize, now: Instant) {
        if ok {
            if self.load.back().is_none_or(|v| elapsed_ms(now, v.start) >= 200) {
                if self.load.len() >= 6 {
                    self.load.pop_front();
                }
                self.load.push_back(Load { start: now, peak: 0, bytes: 0 });
            }
            let bucket = self.load.back_mut().unwrap();
            bucket.bytes += bytes;
            bucket.peak = bucket.peak.max(bytes);
            self.blocked_since = None;
            return;
        }
        // 只认连续被拒绝的提交。一帧碰上队列满，或中途已经没了业务量，
        // 都不能在数秒后被当成持续积压。
        if self.rejected_at.is_none_or(|last| elapsed_ms(now, last) > 250) {
            self.blocked_since = Some(now);
        }
        if elapsed_ms(now, *self.blocked_since.get_or_insert(now)) >= 250 {
            self.congestion_at = Some(now);
        }
        self.rejects += 1;
        self.rejected_at = Some(now);
    }

    fn activity(&self, now: Instant, pending: Option<usize>) -> (Option<usize>, bool) {
        let mut bytes = 0;
        let mut peak = pending;
        for bucket in self.load.iter().rev().take_while(|v| elapsed_ms(now, v.start) <= 1200) {
            bytes += bucket.bytes;
            peak = peak.max(Some(bucket.peak));
        }
        // 约一秒内持续的大流量或单片远大于探测上限时，对空载备用路的少量
        // 填充不足以代表该工作量。宁可放弃这次软切换，也不复制大包去压测队友。
        let heavy = bytes > 16 * MAX_PADDING || peak.is_some_and(|size| size > 2 * MAX_PADDING);
        (peak, heavy)
    }

    fn blocked(&self, now: Instant) -> bool {
        self.blocked_since.is_some_and(|at| elapsed_ms(now, at) >= 1200)
            && self.rejected_at.is_some_and(|at| elapsed_ms(now, at) <= 250)
    }

    /// 候选必须在本轮问题发生后，且在自身最近一次拥堵之后有连续新回显。
    /// 忽略刚发出还没到超时的在途样本，但不越过一次已知漏回去找更早的成绩。
    fn healthy(&self, now: Instant, since: Instant) -> bool {
        let after = since.max(self.rejected_at.max(self.stalled_at).unwrap_or(since));
        let mut good = 0;
        for sample in self.attempts.iter().rev() {
            if sample.sent < after || now.saturating_duration_since(sample.sent) >= FRESH {
                break;
            }
            if !sample.queued {
                break;
            }
            match sample.elapsed() {
                Some(ms) if ms < 1000 => good += 1,
                None if elapsed_ms(now, sample.sent) < 1000 => continue,
                _ => break,
            }
            if good >= 2 {
                return true;
            }
        }
        false
    }

    fn missed(&self, now: Instant, since: Instant) -> usize {
        self.attempts
            .iter()
            .rev()
            .take_while(|item| item.sent >= since && item.reply.is_none())
            .filter(|item| !item.queued || elapsed_ms(now, item.sent) >= 1000)
            .count()
    }

    fn median(&self, now: Instant) -> Option<u64> {
        let mut times: Vec<_> = self
            .attempts
            .iter()
            .rev()
            .take_while(|item| now.saturating_duration_since(item.sent) <= HISTORY)
            .filter_map(Attempt::elapsed)
            .collect();
        if times.is_empty() {
            return None;
        }
        times.sort_unstable();
        Some(times[times.len() / 2])
    }

    fn last_success(&self) -> Option<Instant> {
        self.attempts.iter().filter_map(|p| p.reply).max()
    }

    fn failed(&self, now: Instant) -> u64 {
        self.failures
            + self
                .attempts
                .iter()
                .filter(|p| p.reply.is_none() && (!p.queued || now.saturating_duration_since(p.sent) >= FRESH))
                .count() as u64
    }
}

struct Score {
    median: u64,
    tail: u64,
    jitter: u64,
    missed: usize,
    blocked: bool,
}

impl Score {
    fn from_attempts(attempts: &[&Attempt], blocked: bool) -> Option<Self> {
        let mut samples: Vec<_> = attempts.iter().filter_map(|a| a.elapsed()).collect();
        if samples.len() < 3 {
            return None;
        }
        samples.sort_unstable();
        let tail = samples[samples.len() - 1];
        Some(Self {
            median: samples[samples.len() / 2],
            tail,
            jitter: tail - samples[0],
            missed: attempts.len() - samples.len(),
            blocked,
        })
    }

    fn improvement(&self, candidate: &Self) -> Option<Reason> {
        if candidate.blocked || candidate.missed != 0 {
            return None;
        }
        // 先排除卡顿、漏回和本机提交积压，再考虑典型耗时。空闲心跳没有资格参与。
        if (self.blocked || self.missed > candidate.missed) && candidate.tail <= self.tail.max(150) {
            return Some(Reason::Steadier);
        }
        if self.jitter >= 60 && candidate.jitter * 2 < self.jitter && candidate.tail + 25 <= self.tail {
            return Some(Reason::Steadier);
        }
        let threshold = self.median.div_ceil(5).clamp(3, 10);
        (candidate.median + threshold <= self.median
            && candidate.tail <= self.tail + 3
            && candidate.jitter <= self.jitter + 5)
            .then_some(Reason::Faster)
    }
}

struct Cycle {
    start: Instant,
    sent: u8,
    loaded: bool,
    heavy: bool,
    won_with_load: Option<bool>,
}

impl Cycle {
    fn new(start: Instant) -> Self {
        Self { start, sent: 0, loaded: false, heavy: false, won_with_load: None }
    }
}

pub(super) struct Router {
    routes: [Option<Route>; 2],
    evidence: [History; 2],
    pub selected: Option<Route>,
    pub previous: Option<Path>,
    pub changed: Option<Instant>,
    pub reason: Reason,
    pub switch_reason: Option<Reason>,
    pub switches: u64,
    pub first_ack_ms: Option<u64>,
    pub restored_ms: Option<u64>,
    outage: Option<Instant>,
    changes: VecDeque<Instant>,
    cooling: Instant,
    stable_only: bool,
    compare_after: Instant,
    cycle: Option<Cycle>,
    next_probe: Instant,
    offset: Duration,
    nonce: u64,
    waiting: VecDeque<Probe>,
    selected_since: Instant,
    distress_since: Option<Instant>,
    /// 同一轮连续停滞最多自动改道一次，直至新出口确实恢复进展。
    stall_switch: Option<Instant>,
}

impl Router {
    pub fn new(peer: u64, now: Instant) -> Self {
        let offset = Duration::from_millis(peer.wrapping_mul(149) % 400);
        Self {
            routes: [None, None],
            evidence: Default::default(),
            selected: None,
            previous: None,
            changed: None,
            reason: Reason::Unavailable,
            switch_reason: None,
            switches: 0,
            first_ack_ms: None,
            restored_ms: None,
            outage: None,
            changes: VecDeque::new(),
            cooling: now,
            stable_only: false,
            compare_after: now,
            cycle: None,
            next_probe: now + offset,
            offset,
            nonce: 0,
            waiting: VecDeque::new(),
            selected_since: now,
            distress_since: None,
            stall_switch: None,
        }
    }

    pub fn valid(&self, route: Route) -> bool {
        self.routes[route.index()] == Some(route)
    }

    /// 回执与关系终止通知不必追随本机游戏方向选路，但不能借旧代次回包。
    pub fn feedback_path(&self, preferred: Option<Route>, previous: Option<Route>) -> Option<Route> {
        let first = preferred.filter(|r| self.valid(*r)).or(self.selected)?;
        if previous == Some(first) { self.routes[1 - first.index()].or(Some(first)) } else { Some(first) }
    }

    pub fn generation(&self, path: Path) -> Option<u64> {
        self.routes[path.index()].map(|r| match r {
            Route::Relay(n) | Route::Direct(n) => n,
        })
    }

    pub fn rtt(&self, path: Path, now: Instant) -> Option<u64> {
        self.evidence[path.index()].median(now)
    }

    pub fn counters(&self, path: Path, now: Instant) -> (u64, u64, u64, Option<Instant>) {
        let stats = &self.evidence[path.index()];
        (stats.issued, stats.failed(now), stats.rejects, stats.last_success())
    }

    pub fn ack(&mut self, route: Route, stalled: bool, now: Instant) {
        if stalled {
            self.evidence[route.index()].stalled_at = Some(now);
            if self.selected == Some(route) {
                self.compare_after = now;
            }
        }
        if let Some(at) = self.changed {
            self.first_ack_ms.get_or_insert(elapsed_ms(now, at));
        }
    }

    pub fn paths(&mut self, relay: Option<u64>, direct: Option<u64>, now: Instant) {
        let next = [relay.map(Route::Relay), direct.map(Route::Direct)];
        if self.routes == next {
            return;
        }
        for (index, route) in next.iter().enumerate() {
            if *route != self.routes[index] {
                self.evidence[index] = History::default();
            }
        }
        self.routes = next;
        self.waiting.retain(|task| next[task.route.index()] == Some(task.route));
        self.cycle = None;
        self.compare_after = now;
        self.next_probe = now + self.offset;
        if self.selected.is_some_and(|r| self.valid(r)) {
            if next.iter().any(Option::is_none) {
                self.reason = Reason::Only;
            }
            return;
        }
        let old = self.selected;
        // 明确失效优先于冷却。首次有中继就直接开放，不等候候选路径。
        let choice = old.and_then(|r| next[r.index()]).or(next[0]).or(next[1]);
        let reason = match (old, choice) {
            (_, None) => Reason::Unavailable,
            (None, Some(next)) if self.outage.is_some() => {
                if self.previous == Some(next.path()) { Reason::Rebuilt } else { Reason::Lost }
            }
            (None, Some(_)) => Reason::Only,
            (Some(a), Some(b)) if a.index() == b.index() => Reason::Rebuilt,
            _ => Reason::Lost,
        };
        self.choose(choice, reason, now);
    }

    fn choose(&mut self, next: Option<Route>, reason: Reason, now: Instant) {
        let old = self.selected.map(Route::path);
        self.selected = next;
        self.selected_since = now;
        self.distress_since = None;
        for stats in &mut self.evidence {
            stats.blocked_since = None;
        }
        self.reason = reason;
        self.cycle = None;
        if let Some(old) = old {
            self.previous = Some(old);
        }
        // 失去最后一路与可信路径恢复是两次事件。恢复时不能继续显示“暂无路径”，
        // 也不把等待路径开放的时间混进恢复后的首个接纳进展。
        if old.is_some() || self.outage.is_some() {
            self.switch_reason = Some(reason);
            self.changed = Some(now);
            self.first_ack_ms = None;
            self.restored_ms = match next {
                Some(_) => Some(self.outage.take().map_or(0, |at| elapsed_ms(now, at))),
                None => {
                    self.outage = Some(now);
                    None
                }
            };
        }
        if next.is_some_and(|new| self.previous.is_some_and(|old| old != new.path())) {
            self.switches += 1;
            self.changes.retain(|&at| elapsed_ms(now, at) < 180_000);
            self.changes.push_back(now);
            if self.changes.len() >= 4 {
                self.stable_only = true;
                self.changes.pop_front();
            }
            self.cooling = now + Duration::from_secs(30 << self.changes.len().saturating_sub(1));
            self.compare_after = self.cooling;
        }
    }

    pub fn data_queued(&mut self, route: Route, ok: bool, bytes: usize, now: Instant) {
        self.evidence[route.index()].submission(ok, bytes, now);
    }

    pub fn receive(&mut self, route: Route, nonce: u64, padding: u16, reply: bool, now: Instant) {
        let stats = &mut self.evidence[route.index()];
        if reply {
            stats.echo(nonce, padding, now);
        } else if self.waiting.len() < 8 && stats.last_echo.is_none_or(|at| elapsed_ms(now, at) >= 150) {
            stats.last_echo = Some(now);
            self.waiting.push_back(Probe {
                route, nonce, padding, reply: true, queued_at: now, measuring: None,
            });
        }
    }

    pub fn next(&mut self, now: Instant) -> Option<Probe> {
        while let Some(task) = self.waiting.pop_front() {
            if self.valid(task.route) && now.saturating_duration_since(task.queued_at) <= PROBE_TTL {
                return Some(task);
            }
            self.probed(task, false, now);
        }
        None
    }

    pub fn probed(&mut self, task: Probe, ok: bool, now: Instant) {
        if !task.reply && self.valid(task.route) {
            self.evidence[task.route.index()].record(task, ok, now);
        }
    }

    fn sample(&mut self, now: Instant, size: usize, measuring: Option<bool>) {
        self.nonce = self.nonce.wrapping_add(1).max(1);
        // 不取游戏内容。两条路线同时发送等长填充，限制探测对其他成员的干扰。
        let padding = size.clamp(64, MAX_PADDING) as u16;
        for route in self.routes.into_iter().flatten() {
            let task = Probe { route, nonce: self.nonce, padding, reply: false, queued_at: now, measuring };
            if self.waiting.len() < 8 {
                self.waiting.push_back(task);
            } else {
                self.probed(task, false, now);
            }
        }
    }

    fn compare(&self, active: usize, cycle: &Cycle) -> Option<Reason> {
        if cycle.heavy {
            return None;
        }
        let start = cycle.start;
        let current = &self.evidence[active];
        let other = &self.evidence[1 - active];
        let mut left = Vec::new();
        let mut right = Vec::new();
        for item in current.attempts.iter().filter(|s| {
            s.sent >= start && s.measuring == Some(cycle.loaded)
        }) {
            if let Some(pair) = other.attempts.iter().find(|s| {
                s.sent >= start
                    && s.measuring == item.measuring
                    && s.nonce == item.nonce
                    && s.padding == item.padding
                    && elapsed_ms(s.sent.max(item.sent), s.sent.min(item.sent)) <= 100
            }) {
                left.push(item);
                right.push(pair);
            }
        }
        let delayed = |h: &History| h.congestion_at.max(h.stalled_at).is_some_and(|t| t >= start);
        let a = Score::from_attempts(&left, delayed(current))?;
        let b = Score::from_attempts(&right, delayed(other))?;
        a.improvement(&b)
    }

    pub fn tick(&mut self, tx: &Sender, now: Instant) {
        let Some(active) = self.selected else {
            return;
        };
        let index = active.index();
        let alternative = self.routes[1 - index];
        let stats = &self.evidence[index];
        let (load, heavy) = stats.activity(now, tx.demand());
        let peer_wait = tx.pressure(now, active);
        let busy = stats.blocked(now);
        let misses = stats.missed(now, tx.last_ack.unwrap_or(self.selected_since).max(self.selected_since));
        let last_tx = tx.writes.counts().data_at[index];
        let in_use = tx.has_data() || last_tx.is_some_and(|at| {
            at >= self.selected_since && tx.last_ack.is_none_or(|ack| at > ack) && elapsed_ms(now, at) <= 3000
        });
        // 对端 IPC 暂缓、可靠累计确认仍推进或缺口仍在写新片时，单靠漏回探测或
        // 队列压力不能判定路径死亡；正常同期质量比较仍可继续。
        let under_load = !tx.waiting_ipc(now)
            && !tx.progressing(active, now, self.selected_since)
            && (peer_wait || (in_use && (busy || misses > 0)));
        let hard = (in_use && (busy || misses >= 3))
            || (peer_wait && tx.oldest().is_some_and(|head| elapsed_ms(now, head) >= 3000));
        if let Some(at) = self.stall_switch {
            let since = at.max(self.selected_since);
            let moved = last_tx.is_some_and(|t| t > since)
                && (tx.oldest().is_none() || tx.last_ack.is_some_and(|t| t > since));
            let drained = !tx.has_data() && now.saturating_duration_since(since) >= FRESH;
            if !under_load && (moved || drained) && stats.healthy(now, since) {
                self.stall_switch = None;
            }
        }
        let new_distress = under_load && self.distress_since.is_none();
        if under_load {
            let since = *self.distress_since.get_or_insert(now);
            if hard
                && self.stall_switch.is_none()
                && alternative.is_some()
                && self.evidence[1 - index].healthy(now, since)
            {
                self.stall_switch = Some(now);
                self.choose(alternative, Reason::Stalled, now);
                return;
            }
        } else {
            self.distress_since = None;
        }
        if alternative.is_some()
            && self.stall_switch.is_none()
            && self.cycle.is_none()
            && now >= self.cooling
            && !self.stable_only
            && (now >= self.compare_after || new_distress)
        {
            self.cycle = Some(Cycle::new(now + self.offset));
        }

        if let Some(mut cycle) = self.cycle.take() {
            cycle.loaded |= load.is_some();
            cycle.heavy |= heavy;
            if now.saturating_duration_since(cycle.start) >= WINDOW {
                // 只有开局无流量时才允许用两组同窗空闲探测作初选。游戏开始后
                // 至少要有三组正向带负载样本，且不能把前一空闲窗算作首胜。
                let comparable = cycle.loaded || tx.logical.packets == 0;
                let improvement = if comparable { self.compare(index, &cycle) } else { None };
                if let Some(reason) = improvement {
                    if cycle.won_with_load == Some(cycle.loaded) {
                        self.choose(alternative, reason, now);
                        return;
                    }
                    cycle.won_with_load = Some(cycle.loaded);
                } else {
                    self.reason = Reason::Keep;
                    self.compare_after = now + Duration::from_secs(20);
                    self.next_probe = now + self.offset;
                    return;
                }
                cycle.sent = 0;
                cycle.start = now;
                cycle.loaded = load.is_some();
                cycle.heavy = heavy;
            }
            self.reason = Reason::Comparing;
            if cycle.sent < 4 && now >= cycle.start + Duration::from_secs(cycle.sent as u64) {
                // 跳过睡眠或调度暂停的时隙，不追发探测。
                cycle.sent = (now.saturating_duration_since(cycle.start).as_secs() + 1).min(4) as u8;
                self.sample(now, load.unwrap_or(64), Some(load.is_some()));
            }
            self.cycle = Some(cycle);
        } else {
            if alternative.is_some() && (now < self.cooling || self.stable_only || self.stall_switch.is_some())
            {
                self.reason = Reason::Cooling;
            }
            // 换线后做一小组复测，不能拿四秒前的旧回包解锁下一次自动改道。
            let verifying = self.stall_switch.is_some_and(|at| elapsed_ms(now, at) % 12_000 < 3000);
            let urgent = self.distress_since.is_some_and(|at| elapsed_ms(now, at) % 12_000 < 3000);
            let interval = if urgent || verifying { Duration::from_millis(600) } else { Duration::from_secs(4) };
            if now >= self.next_probe {
                self.sample(now, if under_load { load.unwrap_or(64) } else { 64 }, None);
                self.next_probe = now + interval;
            } else if urgent || verifying {
                self.next_probe = self.next_probe.min(now + interval);
            }
        }
    }
}
