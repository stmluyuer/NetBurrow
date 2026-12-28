//! 只带本机观察与分类。主循环把 member 换成匿名席位后才发布。
use super::{Link, Route, elapsed_ms};
use crate::{PacketCount, text, text_format};
use std::{fmt::Write, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    Relay,
    Direct,
}

impl Path {
    pub(super) fn index(self) -> usize {
        match self {
            Self::Relay => 0,
            Self::Direct => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Relay => text!("中继", "Relay"),
            Self::Direct => text!("直连", "Direct"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Only,
    Comparing,
    Keep,
    Cooling,
    Unavailable,
    Rebuilt,
    Lost,
    Stalled,
    Faster,
    Steadier,
    Limit,
    Expired,
    Rejected,
    Stale,
    RemoteFault,
}

impl Reason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Only => text!("使用可用路径", "Using available path"),
            Self::Comparing => text!("正在同期比较", "Comparing both paths"),
            Self::Keep => text!("没有足够依据切换", "No clear advantage"),
            Self::Cooling => text!("暂缓质量切换", "Holding current path"),
            Self::Unavailable => text!("暂无可用路径", "No available path"),
            Self::Rebuilt => text!("路径已重建", "Path rebuilt"),
            Self::Lost => text!("原路径已失效", "Previous path unavailable"),
            Self::Stalled => text!("原路径持续无进展", "Previous path stalled"),
            Self::Faster => text!("同期往返更快", "Lower comparable RTT"),
            Self::Steadier => text!("同期波动或积压更小", "Less jitter or congestion"),
            Self::Limit => text!("可靠待发超限，已隔离", "Reliable queue full; isolated"),
            Self::Expired => text!("可靠交付超时，已隔离", "Reliable delivery timed out; isolated"),
            Self::Rejected => text!("本机交付被拒绝，已隔离", "Local handoff rejected; isolated"),
            Self::Stale => text!("游戏绑定已失效", "Game binding expired"),
            Self::RemoteFault => text!("对端报告交付中断", "Peer reported delivery failure"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PairSnapshot {
    pub member: u64,
    pub sampled: Instant,
    /// 当前选择。只有 last_tx 有值，才观察到本代路线承载过游戏片。
    pub outbound: Option<Path>,
    pub inbound: Option<Path>,
    pub last_tx: Option<Instant>,
    pub last_rx: Option<Instant>,
    pub previous: Option<Path>,
    pub changed: Option<Instant>,
    pub switches: u64,
    pub reason: Reason,
    pub switch_reason: Option<Reason>,
    pub failed: bool,
    pub first_ack_ms: Option<u64>,
    /// 从失去最后一路到重新开放路径的时长。直接切到可用替代路径时为 0。
    pub restored_ms: Option<u64>,
    pub pending: usize,
    pub pending_bytes: usize,
    pub pending_from: Option<u64>,
    pub pending_to: Option<u64>,
    pub oldest_ms: Option<u64>,
    pub last_progress: Option<Instant>,
    pub last_ack: Option<Instant>,
    pub last_admission: Option<Instant>,
    pub blocked_at: Option<Instant>,
    pub peer_blocked: Option<Instant>,
    pub acknowledged: u64,
    pub accepted: u64,
    pub logical_sent: PacketCount,
    pub logical_received: PacketCount,
    pub retransmitted: PacketCount,
    pub recovered: PacketCount,
    pub dropped: u64,
    pub invalid: u64,
    pub probe: PacketCount,
    pub control: PacketCount,
    pub submitted_direct: PacketCount,
    pub submitted_relay: PacketCount,
    /// 逐对封装帧完成通道写入，不代表对端接纳，更不等于底层 UDP 或 TLS 字节。
    pub written_direct: PacketCount,
    pub written_relay: PacketCount,
    pub relay_rtt_ms: Option<u64>,
    pub direct_rtt_ms: Option<u64>,
    /// 仅用于趋势图断线，不能作为日志编号。
    pub relay_generation: Option<u64>,
    pub direct_generation: Option<u64>,
    /// 本代探测尝试、未答/拒绝、游戏提交遇阻和最后同路回显，顺序为中继、直连。
    pub evidence: [(u64, u64, u64, Option<Instant>); 2],
}

impl Link {
    pub(super) fn summary(&self, now: Instant) -> PairSnapshot {
        let pending = self.tx.pending();
        let selected = self.router.selected.filter(|_| self.failure.is_none());
        let writes = self.tx.writes.counts();
        PairSnapshot {
            member: self.remote.client_id,
            sampled: now,
            outbound: selected.map(Route::path),
            inbound: self.received.map(|(r, _)| r.path()).filter(|_| self.failure.is_none()),
            last_tx: selected.and_then(|r| writes.data_at[r.index()])
                .filter(|t| self.router.changed.is_none_or(|at| *t >= at)),
            last_rx: self.received.map(|(_, at)| at),
            previous: self.router.previous,
            changed: self.router.changed,
            switches: self.router.switches,
            reason: self.failure.unwrap_or(self.router.reason),
            switch_reason: self.router.switch_reason,
            failed: self.failure.is_some(),
            first_ack_ms: self.router.first_ack_ms,
            restored_ms: self.router.restored_ms,
            pending: pending.packets as usize,
            pending_bytes: pending.bytes as usize,
            pending_from: (pending.packets > 0).then(|| self.tx.acked + 1),
            pending_to: (pending.packets > 0).then(|| self.tx.acked + pending.packets),
            oldest_ms: self.tx.oldest().map(|at| elapsed_ms(now, at)),
            last_progress: self.tx.last_ack.max(self.rx.last_admission),
            last_ack: self.tx.last_ack,
            last_admission: self.rx.last_admission,
            blocked_at: self.rx.blocked_at,
            peer_blocked: self.tx.peer_blocked,
            acknowledged: self.tx.acked,
            accepted: self.rx.accepted,
            logical_sent: self.tx.logical,
            logical_received: self.rx.logical,
            retransmitted: writes.retransmitted,
            recovered: self.tx.recovered,
            dropped: self.tx.dropped + self.rx.dropped,
            invalid: self.rx.invalid,
            probe: writes.probe,
            control: writes.control,
            submitted_direct: self.submitted[Path::Direct.index()],
            submitted_relay: self.submitted[Path::Relay.index()],
            written_direct: writes.frames[Path::Direct.index()],
            written_relay: writes.frames[Path::Relay.index()],
            relay_rtt_ms: self.router.rtt(Path::Relay, now),
            direct_rtt_ms: self.router.rtt(Path::Direct, now),
            relay_generation: self.router.generation(Path::Relay),
            direct_generation: self.router.generation(Path::Direct),
            evidence: [Path::Relay, Path::Direct].map(|path| self.router.counters(path, now)),
        }
    }
}

impl PairSnapshot {
    /// 给玩家看的方向只描述观察事实。没有取包报告时不能从网络回执推断已读。
    pub fn summary(&self) -> String {
        let mut line = if self.failed {
            self.reason.label().to_owned()
        } else {
            let now = Instant::now();
            let out = self.outbound.map(Path::label).unwrap_or(text!("不可用", "Unavailable"));
            let incoming = self.inbound.map(Path::label).unwrap_or(text!("未观察到", "Not seen"));
            let sending = if self.last_tx.is_some_and(|t| elapsed_ms(now, t) < 10_000) {
                text_format!("发送 {out}", "Send {out}")
            } else {
                text_format!("发送选路 {out}", "Selected {out}")
            };
            let receiving = if self.last_rx.is_some_and(|t| elapsed_ms(now, t) >= 10_000) {
                text_format!("上次接收 {incoming}", "Last received {incoming}")
            } else {
                text_format!("接收 {incoming}", "Receive {incoming}")
            };
            let why = self
                .switch_reason
                .filter(|reason| {
                    !matches!(reason, Reason::Unavailable)
                        && self.changed.is_some_and(|at| elapsed_ms(now, at) < 10_000)
                })
                .unwrap_or(self.reason)
                .label();
            text_format!("{sending} / {receiving} · {why}", "{sending} / {receiving} · {why}")
        };
        if let (Some(a), Some(b)) = (self.pending_from, self.pending_to) {
            if self.failed {
                line.push_str(&text_format!(" · {a}–{b} 结果未知", " · {a}–{b} outcome unknown"));
            } else {
                let count = self.pending;
                line.push_str(&text_format!(" · {count} 条待确认", " · {count} pending"));
            }
        }
        line
    }

    /// 技术报告从采样时刻计算年龄；不写原始成员号、Steam、游戏代次、网络地址或绝对时刻。
    pub fn diagnostic(&self) -> String {
        let age = |at: Option<Instant>| at.map(|t| elapsed_ms(self.sampled, t));
        let mut s = format!(
            "out={:?} in={:?} tx_age_ms={:?} rx_age_ms={:?} reason={:?} previous={:?} switch={:?} change_age_ms={:?} switches={} restored_ms={:?} next_ack_ms={:?}",
            self.outbound,
            self.inbound,
            age(self.last_tx),
            age(self.last_rx),
            self.reason,
            self.previous,
            self.switch_reason,
            age(self.changed),
            self.switches,
            self.restored_ms,
            self.first_ack_ms,
        );
        let _ = write!(
            s,
            " failed={} pending={}/{} range={:?}..{:?} oldest_ms={:?} acked={} accepted={} ack_age_ms={:?} admission_age_ms={:?} blocked_ms={:?} peer_block_age_ms={:?}",
            self.failed,
            self.pending,
            self.pending_bytes,
            self.pending_from,
            self.pending_to,
            self.oldest_ms,
            self.acknowledged,
            self.accepted,
            age(self.last_ack),
            age(self.last_admission),
            age(self.blocked_at),
            age(self.peer_blocked),
        );
        for (label, count) in [
            ("logical_out", self.logical_sent),
            ("logical_in", self.logical_received),
            ("retransmitted_chunks", self.retransmitted),
            ("recovered", self.recovered),
            ("probe", self.probe),
            ("control", self.control),
            ("direct_enqueued", self.submitted_direct),
            ("relay_enqueued", self.submitted_relay),
            ("direct_completed", self.written_direct),
            ("relay_completed", self.written_relay),
        ] {
            let _ = write!(s, " {label}={}/{}", count.packets, count.bytes);
        }
        let _ = write!(s, " realtime_dropped={} conflicts={}", self.dropped, self.invalid);
        for ((name, rtt), (attempts, failed, busy, last)) in
            [("relay", self.relay_rtt_ms), ("direct", self.direct_rtt_ms)].into_iter().zip(self.evidence)
        {
            let _ = write!(
                s,
                " {name}_rtt_ms={rtt:?} {name}_attempts={attempts} {name}_failed={failed} {name}_busy={busy} {name}_echo_age_ms={:?}",
                age(last),
            );
        }
        s
    }
}
