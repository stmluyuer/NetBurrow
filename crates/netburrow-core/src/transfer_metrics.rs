//! 原版转发的区间计数。只保存本机时刻和数据量，不保存包、成员身份或远端时钟。
use crate::IoSample;
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacketCount {
    pub packets: u64,
    /// 游戏计数按载荷算，逐对链路计数按已提交或写出的帧长算。
    pub bytes: u64,
}

impl PacketCount {
    pub(crate) fn add(&mut self, bytes: usize) {
        self.packets += 1;
        self.bytes += bytes as u64;
    }

    fn merge(&mut self, next: Self) {
        self.packets += next.packets;
        self.bytes += next.bytes;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TransferMetrics {
    pub(crate) paired: bool,
    pub(crate) local_only: bool,
    pub(crate) tcp_out: IoSample,
    pub(crate) tcp_in: IoSample,
    pub(crate) udp_in: IoSample,
    pub(crate) ipc_out: IoSample,
    pub(crate) ipc_in: IoSample,
    pub reliable: PacketCount,
    pub oversized: PacketCount,
    pub eligible: PacketCount,
    pub tcp_preferred: PacketCount,
    pub udp_unbound: PacketCount,
    pub udp_after_resume: PacketCount,
    pub udp_attempted: PacketCount,
    pub udp_written: PacketCount,
    pub udp_busy: PacketCount,
    pub udp_busy_at: Option<Instant>,
    pub udp_failed: PacketCount,
    pub recovery_skipped: PacketCount,
    /// 只由写出回调累计。直连为 UDP 载荷，安全中继为应用帧，均不代表对端接纳。
    pub wire_direct: PacketCount,
    pub wire_relay: PacketCount,
    /// 关系结束时仍未收到确认；不能据此推断从未送达。
    pub pair_unknown: PacketCount,
    pub observed_at: Option<Instant>,
    pub ipc_observed: bool,
    pub udp_observed: bool,
    pub last_incoming_at: Option<Instant>,
    pub max_incoming_gap_ms: u64,
    pub tick_count: u64,
    pub max_tick_ms: u64,
    pub max_tick_at: Option<Instant>,
    pub lock_count: u64,
    pub max_lock_ms: u64,
    pub max_lock_at: Option<Instant>,
}

impl TransferMetrics {
    pub(crate) fn written_pair(&mut self, direct: bool, packets: u64, bytes: u64) {
        let dest = if direct { &mut self.wire_direct } else { &mut self.wire_relay };
        dest.merge(PacketCount { packets, bytes });
    }

    pub(crate) fn reset_interval(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn lock_wait(&mut self, started: Instant) {
        self.lock_count += 1;
        let ms = started.elapsed().as_millis() as u64;
        if ms > self.max_lock_ms {
            self.max_lock_ms = ms;
            self.max_lock_at = Some(started);
        }
    }

    pub(crate) fn tick(&mut self, previous: Instant, now: Instant) {
        self.tick_count += 1;
        let ms = now.saturating_duration_since(previous).as_millis() as u64;
        if ms > self.max_tick_ms {
            self.max_tick_ms = ms;
            self.max_tick_at = Some(previous);
        }
    }

    /// 两路同时有包时，不把单条路径的静默算成整个客户端的空窗。
    pub(crate) fn incoming(&mut self, previous: Option<Instant>) -> Option<Instant> {
        let tcp = self.tcp_in.first_accepted_at;
        let udp = self.udp_in.first_accepted_at;
        let first = tcp.into_iter().chain(udp).min();
        if let (Some(last), Some(start)) = (previous, first) {
            self.max_incoming_gap_ms = start.saturating_duration_since(last).as_millis() as u64;
        }
        if tcp.is_none() || udp.is_none() {
            self.max_incoming_gap_ms = self.max_incoming_gap_ms
                .max(self.tcp_in.max_accept_gap_ms).max(self.udp_in.max_accept_gap_ms);
        }
        self.last_incoming_at = previous.max(self.tcp_in.last_accepted_at).max(self.udp_in.last_accepted_at);
        first
    }

    /// 计数和短峰值按区间合并，待读量、正在写和待确认量以最后一次采样为准。
    pub(crate) fn merge(&mut self, newer: Self) {
        self.paired |= newer.paired;
        self.local_only |= newer.local_only;
        if newer.observed_at.is_some() {
            self.tcp_out.merge(newer.tcp_out);
            self.tcp_in.merge(newer.tcp_in);
            if newer.udp_observed {
                self.udp_observed = true;
                self.udp_in.merge(newer.udp_in);
            }
            if newer.ipc_observed {
                self.ipc_observed = true;
                self.ipc_out.merge(newer.ipc_out);
                self.ipc_in.merge(newer.ipc_in);
            }
            self.last_incoming_at = newer.last_incoming_at;
            self.observed_at = newer.observed_at;
        }
        self.reliable.merge(newer.reliable);
        self.oversized.merge(newer.oversized);
        self.eligible.merge(newer.eligible);
        self.tcp_preferred.merge(newer.tcp_preferred);
        self.udp_unbound.merge(newer.udp_unbound);
        self.udp_after_resume.merge(newer.udp_after_resume);
        self.udp_attempted.merge(newer.udp_attempted);
        self.udp_written.merge(newer.udp_written);
        self.udp_busy.merge(newer.udp_busy);
        self.udp_busy_at = self.udp_busy_at.or(newer.udp_busy_at);
        self.udp_failed.merge(newer.udp_failed);
        self.recovery_skipped.merge(newer.recovery_skipped);
        self.wire_direct.merge(newer.wire_direct);
        self.wire_relay.merge(newer.wire_relay);
        self.pair_unknown.merge(newer.pair_unknown);
        self.max_incoming_gap_ms = self.max_incoming_gap_ms.max(newer.max_incoming_gap_ms);
        self.tick_count += newer.tick_count;
        self.lock_count += newer.lock_count;
        if newer.max_tick_ms > self.max_tick_ms {
            self.max_tick_ms = newer.max_tick_ms;
            self.max_tick_at = newer.max_tick_at;
        }
        if newer.max_lock_ms > self.max_lock_ms {
            self.max_lock_ms = newer.max_lock_ms;
            self.max_lock_at = newer.max_lock_at;
        }
    }
}
