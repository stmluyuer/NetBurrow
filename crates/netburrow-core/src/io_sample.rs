//! 原版单个收发阶段的区间摘要。时刻只用于本机比较，不带成员身份或载荷。
use netburrow_protocol::resume::WindowSnapshot;
use std::time::Instant;

// 与 max_wait_ms 一样按整毫秒计，最后一桶收纳超过 8 秒的等待。
const WAIT_UPPER_MS: [u64; 15] = [
    0, 1, 2, 4, 8, 16, 32, 64, 125, 250, 500, 1_000, 2_000, 4_000, 8_000,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IoSample {
    // 游戏包按载荷字节计数；拒绝只含容量不足，回收、隔离和失效另计。
    pub accepted_packets: u64,
    pub accepted_bytes: u64,
    pub first_accepted_at: Option<Instant>,
    pub last_accepted_at: Option<Instant>,
    pub max_accept_gap_ms: u64,
    pub rejected_packets: u64,
    pub rejected_bytes: u64,
    pub rejected_at: Option<Instant>,
    pub discarded_packets: u64,
    pub discarded_bytes: u64,
    pub dequeued_packets: u64,
    pub max_wait_ms: u64,
    pub max_wait_at: Option<Instant>,
    pub(crate) wait_buckets: [u64; WAIT_UPPER_MS.len() + 1],
    // 正常写出的游戏包，不含重放。IPC 写口中来自 UDP 的包是其子集。
    pub written_packets: u64,
    pub written_bytes: u64,
    pub udp_packets: u64,
    pub udp_bytes: u64,
    // 所有占用写口的帧都可能阻塞后续发送；重放另按内帧字节计量。
    pub max_write_ms: u64,
    pub max_write_at: Option<Instant>,
    pub replay_frames: u64,
    pub replay_bytes: u64,
    pub replay_ms: u64,
    pub max_ack_ms: u64,
    pub max_ack_at: Option<Instant>,
    // 以下为采样时的即时量，不累加。无等待与等待不足一毫秒分开表示。
    pub queued_packets: u64,
    pub queued_bytes: u64,
    pub oldest_ms: Option<u64>,
    pub writing_ms: Option<u64>,
    pub window: WindowSnapshot,
}

impl IoSample {
    pub(crate) fn accepted(&mut self, bytes: usize, at: Instant) {
        self.accepted_packets += 1;
        self.accepted_bytes += bytes as u64;
        self.first_accepted_at.get_or_insert(at);
        self.include_gap(Some(at));
        self.last_accepted_at = Some(at);
    }

    fn include_gap(&mut self, next: Option<Instant>) {
        if let (Some(last), Some(next)) = (self.last_accepted_at, next) {
            self.max_accept_gap_ms = self.max_accept_gap_ms.max((next - last).as_millis() as u64);
        }
    }

    pub(crate) fn dequeued(&mut self, queued_at: Instant, now: Instant) {
        let ms = (now - queued_at).as_millis() as u64;
        self.dequeued_packets += 1;
        self.wait_buckets[WAIT_UPPER_MS.partition_point(|&upper| upper < ms)] += 1;
        keep_peak(&mut self.max_wait_ms, &mut self.max_wait_at, ms, Some(queued_at));
    }

    /// 按合并后的游戏包数向上取秩。桶上界不超过实测峰值，溢出桶直接取峰值。
    pub(crate) fn wait_percentile_ms(&self, percentile: u64) -> Option<u64> {
        if self.dequeued_packets < 100 || !(1..=100).contains(&percentile) {
            return None;
        }
        let mut rank = (u128::from(self.dequeued_packets) * u128::from(percentile)).div_ceil(100) as u64;
        for (&upper, &count) in WAIT_UPPER_MS.iter().zip(&self.wait_buckets) {
            if rank <= count {
                return Some(upper.min(self.max_wait_ms));
            }
            rank -= count;
        }
        Some(self.max_wait_ms)
    }

    pub(crate) fn write_elapsed(&mut self, start: Instant, now: Instant) {
        keep_peak(
            &mut self.max_write_ms, &mut self.max_write_at,
            (now - start).as_millis() as u64, Some(start),
        );
    }

    /// 按时间顺序合并同一队列的相邻区间；跨区间的来包空窗不能漏算。
    pub(crate) fn merge(&mut self, newer: Self) {
        self.accepted_packets += newer.accepted_packets;
        self.accepted_bytes += newer.accepted_bytes;
        self.include_gap(newer.first_accepted_at);
        self.max_accept_gap_ms = self.max_accept_gap_ms.max(newer.max_accept_gap_ms);
        self.first_accepted_at = self.first_accepted_at.or(newer.first_accepted_at);
        self.last_accepted_at = newer.last_accepted_at.or(self.last_accepted_at);
        self.rejected_packets += newer.rejected_packets;
        self.rejected_bytes += newer.rejected_bytes;
        self.rejected_at = self.rejected_at.or(newer.rejected_at);
        self.discarded_packets += newer.discarded_packets;
        self.discarded_bytes += newer.discarded_bytes;
        self.dequeued_packets += newer.dequeued_packets;
        for (count, extra) in self.wait_buckets.iter_mut().zip(newer.wait_buckets) {
            *count += extra;
        }
        self.written_packets += newer.written_packets;
        self.written_bytes += newer.written_bytes;
        self.udp_packets += newer.udp_packets;
        self.udp_bytes += newer.udp_bytes;
        self.replay_frames += newer.replay_frames;
        self.replay_bytes += newer.replay_bytes;
        self.replay_ms += newer.replay_ms;
        keep_peak(&mut self.max_wait_ms, &mut self.max_wait_at, newer.max_wait_ms, newer.max_wait_at);
        keep_peak(&mut self.max_write_ms, &mut self.max_write_at, newer.max_write_ms, newer.max_write_at);
        keep_peak(&mut self.max_ack_ms, &mut self.max_ack_at, newer.max_ack_ms, newer.max_ack_at);
        self.queued_packets = newer.queued_packets;
        self.queued_bytes = newer.queued_bytes;
        self.oldest_ms = newer.oldest_ms;
        self.writing_ms = newer.writing_ms;
        self.window = newer.window;
    }
}

fn keep_peak(peak: &mut u64, at: &mut Option<Instant>, ms: u64, start: Option<Instant>) {
    if ms > *peak || at.is_none() {
        *peak = ms;
        *at = start;
    }
}
