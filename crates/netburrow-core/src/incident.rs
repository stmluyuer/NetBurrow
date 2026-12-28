//! 原版联机的本机现场。实时趋势按连接分段，现场则跨过同一次中断和追赶。
use crate::{IoSample, PacketCount, Phase, Snapshot, TransferMetrics, text, text_format};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

const LIVE: Duration = Duration::from_secs(60);
const BEFORE: Duration = Duration::from_secs(12);
const AFTER: Duration = Duration::from_secs(8);
const MERGE: Duration = Duration::from_secs(3);
const GAP: Duration = Duration::from_secs(2);
// 正常每秒一个点，另有中断前即时点。超长事件保住开始和末尾，汇总不丢中段。
const MAX_EVENT_POINTS: usize = 176;

#[derive(Clone, Copy, Debug)]
pub enum RecoveryReason {
    Closed,
    Read,
    Write,
    Heartbeat,
}

#[derive(Clone, Copy, Debug)]
pub enum RecoveryEnd {
    Cancelled,
    Exhausted,
    Failed,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RecoveryTimeline {
    start: Option<Instant>,
    previous_pong: Option<Instant>,
    reason: Option<RecoveryReason>,
    first_reply: Option<Instant>,
    last_reply: Option<Instant>,
    first_wait: Option<Instant>,
    waiting_since: Option<Instant>,
    wait_total: Duration,
    waits: u64,
    lost_since: Option<Instant>,
    lost_total: Duration,
    losses: u64,
    confirmed: Option<Instant>,
    rejoined: bool,
    discarded: Option<(u64, u64, u64, u64)>,
    pong: Option<Instant>,
    incoming: Option<Instant>,
    consumed: Option<(Instant, Instant)>,
    terminal: Option<(Instant, RecoveryEnd)>,
    previous_game: bool,
}

impl RecoveryTimeline {
    fn active(&self) -> bool {
        self.start.is_some() && self.pong.is_none() && self.terminal.is_none()
    }

    pub fn waiting_for_release(&self) -> bool {
        self.active() && self.waiting_since.is_some()
    }

    pub fn awaiting_pong(&self) -> bool {
        self.active() && self.confirmed.is_some()
    }

    pub(crate) fn recently_restored(&self, now: Instant) -> bool {
        self.restored_at().is_some_and(|at| now.saturating_duration_since(at) <= AFTER)
    }

    pub(crate) fn restored_at(&self) -> Option<Instant> {
        self.pong.filter(|_| !self.previous_game)
    }

    pub(crate) fn reachable(&mut self, now: Instant) {
        if !self.active() { return; }
        self.first_reply.get_or_insert(now);
        self.last_reply = Some(now);
        if let Some(lost) = self.lost_since.take() {
            self.lost_total += now.saturating_duration_since(lost);
        }
    }

    pub(crate) fn waiting(&mut self, now: Instant) {
        if !self.active() { return; }
        self.reachable(now);
        self.waiting_since.get_or_insert(now);
        self.first_wait.get_or_insert(now);
        self.waits += 1;
    }

    pub(crate) fn rejected(&mut self, now: Instant) {
        self.close_wait(self.last_reply.unwrap_or(now));
        self.reachable(now);
    }

    fn close_wait(&mut self, end: Instant) {
        if let Some(at) = self.waiting_since.take() {
            self.wait_total += end.saturating_duration_since(at);
        }
    }

    pub(crate) fn unreachable(&mut self, now: Instant) {
        if !self.active() || self.lost_since.is_some() { return; }
        let Some(last) = self.last_reply else { return; };
        // 只把连续有效答复之间的时段算作交接等待。超时之前也可能已经失联。
        self.close_wait(last);
        self.lost_since = Some(last.min(now));
        self.losses += 1;
    }

    pub(crate) fn confirmed(&mut self, now: Instant, rejoined: bool) {
        if !self.active() { return; }
        self.close_wait(if rejoined { self.last_reply.unwrap_or(now) } else { now });
        self.reachable(now);
        self.confirmed = Some(now);
        self.rejoined = rejoined;
    }

    pub(crate) fn discarded_on_rejoin(&mut self, retained_frames: u64, retained_bytes: u64,
        queued_packets: u64, queued_bytes: u64)
    {
        self.discarded = Some((retained_frames, retained_bytes, queued_packets, queued_bytes));
    }

    pub(crate) fn round_trip(&mut self, now: Instant) {
        if self.awaiting_pong() { self.pong = Some(now); }
    }

    pub(crate) fn game_packet(&mut self, now: Instant) {
        if !self.previous_game && self.confirmed.is_some_and(|at| now >= at) && self.terminal.is_none() {
            self.incoming.get_or_insert(now);
        }
    }

    pub(crate) fn game_consumed(&mut self, previous_report_at: Instant, now: Instant) {
        if !self.previous_game && self.confirmed.is_some_and(|at| previous_report_at >= at)
            && self.terminal.is_none() && now > previous_report_at
        {
            self.consumed.get_or_insert((previous_report_at, now));
        }
    }

    pub(crate) fn finish(&mut self, now: Instant, outcome: RecoveryEnd) {
        if !self.active() { return; }
        self.close_wait(self.last_reply.unwrap_or(now));
        self.terminal = Some((now, outcome));
    }

    fn describe(&self, now: Instant) -> Vec<String> {
        let Some(start) = self.start else { return Vec::new(); };
        let reason = match self.reason {
            Some(RecoveryReason::Closed) => text!("连接关闭", "Connection closed"),
            Some(RecoveryReason::Read) => text!("读取失败", "Read failed"),
            Some(RecoveryReason::Write) => text!("写入失败", "Write failed"),
            Some(RecoveryReason::Heartbeat) => text!("心跳超时", "Heartbeat timeout"),
            None => text!("未提供", "Unavailable"),
        };
        let outcome = match self.terminal {
            Some((_, RecoveryEnd::Cancelled)) => text!("已取消", "Cancelled"),
            Some((_, RecoveryEnd::Exhausted)) => text!("恢复时间已用尽", "Recovery budget exhausted"),
            Some((_, RecoveryEnd::Failed)) => text!("恢复失败", "Recovery failed"),
            None if self.waiting_for_release() => text!("正在等待旧连接释放", "Waiting for the old connection"),
            None if self.awaiting_pong() => text!("已收到确认，等待新往返", "Confirmed; waiting for a new round trip"),
            None if self.pong.is_none() => text!("尚未结束", "In progress"),
            None if self.rejoined => text!("已重新入组", "Rejoined"),
            None => text!("已恢复原会话", "Original session resumed"),
        };
        let end = self.pong.or(self.terminal.map(|v| v.0)).unwrap_or(now);
        let total = end.saturating_duration_since(start).as_millis();
        let detection = span(self.previous_pong, self.start);
        let first = span(self.start, self.first_reply);
        let mut lines = vec![
            text_format!("{reason} · {outcome} · 总计 {total} ms",
                "{reason} · {outcome} · Total {total} ms"),
            text_format!("上次往返至发现中断：{detection}；进入恢复至首次答复：{first}",
                "Last round trip to detection: {detection}; recovery to first reply: {first}"),
        ];
        if let Some(at) = self.first_wait {
            let since = at.saturating_duration_since(start).as_millis();
            let waiting = self.waiting_since.zip(self.last_reply)
                .map_or(Duration::ZERO, |(a, b)| b.saturating_duration_since(a));
            let ms = (self.wait_total + waiting).as_millis();
            let n = self.waits;
            lines.push(text_format!(
                "首次等待答复 +{since} ms · 共 {n} 次 · 可确认的交接等待 {ms} ms",
                "First wait reply +{since} ms · {n} replies · Observed handoff wait {ms} ms"
            ));
        } else if self.confirmed.is_some() {
            lines.push(text!("未经过等待答复。", "No wait reply before confirmation.").into());
        }
        if self.losses > 0 {
            let n = self.losses;
            let lost = self.lost_total + self.lost_since.map_or(Duration::ZERO, |at| end.saturating_duration_since(at));
            let ms = lost.as_millis();
            lines.push(text_format!("答复后再次失联 {n} 次，答复空窗 {ms} ms（未计入交接等待）",
                "Contact lost again {n} times; reply gaps {ms} ms (excluded from handoff wait)"));
        }
        if let Some(confirmation) = self.confirmed {
            let kind = if self.rejoined { text!("重新入组", "Rejoin") } else { text!("原会话恢复", "Resume") };
            let at = confirmation.saturating_duration_since(start).as_millis();
            let pong = span(self.confirmed, self.pong);
            let incoming = span(self.confirmed, self.incoming);
            let consumed = self.consumed.map_or_else(|| text!("暂无样本", "No sample").into(),
                |(a, b)| format!("{}–{} ms", a.duration_since(confirmation).as_millis(), b.duration_since(confirmation).as_millis()));
            lines.push(text_format!("{kind}确认 +{at} ms · 确认后首次往返：{pong} · 来包：{incoming} · 观察到取包：{consumed}",
                "{kind} confirmed +{at} ms · First round trip after confirmation: {pong} · Incoming: {incoming} · Read observed: {consumed}"));
        }
        if let Some((frames, retained, packets, queued)) = self.discarded {
            lines.push(text_format!(
                "重新入组清理旧记录：可靠内帧（含控制）{frames} 帧 / {retained} B · 未发游戏数据 {packets} 包 / {queued} B",
                "Cleared on rejoin: {frames} reliable inner frames including control / {retained} B · Unsent game traffic {packets} pkt / {queued} B"
            ));
        }
        lines
    }
}

fn span(from: Option<Instant>, to: Option<Instant>) -> String {
    from.zip(to).and_then(|(a, b)| b.checked_duration_since(a))
        .map_or_else(|| text!("暂无样本", "No sample").into(), |d| format!("{} ms", d.as_millis()))
}

#[derive(Clone, Copy, Debug)]
enum Cause {
    Relay,
    PairRoute,
    PairWait,
    PairFailed,
    Unknown,
    Ipc,
    NetworkQueue,
    NetworkWrite,
    Acknowledgement,
    IpcQueue,
    IpcWrite,
    Rejected,
    UdpBusy,
    Hook,
    HookDrop,
    Loop,
    Lock,
}

impl Cause {
    fn label(self) -> &'static str {
        match self {
            Self::Relay => text!("服务器连接中断", "Relay connection interrupted"),
            Self::PairRoute => text!("成员路径中断或持续无进展", "Peer path interrupted or stalled"),
            Self::PairWait => text!("逐对交付等待接纳确认", "Awaiting peer admission"),
            Self::PairFailed => text!("成员可靠交付已隔离", "Reliable peer delivery isolated"),
            Self::Unknown => text!("旧关系存在未确认消息", "Unconfirmed messages from a previous binding"),
            Self::Ipc => text!("本机游戏通信中断", "Local game link interrupted"),
            Self::NetworkQueue => text!("网络队列等待", "Network queue delay"),
            Self::NetworkWrite => text!("TCP 写入等待", "TCP write delay"),
            Self::Acknowledgement => text!("可靠记录等待确认", "Waiting for acknowledgement"),
            Self::IpcQueue => text!("本机交接排队", "Local handoff queue delay"),
            Self::IpcWrite => text!("本机交接写入等待", "Local handoff write delay"),
            Self::Rejected => text!("队列容量不足", "Queue admission refused"),
            Self::UdpBusy => text!("UDP 发送缓冲忙", "UDP send buffer busy"),
            Self::Hook => text!("游戏有待读数据，未观察到取包", "Pending data with no game read observed"),
            Self::HookDrop => text!("游戏接入端拒收或丢弃", "Local game rejection or drop"),
            Self::Loop => text!("网络循环唤醒延迟", "Network loop delay"),
            Self::Lock => text!("共享状态锁等待", "Shared state lock delay"),
        }
    }
}

// 不留存 HookHealth / PeerInfo 原对象：它们含有 Steam 身份和自由文本。
#[derive(Debug)]
struct HookSample {
    at: Instant,
    accepted: u64,
    rejected: u64,
    read: u64,
    dropped: u64,
    queued: u32,
    oldest_ms: u32,
}

#[derive(Debug)]
struct MemberSample {
    id: u64,
    pair: Option<crate::pairs::PairSnapshot>,
    route: Option<(crate::RouteKind, bool, bool)>,
    status_at: Option<Instant>,
    incoming: Option<[(u64, u64); 2]>,
    probe_ms: Option<u64>,
    probe_timeout: Option<bool>,
    // 两个可靠性等级分别计数；只记录临时编号、缺号、乱序、重复。
    sequence: Option<[(u64, u64, u64); 2]>,
    hook: Option<(u64, u64, u32, u64)>,
}

#[derive(Debug)]
struct Observation {
    at: Instant,
    boundary: bool,
    phase: Phase,
    relay: bool,
    ipc: bool,
    pong: Option<Instant>,
    rtt: Option<u64>,
    hook_at: Option<Instant>,
    hook: Option<HookSample>,
    members: Vec<MemberSample>,
    metrics: TransferMetrics,
}

impl Observation {
    fn take(s: &Snapshot, at: Instant, explicit: Option<Cause>) -> Self {
        let fresh = s.current_hook_health(at);
        let members = s.peers.iter().filter(|p| !p.is_self).take(32).map(|p| {
            let path = s.path_diagnostics.peers.iter().find(|d| p.ready && d.member == p.client_id);
            let incoming = path.map(|d| [(d.tcp_in.packets, d.tcp_in.bytes), (d.udp_in.packets, d.udp_in.bytes)]);
            let path = path.filter(|d| d.supported && s.path_diagnostics.relay_supported);
            // 断路期间绑定仍在，Hook 可能还在消费断路前积下的包，不能因路径未就绪删掉读数。
            let hook = fresh.and_then(|h| h.peers.iter().find(|h|
                p.game_epoch != 0 && h.peer == p.steam_id && h.epoch == p.game_epoch));
            let mut pair = s.pairs.iter().find(|pair| pair.member == p.client_id).cloned();
            if let Some(pair) = &mut pair {
                // 路径代次仅用于内存曲线断开；现场只保留匿名席位和本机观测。
                pair.direct_generation = None;
                pair.relay_generation = None;
            }
            MemberSample {
                id: p.client_id, pair, status_at: p.status_updated, incoming,
                route: s.routes.iter().find(|r| r.client_id == p.client_id)
                    .map(|r| (r.kind, r.ready, r.allowed)),
                probe_ms: path.filter(|d| !d.probe_timed_out && d.success_age_ms.is_some_and(|age| age < 10_000))
                    .and_then(|d| d.rtt_ms),
                probe_timeout: path.map(|d| d.probe_timed_out),
                sequence: path.map(|d| d.flows.each_ref().map(|f| (f.missing_window, f.reordered, f.duplicates))),
                hook: hook.map(|h| (h.received, h.consumed, h.queued_packets, h.dropped)),
            }
        }).collect();
        let mut metrics = s.metrics;
        metrics.paired = s.trusted || s.local_only;
        metrics.local_only = s.local_only;
        Self {
            at, boundary: explicit.is_some(), phase: s.phase, relay: s.relay_recovering || s.recovery.active(),
            ipc: s.ipc_recovering || matches!(explicit, Some(Cause::Ipc)),
            pong: s.last_pong_at,
            rtt: s.last_pong_at.filter(|t| at.saturating_duration_since(*t) <= Duration::from_secs(3)).and(s.ping_ms),
            hook_at: s.hook_health_at,
            hook: fresh.zip(s.hook_health_at).map(|(h, at)| HookSample {
                at, accepted: h.send_calls.saturating_sub(h.send_rejected), rejected: h.send_rejected,
                read: h.consumed, dropped: h.dropped, queued: h.queued_packets, oldest_ms: h.oldest_ms,
            }),
            members, metrics,
        }
    }

    fn signal(&self, previous: Option<&Observation>, explicit: Option<Cause>) -> Option<(Instant, Cause)> {
        let mut first = explicit.map(|cause| (self.at, cause));
        let mut consider = |time: Instant, reason| {
            if first.is_none_or(|(t, _)| time < t) { first = Some((time, reason)); }
        };
        let m = &self.metrics;
        if m.pair_unknown.packets != 0 { consider(self.at, Cause::Unknown); }
        for member in &self.members {
            let Some(pair) = &member.pair else { continue; };
            // 采样停更时保留最后一份读数供定位，但不让它不断触发新的现场。
            if self.at.saturating_duration_since(pair.sampled) > Duration::from_secs(3) { continue; }
            let last = previous.and_then(|obs| obs.members.iter()
                .find(|m| m.id == member.id)?.pair.as_ref());
            if pair.failed {
                // 终止后待确认数只说明结果未知，不再是正在等候的队列。
                if last.is_none_or(|old| !old.failed) {
                    consider(pair.sampled, Cause::PairFailed);
                }
                continue;
            }
            if let Some(wait) = pair.oldest_ms.filter(|&ms| ms >= 1000) {
                let start = pair.sampled.checked_sub(Duration::from_millis(wait)).unwrap_or(pair.sampled);
                consider(start, Cause::PairWait);
            }
            if let Some(at) = pair.changed {
                use crate::pairs::Reason;
                // 无路不能靠“这秒没有新切换”结束现场；即使没有待确认包也要等到恢复。
                // 短断路跨过两个采样点时，按路由器实测时长保留断点而非从恢复时起算。
                if pair.previous.is_some() && pair.outbound.is_none()
                    && pair.switch_reason == Some(Reason::Unavailable)
                {
                    consider(at, Cause::PairRoute);
                } else if last.map_or_else(|| previous.is_none_or(|p| p.at <= at), |old| old.changed != Some(at))
                    && (matches!(pair.switch_reason, Some(Reason::Lost | Reason::Stalled))
                        || pair.restored_ms.is_some_and(|ms| ms > 0))
                {
                    let down = Duration::from_millis(pair.restored_ms.unwrap_or(0));
                    consider(at.checked_sub(down).unwrap_or(at), Cause::PairRoute);
                }
            }
        }
        if let Some(observed) = m.observed_at {
            // 这里只决定是否留存现场，不改变任何超时、队列或重连行为。
            let since = |ms| observed.checked_sub(Duration::from_millis(ms)).unwrap_or(observed);
            for (stage, queue, writer) in stages(m) {
                if let Some(t) = stage.rejected_at { consider(t, Cause::Rejected); }
                if let Some(t) = stage.max_wait_at.filter(|_| stage.max_wait_ms >= 250) { consider(t, queue); }
                if let Some(ms) = stage.oldest_ms.filter(|v| *v >= 250) { consider(since(ms), queue); }
                if let Some(t) = stage.max_write_at.filter(|_| stage.max_write_ms >= 250) { consider(t, writer); }
                if let Some(ms) = stage.writing_ms.filter(|v| *v >= 250) { consider(since(ms), writer); }
                if let Some(t) = stage.max_ack_at.filter(|_| stage.max_ack_ms >= 1000) {
                    consider(t, Cause::Acknowledgement);
                }
                if let Some(ms) = stage.window.oldest_ms.filter(|v| *v >= 1000) {
                    consider(since(ms), Cause::Acknowledgement);
                }
            }
            if m.udp_busy.packets > 0 { consider(m.udp_busy_at.unwrap_or(observed), Cause::UdpBusy); }
            if let Some(t) = m.max_tick_at.filter(|_| m.max_tick_ms >= 1000) { consider(t, Cause::Loop); }
            if let Some(t) = m.max_lock_at.filter(|_| m.max_lock_ms >= 250) { consider(t, Cause::Lock); }
        }
        if let Some((old, new)) = previous.and_then(|p| p.hook.as_ref()).zip(self.hook.as_ref())
            && new.at > old.at
        {
            if new.dropped > old.dropped || new.rejected > old.rejected {
                consider(new.at, Cause::HookDrop);
            }
            if new.queued > 0 && old.queued > 0 && new.read == old.read && new.oldest_ms >= 2000
                && new.at.duration_since(old.at) <= Duration::from_secs(3)
            {
                // Hook 只有周期报告，不从 oldest_ms 反推某次取包的精确时间。
                consider(old.at, Cause::Hook);
            }
        }
        first
    }
}

fn stages(m: &TransferMetrics) -> [(&IoSample, Cause, Cause); 5] {
    use Cause::*;
    [
        (&m.tcp_out, NetworkQueue, NetworkWrite),
        (&m.tcp_in, NetworkQueue, NetworkWrite),
        (&m.udp_in, NetworkQueue, NetworkWrite),
        (&m.ipc_in, IpcQueue, IpcWrite),
        (&m.ipc_out, IpcQueue, IpcWrite),
    ]
}

#[derive(Clone, Debug)]
struct Incident {
    start: Instant,
    first: Cause,
    end: Option<Instant>,
    historical: bool,
    frames: VecDeque<Arc<Observation>>,
    before: TransferMetrics,
    during: TransferMetrics,
    omitted: usize,
}

impl Incident {
    fn start(start: Instant, first: Cause, previous: &VecDeque<Arc<Observation>>) -> Self {
        let mut event = Self {
            start, first, end: None, historical: false, frames: VecDeque::new(),
            before: TransferMetrics::default(), during: TransferMetrics::default(), omitted: 0,
        };
        for point in previous.iter().filter(|p| start.saturating_duration_since(p.at) <= BEFORE) {
            event.append(point);
        }
        event
    }

    fn append(&mut self, frame: &Arc<Observation>) {
        if let Some(at) = frame.metrics.observed_at {
            // 中断前强制收尾的区间属于事前；若发现更早的排队尖峰，则从尖峰所在区间开始算。
            if at < self.start || (frame.boundary && frame.at == self.start) {
                self.before.merge(frame.metrics);
            } else if self.end.is_none_or(|end| at <= end) {
                self.during.merge(frame.metrics);
            }
        }
        if self.frames.len() == MAX_EVENT_POINTS {
            self.frames.remove(24);
            self.omitted += 1;
        }
        self.frames.push_back(Arc::clone(frame));
    }

    fn stopped(&self, now: Instant, interval: Duration) -> bool {
        self.historical || self.end.is_some_and(|end| now.saturating_duration_since(end) > interval)
    }
}

#[derive(Clone, Debug, Default)]
pub struct IncidentHistory {
    game: Option<u64>,
    live: VecDeque<Arc<Observation>>,
    latest: Option<Incident>,
    pinned: Option<(Instant, SystemTime)>,
    log_health: (u64, u64, u64),
}

impl IncidentHistory {
    fn close_game(&mut self, now: Instant) {
        if let Some(event) = &mut self.latest {
            event.historical = true;
            event.end.get_or_insert(now);
        }
        self.live.clear();
        self.game = None;
    }

    fn observe(&mut self, frame: Arc<Observation>, explicit: Option<Cause>) {
        let now = frame.at;
        let signal = frame.signal(self.live.back().map(Arc::as_ref), explicit);
        if let Some((at, cause)) = signal {
            if self.latest.as_ref().is_none_or(|e| e.stopped(now, MERGE)) {
                self.latest = Some(Incident::start(at, cause, &self.live));
            } else if let Some(event) = &mut self.latest {
                // 两次连续采样之间刚好发生重试、接续或追赶，沿用同一条现场。
                if let Some(end) = event.end.take() {
                    for point in event.frames.iter().filter(|p| p.at > end && p.metrics.observed_at.is_some()) {
                        event.during.merge(point.metrics);
                    }
                }
            }
        }
        if let Some(event) = self.latest.as_mut().filter(|e| !e.stopped(now, AFTER)) {
            if matches!(frame.phase, Phase::Stopped | Phase::Failed)
                || (signal.is_none() && !frame.relay && !frame.ipc
                    && (frame.metrics.observed_at.is_some() || frame.phase == Phase::RestartRequired))
            {
                event.end.get_or_insert(now);
            }
            event.append(&frame);
        }
        while self.live.len() >= 64 || self.live.front().is_some_and(|p| now.saturating_duration_since(p.at) > LIVE) {
            self.live.pop_front();
        }
        self.live.push_back(frame);
    }
}

impl Snapshot {
    pub(crate) fn game_reads_waiting(&self, now: Instant) -> bool {
        let Some((h, last)) = self.current_hook_health(now).zip(self.hook_health_at) else { return false; };
        self.incidents.live.iter().rev()
            .take_while(|p| last.saturating_duration_since(p.at) <= Duration::from_secs(4))
            .filter_map(|p| p.hook.as_ref())
            .any(|old| {
                let elapsed = last.saturating_duration_since(old.at);
                elapsed >= Duration::from_secs(2) && elapsed <= Duration::from_secs(4)
                    && h.queued_packets > old.queued && h.consumed == old.read
            })
    }

    // 接入线程在清除延迟、路径、Hook 报告前调用。重试期间未完成新往返，就仍属同一次中断。
    pub(crate) fn start_recovery(&mut self, reason: RecoveryReason, now: Instant) {
        if self.recovery.active() {
            self.recovery.unreachable(now);
            self.recovery.confirmed = None;
            self.recovery.incoming = None;
            self.recovery.consumed = None;
        } else {
            self.recovery = RecoveryTimeline {
                start: Some(now), reason: Some(reason), previous_pong: self.last_pong_at,
                ..RecoveryTimeline::default()
            };
        }
        self.capture(now, Some(Cause::Relay));
    }

    pub(crate) fn start_ipc_incident(&mut self, now: Instant) {
        self.capture(now, Some(Cause::Ipc));
    }

    pub(crate) fn end_incident_game(&mut self, now: Instant) {
        self.capture(now, None);
        Arc::make_mut(&mut self.incidents).close_game(now);
        self.recovery.previous_game = true;
    }

    pub(crate) fn capture_interval(&mut self, now: Instant) {
        self.capture(now, None);
    }

    fn capture(&mut self, now: Instant, explicit: Option<Cause>) {
        let active_game = self.peers.iter().find(|p| p.is_self && p.ready && p.game_epoch != 0)
            .map(|p| p.game_epoch);
        let frame = Arc::new(Observation::take(self, now, explicit));
        self.metrics.reset_interval();
        let history = Arc::make_mut(&mut self.incidents);
        if let Some(game) = active_game {
            if history.game.is_some_and(|old| old != game) {
                history.close_game(now);
                self.recovery.previous_game = true;
            }
            history.game = Some(game);
        }
        history.observe(frame, explicit);
    }

    /// 仅在导出副本上固定时刻。即使后台打包排队，也按点击时已有的报告计算年龄。
    pub fn pin_diagnostics(&mut self) {
        if self.incidents.pinned.is_some() { return; }
        let now = Instant::now();
        let stamp = SystemTime::now();
        self.capture_interval(now);
        let history = Arc::make_mut(&mut self.incidents);
        history.pinned = Some((now, stamp));
        history.log_health = crate::client::client_log::health();
    }

    pub(crate) fn pinned_time(&self) -> Option<(Instant, SystemTime)> {
        self.incidents.pinned
    }
}

#[derive(Default)]
pub struct IncidentBrief {
    pub headline: String,
    pub first: String,
    pub directions: String,
    pub event: Vec<String>,
    pub recovery: Vec<String>,
    pub live: Vec<String>,
}

fn packets(c: PacketCount) -> String {
    let (n, bytes) = (c.packets, c.bytes);
    text_format!("{n} 包 / {bytes} B", "{n} pkt / {bytes} B")
}

fn totals(m: &TransferMetrics) -> Vec<String> {
    if m.observed_at.is_none() {
        return vec![text!("暂无本机 I/O 样本。", "No local I/O samples.").into()];
    }
    if m.paired {
        let direct = packets(m.wire_direct);
        let mut lines = vec![text_format!("直连写入系统 UDP {direct}（含探测与协议开销）",
            "Direct writes to OS UDP: {direct} (including probes and protocol overhead)")];
        if !m.local_only {
            let relay = packets(m.wire_relay);
            lines.push(text_format!("安全中继经 TLS 刷入系统 TCP 的应用帧 {relay}",
                "Relay application frames flushed via TLS to OS TCP: {relay}"));
        }
        let (n, bytes) = (m.ipc_out.accepted_packets, m.ipc_out.accepted_bytes);
        if m.ipc_observed {
            let (written, size) = (m.ipc_out.written_packets, m.ipc_out.written_bytes);
            lines.push(text_format!("本机游戏交付队列接纳 {n} 包 / {bytes} B · 写入游戏通信 {written} 包 / {size} B（不代表已读）",
                "Game queue admitted {n} packets / {bytes} B · IPC writes {written} packets / {size} B (not a game read)"));
        }
        if m.pair_unknown.packets > 0 {
            let lost = packets(m.pair_unknown);
            lines.push(text_format!("绑定更换前未确认 {lost}，送达结果未知",
                "{lost} unconfirmed before unbinding; outcome unknown"));
        }
        return lines;
    }
    let (required, oversized, eligible) = (packets(m.reliable), packets(m.oversized), packets(m.eligible));
    let (attempted, written, busy, failed) =
        (packets(m.udp_attempted), packets(m.udp_written), packets(m.udp_busy), packets(m.udp_failed));
    let mut lines = vec![
        text_format!("必须可靠 {required} · 编码后超限 {oversized} · 可分流 {eligible}",
            "Reliable only {required} · Oversized after encoding {oversized} · Eligible {eligible}"),
    ];
    if m.udp_observed || m.udp_attempted.packets > 0 {
        lines.push(text_format!("本机 UDP 尝试 {attempted} · 已写出 {written} · 缓冲忙未写出 {busy} · 其他写入失败 {failed}",
            "Local UDP attempts {attempted} · Written {written} · Busy, not written {busy} · Other failures {failed}"));
    } else {
        lines.push(text!("本机 UDP 端口：暂无样本。", "Local UDP socket: no sample.").into());
    }
    let (tcp, unbound, resume, skipped) = (
        packets(m.tcp_preferred), packets(m.udp_unbound), packets(m.udp_after_resume), packets(m.recovery_skipped),
    );
    lines.push(text_format!(
        "选择 TCP {tcp} · UDP 未绑定改用 TCP {unbound}（其中恢复后绑定未重新确认 {resume}）· 恢复中跳过 {skipped}",
        "TCP selected {tcp} · TCP while UDP unbound {unbound} (including unconfirmed binding after recovery {resume}) · Skipped in recovery {skipped}"
    ));
    let out = &m.tcp_out;
    let (n, b) = (out.written_packets, out.written_bytes);
    let (in_tcp, tcp_bytes) = (m.tcp_in.accepted_packets, m.tcp_in.accepted_bytes);
    let in_udp = if m.udp_observed {
        packets(PacketCount { packets: m.udp_in.accepted_packets, bytes: m.udp_in.accepted_bytes })
    } else {
        text!("暂无样本", "No sample").to_owned()
    };
    lines.push(text_format!("本机 TCP 首次写出 {n} 包 / {b} B · 来包入队 TCP {in_tcp} 包 / {tcp_bytes} B · UDP {in_udp}",
        "First TCP writes {n} pkt / {b} B · Incoming admitted: TCP {in_tcp} pkt / {tcp_bytes} B · UDP {in_udp}"));
    lines
}

fn time_ms(n: Option<u64>) -> String {
    n.map_or_else(|| text!("暂无样本", "No sample").into(), |n| format!("{n} ms"))
}

fn queues(m: &TransferMetrics) -> Vec<String> {
    if m.observed_at.is_none() { return Vec::new(); }
    let mut lines = Vec::new();
    for (name, io, present) in [
        (text!("发往服务器", "To Relay"), &m.tcp_out, true),
        (text!("交给游戏", "To game"), &m.ipc_out, m.ipc_observed),
    ].into_iter().skip(usize::from(m.paired)) {
        if !present {
            lines.push(text!("本机游戏通信：暂无样本。", "Local game link: no sample.").into());
            continue;
        }
        let (n, bytes, writing) = (io.queued_packets, io.queued_bytes, time_ms(io.writing_ms));
        let longest = time_ms(io.max_wait_at.map(|_| io.max_wait_ms).max(io.oldest_ms));
        let write = time_ms(io.max_write_at.map(|_| io.max_write_ms).max(io.writing_ms));
        let ack = time_ms(io.window.oldest_ms);
        let ack_peak = time_ms(io.max_ack_at.map(|_| io.max_ack_ms));
        let (frames, ack_bytes, through) = (io.window.written_frames, io.window.written_bytes, io.window.acknowledged_through);
        lines.push(text_format!(
            "{name} · 末次排队 {n} 包 / {bytes} B · 最长排队 {longest} · 写入中 {writing} · 最长写入 {write}",
            "{name} · Last queue {n} pkt / {bytes} B · Peak wait {longest} · Writing {writing} · Peak write {write}"
        ));
        lines.push(text_format!(
            "已写待确认 {frames} 帧 / {ack_bytes} B · 最老 {ack} · 已确认至 {through} · 最长已完成确认 {ack_peak}",
            "Written, unacknowledged {frames} frames / {ack_bytes} B · Oldest {ack} · Acknowledged through {through} · Peak completed ack {ack_peak}"
        ));
        if let (Some(p50), Some(p95), Some(p99)) =
            (io.wait_percentile_ms(50), io.wait_percentile_ms(95), io.wait_percentile_ms(99))
        {
            lines.push(text_format!("排队等待 P50/P95/P99 上界：{p50}/{p95}/{p99} ms（{} 包）",
                "Queue delay P50/P95/P99 upper bounds: {p50}/{p95}/{p99} ms ({} pkt)", io.dequeued_packets));
        }
        if io.replay_frames > 0 {
            let (frames, bytes, ms) = (io.replay_frames, io.replay_bytes, io.replay_ms);
            lines.push(text_format!("另有重放 {frames} 帧 / {bytes} B · 写入耗时 {ms} ms",
                "Replay separately: {frames} frames / {bytes} B · Write time {ms} ms"));
        }
    }
    lines
}

impl Incident {
    /// 路径重新开放和对端实际确认是两件事。没有数据时后者可能一直没有样本。
    fn pair_changes(&self) -> Vec<String> {
        let mut changes = std::collections::BTreeMap::new();
        let end = self.end.map(|at| at + AFTER);
        for frame in &self.frames {
            for member in &frame.members {
                let Some(pair) = &member.pair else { continue; };
                if pair.failed || pair.previous.is_none() { continue; }
                let Some(at) = pair.changed else { continue; };
                if self.start.saturating_duration_since(at) > BEFORE || end.is_some_and(|t| t < at) {
                    continue;
                }
                changes.insert((at, member.id), pair);
            }
        }
        changes.into_iter().rev().take(8).map(|((at, member), pair)| {
            let when = relative(self.start, at);
            let from = pair.previous.map(|p| p.label()).unwrap_or(text!("未知", "Unknown"));
            let to = pair.outbound.map(|p| p.label()).unwrap_or(text!("不可用", "Unavailable"));
            let why = pair.switch_reason.unwrap_or(pair.reason).label();
            let restore = time_ms(pair.restored_ms);
            let progress = time_ms(pair.first_ack_ms);
            let pending = pair.pending;
            text_format!(
                "{when:+} ms · 成员 {member} 发送 {from} → {to} · {why} · 通路恢复 {restore} · 切换至首次新确认 {progress} · 末次待确认 {pending}",
                "{when:+} ms · Member {member} send {from} → {to} · {why} · Path restoration {restore} · Switch to first new ack {progress} · Last pending {pending}"
            )
        }).collect()
    }

    fn directions(&self) -> String {
        let end = self.end.unwrap_or_else(|| self.frames.back().map_or(self.start, |p| p.at));
        let m = &self.during;
        let mut result = if self.frames.iter().any(|p| p.metrics.local_only) {
            text!("仅局域网，无中继", "Local room without a relay").to_owned()
        } else if self.frames.iter().any(|p| p.pong.is_some_and(|t| t >= self.start && t <= end)) {
            text!("期间收到服务器心跳回复", "Relay heartbeat reply observed").to_owned()
        } else {
            text!("期间未观察到新的服务器心跳回复", "No new Relay heartbeat reply observed").to_owned()
        };
        if m.observed_at.is_some() && m.paired {
            let (direct, relay, admitted) = (m.wire_direct.packets, m.wire_relay.packets, m.ipc_out.accepted_packets);
            result.push_str(&text_format!(" · 直连写入系统 UDP {direct} 包", " · Direct writes to OS UDP: {direct} packets"));
            if !m.local_only {
                result.push_str(&text_format!(" / 中继应用帧 {relay} 条", " / {relay} relay application frames"));
            }
            if m.ipc_observed {
                let written = m.ipc_out.written_packets;
                result.push_str(&text_format!(" · 游戏交付队列接纳 {admitted} 包 / 写入游戏通信 {written} 包",
                    " · Game queue admitted {admitted} packets / {written} IPC writes"));
            }
        } else if m.observed_at.is_some() {
            let sent = m.tcp_out.written_packets + m.udp_written.packets;
            let incoming = m.tcp_in.accepted_packets + m.udp_in.accepted_packets;
            result.push_str(&text_format!(" · 本机写出 {sent} 包 · 来包入队 {incoming} 包",
                " · Local writes {sent} pkt · Incoming admitted {incoming} pkt"));
        } else {
            result.push_str(text!(" · 本机收发暂无样本", " · No local traffic samples"));
        }
        let from = self.frames.iter().rev().filter_map(|p| p.hook.as_ref()).find(|h| h.at <= self.start);
        let to = self.frames.iter().rev().filter_map(|p| p.hook.as_ref()).find(|h| h.at <= end);
        if let Some((a, b)) = from.zip(to).filter(|(a, b)| b.at > a.at && b.read >= a.read) {
            let (read, queued, pending) = (b.read - a.read, a.queued, b.queued);
            let secs = b.at.duration_since(a.at).as_secs_f32();
            result.push_str(&text_format!(" · 游戏报告 {secs:.1} 秒内取走 {read} 包，待读 {queued} → {pending}",
                " · Game reports over {secs:.1}s: read {read}, pending {queued} → {pending}"));
            if read == 0 && pending > 0 && self.frames.iter().filter_map(|p| p.hook.as_ref())
                .any(|next| next.at > end && next.read > b.read)
            {
                result.push_str(text!(" · 后续已观察到游戏取包", " · Game reads observed afterwards"));
            }
        } else {
            result.push_str(text!(" · 游戏取包暂无相邻报告", " · No comparable game read reports"));
        }
        result
    }
}

impl Snapshot {
    pub fn incident_brief(&self, now: Instant) -> IncidentBrief {
        let history = &self.incidents;
        let mut brief = IncidentBrief::default();
        if let Some(event) = &history.latest {
            let title = event.first.label();
            let status = if event.historical || self.phase == Phase::Stopped {
                text!("历史现场", "Past session")
            } else if event.end.is_none() {
                text!("尚未结束", "In progress")
            } else if !event.stopped(now, AFTER) {
                text!("正在保留后续采样", "Collecting follow-up samples")
            } else {
                text!("已保留", "Retained")
            };
            let age = now.saturating_duration_since(event.start).as_secs_f32();
            brief.headline = text_format!("{title} · {status}", "{title} · {status}");
            brief.first = text_format!("最早观察：{age:.1} 秒前 · {title}", "First observed {age:.1}s ago · {title}");
            brief.directions = event.directions();
            brief.event.push(text!("事件采样区间", "Incident sampling intervals").into());
            if event.omitted > 0 || event.frames.iter().zip(event.frames.iter().skip(1))
                .any(|(a, b)| b.at.saturating_duration_since(a.at) >= GAP)
            {
                brief.event.push(text!("部分采样间断，空白区间无法判断收发。", "Sampling gaps: traffic during missing intervals is unknown.").into());
            }
            brief.event.extend(totals(&event.during));
            brief.event.extend(event.pair_changes());
            brief.event.extend(queues(&event.during));
            brief.event.push(text!("事件前的相邻区间（最多 12 秒）", "Preceding intervals (up to 12s)").into());
            brief.event.extend(totals(&event.before));
            if let Some(end) = event.end {
                let mut after = TransferMetrics::default();
                for point in event.frames.iter().filter(|p| p.metrics.observed_at.is_some_and(|at| at > end)) {
                    after.merge(point.metrics);
                }
                brief.event.push(text!("事件后的相邻区间（最多 8 秒）", "Following intervals (up to 8s)").into());
                brief.event.extend(totals(&after));
            }
        }
        if self.recovery.start.is_some() {
            brief.recovery = self.recovery.describe(now);
            if self.recovery.previous_game || self.phase == Phase::Stopped {
                brief.recovery.insert(0, text!("历史恢复记录", "Recovery from a past session").into());
            }
        }
        let mut recent = TransferMetrics::default();
        for p in history.live.iter().filter(|p| now.saturating_duration_since(p.at) <= LIVE) {
            if p.metrics.observed_at.is_some() { recent.merge(p.metrics); }
        }
        brief.live = totals(&recent);
        brief.live.extend(queues(&recent));
        brief
    }
}

fn relative(origin: Instant, at: Instant) -> i128 {
    if at >= origin {
        at.duration_since(origin).as_millis() as i128
    } else {
        -(origin.duration_since(at).as_millis() as i128)
    }
}

fn io_detail(out: &mut String, name: &str, io: &IoSample, origin: Instant, writer: bool) {
    let rel = |at: Option<Instant>| at.map(|t| relative(origin, t));
    let _ = write!(out,
        "  {name} accepted={}/{} rejected={}/{} rejected_at_ms={:?} discarded={}/{} queued={}/{} oldest_ms={:?} dequeued={} max_wait_ms={:?} wait_at_ms={:?} first_in_ms={:?} last_in_ms={:?} max_in_gap_ms={:?}",
        io.accepted_packets, io.accepted_bytes, io.rejected_packets, io.rejected_bytes,
        rel(io.rejected_at), io.discarded_packets, io.discarded_bytes, io.queued_packets, io.queued_bytes,
        io.oldest_ms, io.dequeued_packets, io.max_wait_at.map(|_| io.max_wait_ms), rel(io.max_wait_at),
        rel(io.first_accepted_at), rel(io.last_accepted_at), (io.accepted_packets >= 2).then_some(io.max_accept_gap_ms));
    if writer {
        let _ = write!(out,
            " writing_ms={:?} peak_write_ms={:?} write_at_ms={:?} written={}/{} udp_subset={}/{} unacked={}/{} oldest_unacked_ms={:?} ack_through={} peak_ack_ms={:?} ack_origin_ms={:?} replay={}/{} replay_ms={}",
            io.writing_ms, io.max_write_at.map(|_| io.max_write_ms), rel(io.max_write_at),
            io.written_packets, io.written_bytes, io.udp_packets, io.udp_bytes,
            io.window.written_frames, io.window.written_bytes, io.window.oldest_ms, io.window.acknowledged_through,
            io.max_ack_at.map(|_| io.max_ack_ms), rel(io.max_ack_at),
            io.replay_frames, io.replay_bytes, io.replay_ms);
    }
    out.push('\n');
}

fn write_samples<'a>(out: &mut String, origin: Instant, samples: impl Iterator<Item = &'a Arc<Observation>>) {
    let mut previous = None;
    for p in samples {
        let at = relative(origin, p.at);
        let age = |previous: Option<Instant>| previous.map(|t| p.at.saturating_duration_since(t).as_millis());
        let rel = |value: Option<Instant>| value.map(|t| relative(origin, t));
        let interval = age(previous);
        let gap = interval.is_some_and(|ms| ms >= GAP.as_millis());
        previous = Some(p.at);
        let _ = writeln!(out,
            "sample_ms={at:+} interval_ms={interval:?} gap={gap} phase={:?} recovering={} ipc_recovering={} pong_age_ms={:?} rtt_ms={:?} hook_age_ms={:?}",
            p.phase, p.relay, p.ipc, age(p.pong), p.rtt, age(p.hook_at));
        if let Some(h) = &p.hook {
            let _ = writeln!(out, "  hook accepted={} rejected={} read={} dropped={} queued={} oldest_ms={}",
                h.accepted, h.rejected, h.read, h.dropped, h.queued, h.oldest_ms);
        }
        for peer in &p.members {
            if let Some((kind, ready, allowed)) = peer.route {
                // 兼容关系没有逐对帧，仍保留临时席位、旧段、就绪与 Hook 读取变化。
                let _ = writeln!(out,
                    "  member={} status_age_ms={:?} candidate={kind:?} ready={ready} direct_allowed={allowed} hook={:?}",
                    peer.id, age(peer.status_at), peer.hook);
            } else {
                let _ = writeln!(out,
                    "  member={} status_age_ms={:?} tcp_probe_ms={:?} timed_out={:?} tcp_udp_in={:?} sequence={:?} hook={:?}",
                    peer.id, age(peer.status_at), peer.probe_ms, peer.probe_timeout, peer.incoming, peer.sequence, peer.hook);
            }
            if let Some(pair) = &peer.pair {
                let _ = writeln!(out, "  pair member={} sample_age_ms={:?} {}", peer.id, age(Some(pair.sampled)), pair.diagnostic());
            }
        }
        let m = &p.metrics;
        let Some(observed) = m.observed_at else {
            out.push_str("  io=None\n");
            continue;
        };
        let _ = writeln!(out,
            "  io_ms={:+} ticks={} max_tick_ms={:?} tick_at_ms={:?} locks={} max_lock_ms={:?} lock_at_ms={:?} incoming_age_ms={:?} max_incoming_gap_ms={:?} udp_busy_at_ms={:?} ipc_observed={} udp_observed={}",
            relative(origin, observed), m.tick_count, (m.tick_count > 0).then_some(m.max_tick_ms), rel(m.max_tick_at),
            m.lock_count, (m.lock_count > 0).then_some(m.max_lock_ms), rel(m.max_lock_at),
            age(m.last_incoming_at), (m.max_incoming_gap_ms > 0 || m.tcp_in.accepted_packets >= 2 || m.udp_in.accepted_packets >= 2)
                .then_some(m.max_incoming_gap_ms), rel(m.udp_busy_at), m.ipc_observed, m.udp_observed);
        out.push_str("  game");
        if m.paired {
            let _ = write!(out, " direct_written={}/{} unknown={}/{}",
                m.wire_direct.packets, m.wire_direct.bytes, m.pair_unknown.packets, m.pair_unknown.bytes);
            if !m.local_only {
                let _ = write!(out, " tls_written={}/{}", m.wire_relay.packets, m.wire_relay.bytes);
            }
        }
        for (name, count) in [
            ("reliable", m.reliable), ("oversized", m.oversized), ("eligible", m.eligible),
            ("tcp_preferred", m.tcp_preferred), ("udp_unbound", m.udp_unbound),
            ("udp_after_resume", m.udp_after_resume), ("recovery_skipped", m.recovery_skipped),
            ("udp_attempted", m.udp_attempted), ("udp_written", m.udp_written),
            ("udp_busy", m.udp_busy), ("udp_failed", m.udp_failed),
        ] {
            if m.paired && name != "reliable" { continue; }
            let _ = write!(out, " {name}={}/{}", count.packets, count.bytes);
        }
        out.push('\n');
        if !m.paired {
            io_detail(out, "tcp_out", &m.tcp_out, origin, true);
            io_detail(out, "tcp_in", &m.tcp_in, origin, false);
            if m.udp_observed { io_detail(out, "udp_in", &m.udp_in, origin, false); }
        }
        if m.ipc_observed {
            io_detail(out, "ipc_in", &m.ipc_in, origin, false);
            io_detail(out, "ipc_out", &m.ipc_out, origin, true);
        }
    }
}

impl Snapshot {
    pub(crate) fn write_incident_details(&self, out: &mut String, brief: &IncidentBrief, now: Instant) {
        let history = &self.incidents;
        for (title, lines) in [
            (text!("最近一次恢复", "Latest recovery"), &brief.recovery),
            (text!("最近一次现场", "Latest incident"), &brief.event),
            (text!("当前采样窗口（最多 60 秒）", "Current sample window (up to 60s)"), &brief.live),
        ] {
            if !lines.is_empty() {
                let _ = writeln!(out, "\n{title}");
                for line in lines { let _ = writeln!(out, "{line}"); }
            }
        }
        if self.trusted || self.local_only {
            out.push_str(text!(
                "\n只报告本机相关路径。pair 按游戏绑定累计，logical 是游戏包，enqueued 为通道提交，completed 为完成通道写入的应用帧（含逐对帧头、不含外层封装）：直连交给 SCTP 栈，中继经 TLS 刷入系统 TCP；SCTP 接纳不表示 UDP 出站；probe 和 control 按完成写入计，retransmitted_chunks 仅计已写出后再次写出的片及其净载荷。restored_ms 是无路至通路重新开放的耗时。区间 direct_written 为成功交给系统 UDP 的载荷（含 ICE/STUN、通道开销与底层重传，不含介绍入口）；tls_written 为安全中继应用帧（含兼容包、回执、探测，不含握手、信令及 TLS 开销）。两者口径不同，均不证明实际离开网卡、对端收到或游戏已读。RTT 只用当前路径同路回显，next_ack_ms 为换路后首个累计确认进展，不保证回程相同。\n",
                "\nLocal peers only. Pair totals per binding: logical game messages, channel submissions (enqueued), and channel writes (completed, with pair headers but not outer framing). Direct writes go to the SCTP stack, relay writes flush through TLS to OS TCP. SCTP acceptance does not prove UDP output. Probe and control count completed writes; retransmitted_chunks counts repeated successful writes of the same chunk and its payload only. restored_ms measures time without an available path. Interval direct_written counts payload accepted by OS UDP including ICE/STUN, channel overhead and retries, excluding introductions. tls_written counts application frames including compatible data, receipts and probes but not handshakes, signaling or TLS overhead. These are different measurements; neither proves transmission by the adapter, peer delivery or a game read. RTT uses same-path echoes only. next_ack_ms is time to first acknowledgement progress after a switch, possibly over a different return path.\n"
            ));
        } else {
            out.push_str(text!(
                "\n服务器收进、出口改走 TCP、对端观察：未提供。只统计本机，不推算端到端 UDP 比例。窗口以观测区间为单位，可能跨过实际停顿边界。\n",
                "\nRelay ingress, Relay TCP fallback and peer observations: not provided. Local counts only; no end-to-end UDP ratio. Sample intervals may overlap stall boundaries.\n"
            ));
        }
        let (omitted, dropped, max_write) = history.log_health;
        let _ = writeln!(out, "process_log periodic_omitted={omitted} events_dropped={dropped} peak_write_including_lock_ms={max_write}");
        out.push_str(text!(
            "sample_ms 为本机单调时钟的相对毫秒；gap 为采样间断，不补零。None 表示无样本。Hook 为周期累计值；member 的 hook=(来包,取走,待读,丢弃)，sequence 依次列不可靠和可靠的(窗口缺号,乱序,重复)。I/O 区间量用包数/载荷字节，待确认与重放用可靠内帧数/字节（含控制）；确认不是游戏已读。\n",
            "sample_ms is a local monotonic offset; gap denotes a sampling break, not zero traffic. None means no sample. Hook reports are cumulative; member hook=(incoming,read,pending,dropped), sequence=(window gaps,reordered,duplicates) for unreliable then reliable. I/O intervals use packet count/payload bytes; unacked and replay use reliable inner frames/bytes including control. An acknowledgement is not a game read.\n"
        ));
        if let Some(event) = &history.latest {
            let _ = writeln!(out, "incident origin_ms=0 at_capture_ms={:+} end_ms={:?} omitted_middle={} historical={}",
                relative(event.start, now), event.end.map(|end| relative(event.start, end)), event.omitted, event.historical);
            write_samples(out, event.start, event.frames.iter());
        }
        out.push_str(text!(
            "\n当前窗口（以导出快照为 0；已列入现场的点不重复）\n",
            "\nCurrent window (capture = 0; samples already shown above omitted)\n"
        ));
        write_samples(out, now, history.live.iter().filter(|p| {
            !history.latest.as_ref().is_some_and(|e| e.frames.iter().any(|frame| Arc::ptr_eq(frame, p)))
        }));
    }
}
