//! 本次原版连接的观测窗口。只从已有快照取数，不发探测包，也不解析游戏载荷。
use crate::{PeerInfo, Phase, Snapshot, text, text_format};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
const FRESH: Duration = Duration::from_secs(3);
const SAMPLE_GAP: Duration = Duration::from_secs(2);
const MAX_MEMBERS: usize = 32;

// 同一个成员槽位重开游戏、恢复连接，前一段累计量都不能当作本段的基数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Segment {
    local: Option<(u64, u64)>,
    disconnects: u64,
    relay_recoveries: u64,
    ipc_recoveries: u64,
}

impl Segment {
    fn current(s: &Snapshot) -> Self {
        let mesh = s.trusted || s.local_only;
        Self {
            local: s.peers.iter().find(|p| p.is_self).map(|p| (p.client_id, p.game_epoch)),
            // 新版的局部恢复不结束其他方向的观测，路径曲线按其自身的代次断开。
            disconnects: if mesh { 0 } else { s.disconnects },
            relay_recoveries: if mesh { 0 } else { s.relay_recoveries },
            ipc_recoveries: if mesh { 0 } else { s.ipc_recoveries },
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionTrends {
    segment: Segment,
    points: Vec<TrendPoint>,
}

#[derive(Clone, Debug)]
pub struct TrendPoint {
    pub at: Instant,
    pub relay_ms: Option<u64>,
    pub relay_recoveries: u64,
    pong_at: Option<Instant>,
    pub sent_per_sec: Option<f32>,
    pub received_per_sec: Option<f32>,
    members: Arc<[MemberPoint]>,
    counters: Option<(u64, u64)>,
    ipc_recoveries: u64,
    hook_at: Option<Instant>,
}

#[derive(Debug)]
pub struct MemberPoint {
    id: u64,
    epoch: u64,
    pub probe_ms: Option<u64>,
    pub timed_out: bool,
    /// 经中继/直连到同一对端再按原路返回；绝不以服务器心跳补齐。代次仅供本机图表断线。
    pub pair_rtt: [Option<u64>; 2],
    pub pair_generation: [Option<u64>; 2],
    gaps: Option<u64>,
    timeouts: Option<u64>,
    traffic: Option<Traffic>,
}

// 只有本机暂时成员编号和计数进入趋势。绝不留存名称、账号、地址或数据包。
#[derive(Debug)]
struct Traffic {
    sent: u64,
    received: u64,
    consumed: u64,
    dropped: u64,
    queued: u32,
    oldest_ms: u32,
    failed: bool,
}

impl TrendPoint {
    pub fn member(&self, peer: &PeerInfo) -> Option<&MemberPoint> {
        self.members.iter().find(|m| m.id == peer.client_id && m.epoch == peer.game_epoch)
    }
}

impl Snapshot {
    /// 采样线程与 UI 不同步。换局或刚恢复、采样停更时宁可显示待测，也不沿用旧结论。
    pub fn trend_points(&self, now: Instant) -> &[TrendPoint] {
        let history = &self.trends;
        if !self.can_sample() || history.segment != Segment::current(self)
            || history.points.last().is_none_or(|p| now.saturating_duration_since(p.at) > FRESH)
        {
            return &[];
        }
        &history.points
    }

    // 曲线可以保留恢复前的样本，但不能用旧累计量作基线推断恢复后又有活动。
    fn current_traffic<'a>(&self, points: &'a [TrendPoint]) -> &'a [TrendPoint] {
        let restored = self.recovery.restored_at();
        &points[points.partition_point(|p| p.ipc_recoveries != self.ipc_recoveries
            || restored.is_some_and(|at| p.at < at))..]
    }

    fn bidirectional_since_restore(&self, now: Instant, sent: u64, received: u64) -> bool {
        if !self.recovery.recently_restored(now) || sent == 0 || received == 0 { return false; }
        if !self.trusted && !self.local_only { return true; }
        // 新版 sent 只代表逻辑入队。另需同一有效成员在恢复和换路后实际写出、收到游戏片；
        // 探测、回执或不同成员各自单向活动均不能证明双向收发。
        let Some(first) = self.current_traffic(self.trend_points(now)).first() else { return false; };
        self.pairs.iter().any(|pair| {
            let floor = first.at.max(pair.changed.unwrap_or(first.at));
            !pair.failed && now.saturating_duration_since(pair.sampled) <= FRESH
                && self.peers.iter().any(|p| !p.is_self && p.ready && p.client_id == pair.member)
                && pair.last_tx.zip(pair.last_rx).is_some_and(|(tx, rx)| tx >= floor && rx >= floor)
        })
    }

    pub(crate) fn current_hook_health(&self, now: Instant) -> Option<&netburrow_protocol::HookHealth> {
        self.hook_health_at.filter(|at| now.saturating_duration_since(*at) <= FRESH)
            .and(self.hook_health.as_ref())
    }

    fn can_sample(&self) -> bool {
        if self.trusted || self.local_only {
            return !matches!(self.phase, Phase::Stopped | Phase::Failed | Phase::RestartRequired)
                && self.peers.iter().any(|p| p.is_self);
        }
        !self.relay_recovering && !self.ipc_recovering && !self.recovery.awaiting_pong()
            && matches!(self.phase, Phase::WaitingForGame | Phase::Attaching | Phase::Ready)
    }

    pub fn direct_available(&self, route: &crate::MemberRoute) -> bool {
        (self.local_only || (self.smart && route.allowed))
            && matches!(route.kind, crate::RouteKind::Lan | crate::RouteKind::VirtualLan
                | crate::RouteKind::Internet | crate::RouteKind::Direct)
    }

    /// 控制连接失联不会改变本机游戏的接入阶段。主循环已在逐对快照中核对许可和路径代次；
    /// 不从旧的游戏收发计数或上一次选择的出口反推直连仍可用。
    pub fn trusted_recovery_notice(&self, now: Instant) -> Option<(Finding, &'static str, &'static str)> {
        if !self.trusted || !self.relay_recovering
            || matches!(self.phase, Phase::Stopped | Phase::Failed | Phase::RestartRequired)
        {
            return None;
        }
        if self.current_hook_health(now).is_some_and(|h| h.interface_changed) {
            return self.recovery_notice(now);
        }
        let mut direct = self.routes.iter().filter(|route| self.direct_available(route)).peekable();
        let has_direct = direct.peek().is_some();
        if self.ipc_recovering {
            return Some((Finding::Interrupted,
                text!("中继和本机接入均在恢复", "Restoring relay and game link"),
                if has_direct {
                    text!("仍有短期直连，但本机游戏通信尚未恢复。请先保留游戏。", "A direct path remains temporarily, but the local game link is down. Keep the game open.")
                } else {
                    text!("暂无可用游戏通路。请保留游戏，等待两项恢复。", "No game path is available. Keep the game open while both links recover.")
                }));
        }
        if !self.smart {
            return Some((Finding::Interrupted, text!("仅用中继 · 当前中断", "Relay only · Interrupted"),
                text!("正在恢复安全中继。不会自动开启直连，请先保留游戏。", "Restoring the secure relay. Direct connections stay off. Keep the game open.")));
        }
        if !has_direct {
            return Some((Finding::Interrupted, text!("中继恢复中 · 暂无直连", "Relay recovering · No direct path"),
                text!("目前没有已获准的可用路径。请保留游戏，等待恢复。", "No authorized path is available right now. Keep the game open while reconnecting.")));
        }
        if self.phase == Phase::Ready && direct.any(|r| r.ready) {
            Some((Finding::Attention, text!("中继恢复中 · 仍有直连", "Relay recovering · Direct path available"),
                text!("仅已就绪的直连可在短授权内继续。请保留游戏，查看各成员路径。", "Only ready direct paths can continue until their short leases expire. Keep the game open and check each peer.")))
        } else {
            Some((Finding::Attention, text!("恢复中继 · 直连暂时保留", "Relay recovering · Direct path retained"),
                text!("已有直连仍在短授权内，但游戏通信未就绪。请等待恢复。", "An existing direct path is still authorized briefly. The game link is not ready. Wait for recovery.")))
        }
    }

    /// 首页只给一条当前判断，不把上次恢复时留下的 detail 当成持续的成功提示。
    pub fn home_notice(&self, now: Instant) -> Option<(Finding, &'static str, &'static str)> {
        if let Some(notice) = self.trusted_recovery_notice(now) { return Some(notice); }
        if let Some(notice) = self.recovery_notice(now) { return Some(notice); }
        if self.phase != Phase::Ready || self.peer_faults > 0 || self.ipc_slow { return None; }
        if self.local_only && self.routes.iter().any(|r| r.kind == crate::RouteKind::Missing) {
            return Some((Finding::Attention, text!("有成员暂时不可达", "A member is unreachable"),
                text!("请在下方核对缺失路径和网卡。其他成员不会代转。", "Check missing paths and adapters below. Other members do not relay traffic.")));
        }
        let points = self.trend_points(now);
        if let Some(health) = self.current_hook_health(now)
            && health.queued_packets > 0 && health.oldest_ms >= 2000
            && self.game_reads_waiting(now)
        {
            return Some((Finding::Attention, text!("游戏暂未取走新数据", "Game packets are pending"),
                text!("请检查游戏是否暂停或正在加载。", "Check whether the game is paused or loading.")));
        }
        let (secs, sent, received) = recent_traffic(self.current_traffic(points))?;
        if self.bidirectional_since_restore(now, sent, received) {
            return Some((Finding::Activity, text!("已重新观察到双向游戏收发", "Two-way game traffic observed again"),
                text!("请在游戏中确认画面是否继续。", "Check whether gameplay is advancing.")));
        }
        if secs >= 3 && sent == 0 && received == 0
            && self.peers.iter().any(|p| !p.is_self && p.ready)
            && (self.local_only || self.last_pong_at.is_some_and(|at| now.saturating_duration_since(at) <= FRESH))
            && self.current_hook_health(now).is_some_and(|h| h.queued_packets == 0)
        {
            return Some((Finding::Info, text!("暂无游戏收发", "No recent game traffic"),
                text!("进入对局后再看。", "Check again in a game.")));
        }
        None
    }
}

impl SessionTrends {
    // 只在 network_history 工作线程中构造；每帧复制 Snapshot 只增加 Arc 引用。
    pub(crate) fn next(s: &Snapshot, now: Instant) -> Self {
        if !s.can_sample() {
            return Self::default();
        }
        let segment = Segment::current(s);
        // 停采时暂不显示旧结论；恢复采样后仍保留同一局缺口前的曲线，不跨缺口算速率。
        let previous = if s.trends.segment == segment { s.trends.points.as_slice() } else { &[] };
        let from = previous.partition_point(|p| now.saturating_duration_since(p.at) > WINDOW);
        let mut points = previous[from.max(previous.len().saturating_sub(60))..].to_vec();
        let ready = !s.ipc_recovering && segment.local.is_some_and(|(_, epoch)| epoch != 0)
            && (s.phase == Phase::Ready || (s.trusted && s.relay_recovering));
        let counters = ready.then_some((s.sent, s.received));
        let rates = points.last().and_then(|last| {
            if last.ipc_recoveries != s.ipc_recoveries
                || s.recovery.restored_at().is_some_and(|at| last.at < at)
            { return None; }
            let (sent, received) = counters?;
            let (old_sent, old_received) = last.counters?;
            let delta = now.checked_duration_since(last.at)?;
            if delta.is_zero() || delta >= SAMPLE_GAP { return None; }
            let seconds = delta.as_secs_f32();
            Some((sent.checked_sub(old_sent)? as f32 / seconds,
                  received.checked_sub(old_received)? as f32 / seconds))
        });
        let health = s.current_hook_health(now).filter(|_| ready
            && s.recovery.restored_at().is_none_or(|at| s.hook_health_at.is_some_and(|stamp| stamp >= at)));
        let hook_at = health.and(s.hook_health_at);
        let members = s.peers.iter().filter(|p| !p.is_self).take(MAX_MEMBERS).map(|peer| {
            let path = s.path_diagnostics.peers.iter().find(|p| {
                ready && peer.ready && p.member == peer.client_id && p.supported
                    && s.path_diagnostics.relay_supported
            });
            let probe_ms = path.filter(|p| !p.probe_timed_out && p.success_age_ms.is_some_and(|age| age < 10_000))
                .and_then(|p| p.rtt_ms);
            let traffic = health.and_then(|h| h.peers.iter().find(|p| {
                peer.ready && p.peer == peer.steam_id && p.epoch == peer.game_epoch
            })).map(|p| Traffic {
                sent: p.send_calls.saturating_sub(p.send_rejected),
                received: p.received,
                consumed: p.consumed,
                dropped: p.dropped,
                queued: p.queued_packets,
                oldest_ms: p.oldest_ms,
                failed: p.failed,
            });
            let mut pair_rtt = [None; 2];
            let mut pair_generation = [None; 2];
            if let Some(pair) = s.pairs.iter().find(|p| p.member == peer.client_id)
                && !pair.failed && now.saturating_duration_since(pair.sampled) <= FRESH
            {
                pair_generation = [pair.relay_generation, pair.direct_generation];
                for (i, ms) in [pair.relay_rtt_ms, pair.direct_rtt_ms].into_iter().enumerate() {
                    let valid = if i == 0 { !s.relay_recovering && !s.local_only }
                        else { s.routes.iter().any(|r| r.client_id == peer.client_id && s.direct_available(r)) };
                    if valid && pair_generation[i].is_some()
                        && pair.evidence[i].3.is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_secs(10))
                    {
                        pair_rtt[i] = ms;
                    }
                }
            }
            MemberPoint {
                id: peer.client_id, epoch: peer.game_epoch, probe_ms,
                pair_rtt, pair_generation,
                timed_out: path.is_some_and(|p| p.probe_timed_out),
                timeouts: path.map(|p| p.probe_timeouts),
                gaps: path.map(|p| p.flows.iter().map(|f| f.missing_window).sum()),
                traffic,
            }
        }).collect();
        points.push(TrendPoint {
            at: now,
            pong_at: s.last_pong_at,
            relay_recoveries: s.relay_recoveries,
            relay_ms: s.last_pong_at.filter(|t| !s.local_only && !s.relay_recovering
                && !s.recovery.awaiting_pong() && now.saturating_duration_since(*t) <= FRESH)
                .and(s.ping_ms),
            sent_per_sec: rates.map(|(sent, _)| sent),
            received_per_sec: rates.map(|(_, received)| received),
            members, counters, hook_at, ipc_recoveries: s.ipc_recoveries,
        });
        Self { segment, points }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finding {
    Info,
    Activity,
    Attention,
    Interrupted,
}

#[derive(Clone, Debug)]
pub struct SessionBrief {
    pub finding: Finding,
    pub title: &'static str,
    pub action: &'static str,
    pub coverage: String,
    pub relay: String,
    pub recovery: String,
    pub traffic: String,
    pub members: Vec<MemberBrief>,
    pub omitted: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Idle,
    SendOnly,
    ReceiveOnly,
    Both,
}

#[derive(Clone, Debug)]
pub struct MemberBrief {
    pub id: u64,
    pub finding: Finding,
    pub status: &'static str,
    pub probe: String,
    pub activity: String,
    pub history: String,
    backlog: bool,
    dropped: bool,
    direction: Option<Direction>,
}

impl MemberBrief {
    fn describe(peer: &PeerInfo, points: &[TrendPoint], attached: bool, now: Instant) -> Self {
        let mut result = Self {
            id: peer.client_id, finding: Finding::Info,
            status: text!("等待游戏接入", "Waiting for game"), probe: String::new(), activity: String::new(), history: String::new(),
            backlog: false, dropped: false, direction: None,
        };
        if !peer.ready || !attached {
            if !attached && peer.ready {
                result.status = text!("等待本机接入", "Waiting for this game");
            }
            return result;
        }
        let Some((latest, rest)) = points.split_last() else {
            result.status = text!("等待新采样", "Awaiting a fresh sample");
            return result;
        };
        let Some(member) = latest.member(peer) else {
            result.status = text!("等待成员采样", "Awaiting peer sample");
            return result;
        };
        result.probe = if member.timed_out {
            text!("成员 TCP 探测超时", "Peer TCP probe timed out").into()
        } else if let Some(ms) = member.probe_ms {
            text_format!("成员 TCP 往返 {ms} ms", "Peer TCP round trip {ms} ms")
        } else if member.gaps.is_some() {
            text!("等待探测回复", "Awaiting probe reply").into()
        } else {
            text!("成员探测不可用", "Peer probe unavailable").into()
        };
        if let Some(gaps) = member.gaps.filter(|&n| n > 0) {
            result.probe.push_str(&text_format!(" · 窗口缺号 {gaps}", " · {gaps} gaps in window"));
        }
        if peer.status.is_some() {
            let age = peer.status_updated.map(|at| now.saturating_duration_since(at));
            if age.is_none_or(|d| d > Duration::from_secs(10)) {
                result.probe.push_str(&age.map_or_else(
                    || text!(" · 成员状态未知", " · Peer status unknown").to_owned(),
                    |d| text_format!(" · 成员报告为 {} 秒前，当前状态未知", " · Peer report {}s old; current status unknown", d.as_secs()),
                ));
            }
        }
        // 同一次五秒探测会出现在多条采样里。只用探测器的累计值算次数。
        if let Some(total) = member.timeouts {
            let mut start = latest.at;
            let mut count = total;
            let mut peak = member.probe_ms;
            for earlier in rest.iter().rev() {
                if start.saturating_duration_since(earlier.at) >= SAMPLE_GAP { break; }
                let Some(sample) = earlier.member(peer) else { break; };
                let Some(prior) = sample.timeouts.filter(|n| *n <= count) else { break; };
                start = earlier.at;
                count = prior;
                peak = peak.max(sample.probe_ms);
            }
            let secs = latest.at.duration_since(start).as_secs();
            let timeouts = total - count;
            if secs > 0 && (timeouts > 0 || peak.is_some() || member.timed_out) {
                result.history = text_format!("近 {secs} 秒 · 新增探测超时 {timeouts} 次",
                    "Last {secs}s · {timeouts} new probe timeouts");
                if let Some(ms) = peak {
                    result.history.push_str(&text_format!(" · 最高 {ms} ms", " · Peak {ms} ms"));
                }
            }
        }
        if let Some(current) = &member.traffic {
            // 两次 UI 或采样轮询可能看到同一份游戏报告。只有报告真的向前推进才能说“未读取”。
            let mut baseline = None;
            let mut after = current;
            let mut next = latest.at;
            for earlier in rest.iter().rev() {
                if next.saturating_duration_since(earlier.at) >= SAMPLE_GAP { break; }
                next = earlier.at;
                if latest.at.saturating_duration_since(earlier.at) > Duration::from_secs(10) { break; }
                let Some(before) = earlier.member(peer).and_then(|m| m.traffic.as_ref()) else { break; };
                if before.sent > after.sent || before.received > after.received
                    || before.consumed > after.consumed || before.dropped > after.dropped
                {
                    break;
                }
                if let (Some(first), Some(last)) = (earlier.hook_at, latest.hook_at) {
                    let elapsed = last.saturating_duration_since(first);
                    if elapsed > Duration::from_secs(10) { break; }
                    if !elapsed.is_zero() {
                        baseline = Some((elapsed.as_secs_f32(), before));
                        // 只取卡住的尾段；窗口前半段的正常读取不能掩盖刚停下的游戏。
                        if elapsed >= Duration::from_secs(2) && current.oldest_ms >= 2000
                            && current.received > before.received
                            && current.consumed == before.consumed && current.queued > before.queued
                        {
                            result.backlog = true;
                            break;
                        }
                    }
                }
                after = before;
            }
            if let Some((secs, before)) = baseline {
                let sent = current.sent - before.sent;
                let incoming = current.received - before.received;
                let consumed = current.consumed - before.consumed;
                result.activity = text_format!(
                    "近 {secs:.1} 秒 · 本机入队发送 {sent} · 来包 {incoming} · 游戏取走 {consumed} · 待读 {} → {}",
                    "{secs:.1}s · Queued to send {sent} · In {incoming} · Read {consumed} · Pending {} → {}",
                    before.queued, current.queued
                );
                let dropped = current.dropped - before.dropped;
                if dropped > 0 {
                    result.dropped = true;
                    result.activity.push_str(&text_format!(" · 本机丢弃 {dropped}", " · Dropped locally {dropped}"));
                }
                // 避免根据单秒内的先后顺序给刚进房的成员贴上单向标签。
                if secs >= 3.0 {
                    result.direction = Some(match (sent, incoming) {
                        (0, 0) => Direction::Idle,
                        (0, _) => Direction::ReceiveOnly,
                        (_, 0) => Direction::SendOnly,
                        _ => Direction::Both,
                    });
                }
            } else {
                result.activity = text_format!("待读 {} · 等待下一份游戏报告", "Pending {} · Waiting for another game sample", current.queued);
            }
        } else {
            result.activity = text!("暂无近期游戏报告", "No recent game sample").into();
        }
        (result.finding, result.status) = if member.traffic.as_ref().is_some_and(|g| g.failed) {
            (Finding::Interrupted, text!("成员会话中断", "Peer session interrupted"))
        } else if result.backlog {
            (Finding::Attention, text!("本机待读增加", "Local backlog growing"))
        } else if result.dropped {
            (Finding::Attention, text!("本机有丢弃", "Local drops"))
        } else if member.timed_out {
            (Finding::Attention, text!("探测未回应", "Probe timeout"))
        } else if member.gaps.is_some_and(|n| n > 0) {
            (Finding::Attention, text!("近期有缺号", "Sequence gaps"))
        } else if let Some(direction) = result.direction {
            match direction {
                Direction::Idle => (Finding::Info, text!("暂无游戏收发", "No game traffic")),
                Direction::SendOnly => (Finding::Info, text!("仅本机入队发送", "Outgoing only")),
                Direction::ReceiveOnly => (Finding::Info, text!("只有来包", "Incoming only")),
                Direction::Both => (Finding::Activity, text!("本机有发送入队和来包", "Outgoing queued and incoming data")),
            }
        } else if member.probe_ms.is_some() {
            (Finding::Info, text!("探测有回应", "Probe answered"))
        } else {
            (Finding::Info, text!("游戏已接入", "Game attached"))
        };
        result
    }
}

impl SessionBrief {
    pub fn from_snapshot(s: &Snapshot, now: Instant) -> Self {
        let points = s.trend_points(now);
        let current = s.current_traffic(points);
        let attached = !s.ipc_recovering && (s.phase == Phase::Ready
            || (s.trusted && s.relay_recovering && s.peers.iter().any(|p| p.is_self && p.game_epoch != 0)));
        let mut peers = s.peers.iter().filter(|p| !p.is_self && s.can_sample());
        let members = peers.by_ref().take(MAX_MEMBERS)
            .map(|p| {
                let mut brief = MemberBrief::describe(p, current, attached, now);
                if s.trusted || s.local_only {
                    brief.probe.clear();
                    brief.history.clear();
                    if s.pairs.iter().any(|pair| pair.member == p.client_id && pair.failed) {
                        brief.finding = Finding::Interrupted;
                        brief.status = text!("可靠投递中断", "Reliable delivery stopped");
                    } else if s.routes.iter().any(|r| r.client_id == p.client_id && r.kind == crate::RouteKind::Missing) {
                        brief.finding = Finding::Attention;
                        brief.status = text!("路径暂不可用", "Path unavailable");
                    } else if !p.ready && attached {
                        brief.status = text!("等待游戏通路就绪", "Waiting for game path");
                    }
                }
                brief
            }).collect::<Vec<_>>();
        let omitted = peers.count();
        let coverage = if let (Some(first), Some(last)) = (points.first(), points.last()) {
            let span = last.at.duration_since(first.at).as_secs();
            let age = now.saturating_duration_since(last.at).as_secs_f32();
            let n = points.len();
            text_format!(
                "本机最近 {span} 秒 · {n} 个采样点 · 末次采样距今 {age:.1} 秒",
                "{span}s observed locally · {n} samples · Latest {age:.1}s ago"
            )
        } else {
            text!("本次连接暂无有效的近期采样", "No recent samples for this connection").into()
        };
        let recovery = match (s.relay_recoveries, s.ipc_recoveries) {
            _ if s.phase == Phase::Stopped => String::new(),
            (0, 0) => String::new(),
            (_, game) if s.local_only => text_format!("本机游戏通信恢复 {game} 次。", "Local game link restored {game} times."),
            (relay, game) => text_format!(
                "本次启用后恢复过服务器连接 {relay} 次、本机游戏通信 {game} 次。请在游戏中确认进度。",
                "Since start: {relay} Relay and {game} local game link recoveries. Check progress in the game."
            ),
        };
        let relay = if s.local_only { String::new() } else { relay_window(current) };
        let recent = recent_traffic(current);
        let (finding, title, action) = explain(s, now, &members, recent);
        let traffic = match recent {
            Some((secs, sent, received)) if s.trusted || s.local_only => text_format!(
                "近 {secs} 秒 · 逻辑发送入队 {sent} 包 · 写入本机游戏通信 {received} 包（不等于游戏已取走）",
                "Last {secs}s · {sent} game packets queued to send · {received} written to game IPC (not necessarily read)"
            ),
            Some((secs, sent, received)) => text_format!(
                "近 {secs} 秒 · 游戏数据发出 {sent} 包，转给本机游戏 {received} 包",
                "Last {secs}s · Sent {sent} game packets, forwarded {received} to the local game"
            ),
            None if attached => text!("正在采集游戏收发数据", "Collecting game traffic samples").into(),
            None => String::new(),
        };
        Self { finding, title, action, coverage, relay, recovery, traffic, members, omitted }
    }
}

fn relay_window(points: &[TrendPoint]) -> String {
    let Some(last) = points.last() else { return String::new(); };
    let Some(peak) = points.iter().filter(|p| p.relay_ms.is_some()).max_by_key(|p| p.relay_ms) else {
        return text!("还没有服务器延迟样本", "No Relay latency samples yet").into();
    };
    let max = peak.relay_ms.unwrap();
    let min = points.iter().filter_map(|p| p.relay_ms).min().unwrap();
    let age = last.at.duration_since(peak.at).as_secs();
    let seconds = last.at.duration_since(points[0].at).as_secs();
    if seconds == 0 {
        return text_format!("本机到服务器 {max} ms", "Local to Relay: {max} ms");
    }
    let range = max - min;
    let mut description = text_format!(
        "近 {seconds} 秒 · 服务器往返 {min}–{max} ms · 高低差 {range} ms · 峰值距采样末尾 {age} 秒",
        "{seconds}s · Relay RTT {min}–{max} ms · Spread {range} ms · Peak {age}s before last sample"
    );
    // 同一个 Pong 可能连续出现于多个采样点。按实际应答时刻去重，不合并每秒的分位数。
    let mut last_pong = None;
    let mut readings = points.iter().filter_map(|p| {
        let value = p.relay_ms?;
        if p.pong_at == last_pong { return None; }
        last_pong = p.pong_at;
        Some(value)
    }).collect::<Vec<_>>();
    let n = readings.len();
    if n >= 50 {
        readings.sort_unstable();
        let rank = |percent: usize| readings[(n * percent).div_ceil(100) - 1];
        description.push_str(&text_format!(" · 已采到 {n} 次往返，P50/P95/P99：{}/{}/{} ms",
            " · {n} distinct replies sampled, P50/P95/P99: {}/{}/{} ms", rank(50), rank(95), rank(99)));
    }
    description
}

fn recent_traffic(points: &[TrendPoint]) -> Option<(u64, u64, u64)> {
    let (last, rest) = points.split_last()?;
    let (sent, received) = last.counters?;
    let mut delta = None;
    let mut after = (sent, received);
    let mut next = last.at;
    for point in rest.iter().rev() {
        if next.saturating_duration_since(point.at) >= SAMPLE_GAP { break; }
        next = point.at;
        let age = last.at.duration_since(point.at);
        if age > Duration::from_secs(10) { break; }
        let Some((a, b)) = point.counters else { break; };
        if a > after.0 || b > after.1 { break; }
        delta = Some((age.as_secs(), sent - a, received - b));
        after = (a, b);
    }
    delta
}

// 用同一组判断生成面板与现场摘要。优先给能改变下一步的事实，而不按延迟给队友排位。
fn explain(s: &Snapshot, now: Instant, members: &[MemberBrief], recent: Option<(u64, u64, u64)>)
    -> (Finding, &'static str, &'static str)
{
    use Finding::*;
    if s.phase == Phase::Stopped {
        return (Info, text!("当前未联机", "Offline"),
            text!("启用原版联机后开始记录。断开后保留的计数属于上次连接。", "Go online to start sampling. Retained totals belong to the previous connection."));
    }
    if matches!(s.phase, Phase::Failed | Phase::RestartRequired) {
        return (Interrupted,
            if s.phase == Phase::RestartRequired { text!("本机游戏接入已中断", "Local game link interrupted") }
            else { text!("连接已停止", "Connection stopped") },
            text!("请按「连接检查」中的提示处理。", "Follow the instructions in Checks."));
    }
    if let Some(notice) = s.trusted_recovery_notice(now).or_else(|| s.recovery_notice(now)) {
        return notice;
    }
    if s.ipc_slow {
        return (Attention, text!("本机游戏通信不畅", "Local game link is slow"),
            text!("先保留游戏，等待本地通信恢复。若仍卡住，请记录现场。", "Keep the game open while the local link recovers. Capture a freeze if it persists."));
    }
    match s.phase {
        Phase::Connecting if s.local_only => return (Info, text!("正在建立本地入口", "Opening local entry"),
            text!("等待本地监听与成员互证。请保持所选网卡在线。", "Waiting for the listener and peer authentication. Keep the selected adapter connected.")),
        Phase::Connecting => return (Info, text!("正在连接服务器", "Connecting to the Relay"),
            text!("正在等待服务器答复，还不能判断成员或游戏状态。", "Waiting for a reply. Peer and game status are not known yet.")),
        Phase::WaitingForGame | Phase::Attaching => return (Info,
            text!("等待本机游戏接入", "Waiting for your game"),
            text!("请从选定的 Steam 环境启动游戏。接入后才有游戏收发数据。", "Start the game from the selected Steam installation. Traffic appears after attachment.")),
        _ => {}
    }
    if s.peer_faults > 0 || members.iter().any(|p| p.finding == Interrupted) {
        return (Interrupted, text!("部分成员的游戏通信已中断", "A peer session was interrupted"),
            text!("核对下方成员状态，其他连接可能仍正常。请相关好友也记录现场。", "Check the affected peers below. Other links may still work. Ask those friends to capture the same incident."));
    }
    if members.iter().any(|m| m.backlog) {
        return (Attention, text!("有新来包，但本机游戏没有取走", "Incoming packets are waiting for the local game"),
            text!("先保存现场，检查本机游戏是否暂停或卡住。此现象不能直接归因于服务器。", "Capture the incident and check whether your game is paused or stuck. This alone does not implicate the Relay."));
    }
    if members.iter().any(|m| m.dropped) {
        return (Attention, text!("本机游戏接入端丢弃了部分来包", "Some incoming packets were dropped locally"),
            text!("先记录现场，核对本机取包和待读变化。本地丢弃与公网丢包是两回事。", "Capture the incident and check local reads and pending packets. Local drops are not Internet packet loss."));
    }
    if s.local_only && s.routes.iter().any(|r| r.kind == crate::RouteKind::Missing) {
        return (Attention, text!("部分本地路径不可用", "Some local paths are unavailable"),
            text!("相关双方请核对网卡与路由。其他成员不会转发；需要中继时另建在线组。", "Check adapters and routes at both ends. Peers will not relay traffic. Create a separate online group if relay is needed."));
    }
    if members.iter().any(|m| m.finding == Attention) {
        return (Attention, text!("部分成员的连接需要核对", "Check individual peer links"),
            text!("查看下方异常，请对应好友也记录现场。探测超时或窗口缺号不能单独证明丢包。", "Check the affected peers below and ask them to capture the incident. Probe timeouts or sequence gaps alone do not prove packet loss."));
    }
    if recent.is_some_and(|(_, sent, received)| s.bidirectional_since_restore(now, sent, received)) {
        return (Activity, text!("已重新观察到双向游戏收发", "Two-way game traffic observed again"),
            text!("请在游戏中确认画面是否继续。", "Check whether gameplay is advancing."));
    }
    if !s.local_only && !s.trusted {
        let (quality, reason) = crate::connection_quality(s, now);
        if matches!(quality, crate::Quality::Abnormal | crate::Quality::Unstable) {
            return (Attention, reason, text!("请记录现场并对照近期变化。通信恢复后仍需在游戏中确认进度。", "Capture the incident and compare recent samples. Check in-game progress after recovery."));
        }
    }
    if !s.peers.iter().any(|p| !p.is_self && p.ready) {
        if s.local_only {
            return (Info, text!("等待本地伙伴接入", "Waiting for local peers"),
                text!("请在线成员分享有效邀请。双方确认就绪后在原版大厅邀请。", "Share a valid invitation from a connected member. Invite in the original lobby once both ends are ready."));
        }
        return (Info, text!("等待好友接入游戏", "Waiting for a friend's game"),
            text!("少了朋友？核对服务器与完整组码；已经同组的朋友还需要启动游戏。", "Check the server and full group code. Friends already in the group still need to launch the game."));
    }
    if s.peers.iter().any(|p| !p.is_self && !p.ready) {
        return (Info, text!("还有好友未接入游戏", "Some friends are not attached yet"),
            text!("已入组不等于已接入。请等待中的好友核对 Steam 账号并启动对应的游戏。", "Joining a group is not game attachment. Ask waiting friends to check their Steam account and launch the game."));
    }
    if members.iter().any(|m| m.direction == Some(Direction::Both))
        && members.iter().any(|m| m.direction.is_some_and(|d| d != Direction::Both))
    {
        return (Info, text!("各成员的游戏收发情况不同", "Game traffic differs by peer"),
            text!("请只有单向或暂无收发的好友确认是否已进房、画面是否推进。不同方向本身不代表掉线。", "Ask peers with one-way or no recent traffic to check that they joined and the game is advancing. This alone does not mean a disconnect."));
    }
    match recent {
        None => (Info, text!("等待有效的收发样本", "Waiting for traffic samples"),
            text!("接入、重连或换局后会重新采样。暂无数据不表示网络中断。", "Sampling restarts after attachment, a reconnect or a new game. Missing samples do not mean an outage.")),
        Some((_, 0, 0)) => (Info, text!("近期未观察到游戏收发", "No recent game traffic observed"),
            text!("停在菜单时可能没有数据。若已开局，请核对版本与 Crossplay 设置；工具无法读取该开关。", "Menus may be idle. If already playing, compare game versions and Crossplay settings. The switch is not detected here.")),
        Some((secs, 0, _)) | Some((secs, _, 0)) => (if secs < 3 { Info } else { Attention },
            text!("近期只观察到单向游戏数据", "Recent game traffic is one-way"),
            text!("请对照各成员的收发和游戏画面，单向活动不一定是故障。", "Compare individual traffic with what each player sees. One-way activity is not conclusive.")),
        Some(_) if s.trusted || s.local_only => (Activity,
            text!("有发送入队和本机来包", "Outgoing queued and incoming data"),
            text!("入队不代表已写出或送达。请核对下方各成员的路径和游戏取包。", "Queueing is not a write or delivery. Check each peer’s path and game reads below.")),
        Some(_) => (Activity, text!("近期有游戏数据收发", "Game traffic observed in both directions"),
            text!("这是本机的收发总量，不代表每位好友均已进房或画面同步。", "These are local totals, not proof that every friend joined or that gameplay is in sync.")),
    }
}
