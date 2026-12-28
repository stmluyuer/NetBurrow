//! 每个方向只有一份逻辑记录。套接字拿走的是暂时的片副本，不能改变确认边界。
use super::{Reason, Route, elapsed_ms, writes::Writes};
use crate::PacketCount;
use netburrow_protocol::{
    MAX_PAYLOAD, Packet,
    delivery::{Body, CHUNK, Fragment},
    is_reliable,
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

// 三对合计不超过 7.5 MiB、3072 条；按对硬分区，慢端用不掉别人的份额。
// 重发最多 8 次完整副本，间隔递增。时间预算也覆盖没有任何可用路径的情况。
const MAX_BYTES: usize = MAX_PAYLOAD * 5 / 2;
const MAX_MESSAGES: usize = 1024;
const MAX_ATTEMPTS: u8 = 9;
const MAX_WAIT: Duration = Duration::from_secs(36);
// 1 MiB 的实时包不会用完整个实时池。额外空间来自同一对的原有总额，
// 可靠队列需要容量时仍可优先回收实时包。
const SMALL_RESERVE: usize = 128 * 1024;

struct Record {
    packet: Packet,
    number: u64,
    created: Instant,
    route: Option<Route>,
    index: u16,
    attempts: u8,
    /// 本轮排完的最早补送时刻和退避间隔；真正的起点还要等在途副本结束。
    due: Option<(Instant, Duration)>,
}

impl Record {
    fn fragment(&self, index: u16) -> Fragment {
        Fragment {
            number: self.number,
            channel: self.packet.channel,
            send_type: self.packet.send_type,
            length: self.packet.payload.len() as u32,
            index,
        }
    }

    fn prepare(&self, route: Route) -> (Body, Ticket) {
        let restart = self.route != Some(route) || self.due.is_some();
        let index = if restart { 0 } else { self.index };
        let f = self.fragment(index);
        let end = self.packet.payload.len().min(f.offset() + CHUNK);
        let data = self.packet.payload[f.offset()..end].to_vec();
        // 片零成功交给出口时才计入本轮；中间片此时已经计入。
        let retry = if restart { self.attempts > 0 } else { self.attempts > 1 };
        (Body::Data(f, data), Ticket { fragment: f, retry, expires: self.deadline() })
    }

    fn deadline(&self) -> Instant {
        let ttl = if is_reliable(self.packet.send_type) {
            MAX_WAIT
        } else if self.packet.payload.len() <= CHUNK {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(1)
        };
        self.created + ttl
    }
}

pub(super) struct Ticket {
    pub fragment: Fragment,
    pub retry: bool,
    pub expires: Instant,
}

#[derive(Default)]
pub(super) struct Sender {
    reliable: VecDeque<Record>,
    realtime: VecDeque<Record>,
    queued_bytes: usize,
    lossy_bytes: usize,
    next_lossy: u64,
    enqueued_through: u64,
    pub writes: Writes,
    pub acked: u64,
    pub last_ack: Option<Instant>,
    pub peer_blocked: Option<Instant>,
    pub logical: PacketCount,
    pub dropped: u64,
    pub recovered: PacketCount,
    prefer_lossy: bool,
    prefer_bulk: bool,
    // 可靠片、实时小包、实时大包分别退避；大的进不去时小的仍能试。
    blocked_until: [Option<Instant>; 3],
    // 只有该路线承载的最早未确认消息才提供压力证据。切换前的等待不归咎于新路线。
    active_since: Option<(Route, Instant)>,
    retired: Option<PacketCount>,
}

impl Sender {
    pub fn pending(&self) -> PacketCount {
        if let Some(count) = self.retired {
            return count;
        }
        PacketCount {
            packets: self.reliable.len() as u64,
            bytes: (self.queued_bytes - self.lossy_bytes) as u64,
        }
    }

    pub fn stop(&mut self) {
        self.retired = Some(self.pending());
        self.writes.stop();
        self.reliable.clear();
        self.realtime.clear();
        self.queued_bytes = 0;
        self.lossy_bytes = 0;
    }

    pub fn oldest(&self) -> Option<Instant> {
        self.reliable.front().map(|r| r.created)
    }

    pub fn has_data(&self) -> bool {
        !self.reliable.is_empty() || !self.realtime.is_empty()
    }

    pub fn demand(&self) -> Option<usize> {
        self.reliable.front().into_iter().chain(self.realtime.front())
            .map(|r| r.packet.payload.len().min(CHUNK))
            .max()
    }

    pub fn progressing(&self, route: Route, now: Instant, since: Instant) -> bool {
        let head = self.reliable.front().and_then(|r| self.writes.progress(r.number, route));
        // 可靠累计接纳和缺口首次写出的新片才算有效进展，重复片不续期。
        head.max(self.last_ack).is_some_and(|at| at >= since && elapsed_ms(now, at) < 1500)
    }

    pub fn waiting_ipc(&self, now: Instant) -> bool {
        self.peer_blocked.is_some_and(|at| elapsed_ms(now, at) < 1500)
    }

    pub fn pressure(&self, now: Instant, route: Route) -> bool {
        let Some((active, since)) = self.active_since else {
            return false;
        };
        if self.waiting_ipc(now) || self.progressing(route, now, since) {
            return false;
        }
        active == route
            && self.reliable.front().is_some_and(|head| {
                // 可靠队列可能连第一片也收不下，实时队列有进展不能掩盖可靠停滞。
                (head.route == Some(route) || self.blocked_until[0].is_some())
                    && elapsed_ms(now, since.max(head.created).max(self.last_ack.unwrap_or(since))) >= 1500
            })
    }

    pub fn blocked(&mut self, number: u64, now: Instant) {
        if self.reliable.front().is_some_and(|r| number == r.number && number <= self.enqueued_through)
            && self.writes.covers(number, number)
        {
            self.peer_blocked = Some(now);
        }
    }

    fn remove_lossy(&mut self, index: usize, dropped: bool) {
        if let Some(record) = self.realtime.remove(index) {
            self.queued_bytes -= record.packet.payload.len();
            self.lossy_bytes -= record.packet.payload.len();
            self.dropped += u64::from(dropped);
        }
    }

    pub fn queue(&mut self, packet: Packet, now: Instant) -> Result<bool, Reason> {
        let reliable = is_reliable(packet.send_type);
        let bytes = packet.payload.len();
        let number = if reliable {
            self.acked.checked_add(self.reliable.len() as u64 + 1)
        } else {
            self.next_lossy.checked_add(1)
        }
        .ok_or(Reason::Limit)?;
        if reliable {
            while !self.realtime.is_empty()
                && (self.queued_bytes + bytes > MAX_BYTES
                    || self.reliable.len() + self.realtime.len() >= MAX_MESSAGES)
            {
                self.remove_lossy(0, true);
            }
            if self.queued_bytes + bytes > MAX_BYTES || self.reliable.len() >= MAX_MESSAGES {
                return Err(Reason::Limit);
            }
        } else {
            let bulk = bytes > CHUNK;
            let small_bytes: usize = self.realtime.iter()
                .map(|r| r.packet.payload.len())
                .filter(|&size| size <= CHUNK)
                .sum();
            let reserve = if bulk { SMALL_RESERVE.saturating_sub(small_bytes) } else { 0 };
            let full = if bulk {
                self.lossy_bytes - small_bytes + bytes > MAX_PAYLOAD
            } else {
                small_bytes + bytes > SMALL_RESERVE
                    || (self.realtime.len() >= 127 && self.lossy_bytes == small_bytes)
            };
            if self.queued_bytes + bytes > MAX_BYTES - reserve
                || full
                || self.realtime.len() >= 128
                || self.realtime.len() + self.reliable.len() >= MAX_MESSAGES
            {
                self.dropped += 1;
                return Ok(false);
            }
        }
        let record = Record {
            packet,
            number,
            created: now,
            route: None,
            index: 0,
            attempts: 0,
            due: None,
        };
        self.queued_bytes += bytes;
        self.logical.add(bytes);
        if reliable {
            self.writes.track(record.fragment(0));
            self.reliable.push_back(record);
        } else {
            self.lossy_bytes += bytes;
            self.next_lossy = number;
            self.realtime.push_back(record);
        }
        Ok(true)
    }

    pub fn tick(&mut self, now: Instant, selected: Option<Route>) -> Result<(), Reason> {
        if self.oldest().is_some_and(|at| now.saturating_duration_since(at) >= MAX_WAIT) {
            return Err(Reason::Expired);
        }
        if self.active_since.map(|(r, _)| r) != selected {
            self.active_since = selected.map(|r| (r, now));
            self.blocked_until = [None; 3];
            // 未提交的不可靠包也不能在断网期间攒成一批重放。
            while !self.realtime.is_empty() {
                self.remove_lossy(0, true);
            }
        }
        // 小包比它前面的大包更早过期。
        self.realtime.retain(|r| {
            if now < r.deadline() {
                return true;
            }
            self.queued_bytes -= r.packet.payload.len();
            self.lossy_bytes -= r.packet.payload.len();
            self.dropped += 1;
            false
        });
        Ok(())
    }

    pub fn next(&mut self, route: Route, now: Instant) -> Result<Option<(Body, Ticket)>, Reason> {
        // 只重送最早缺口；后序消息已完整提交过的，不跟着整窗重放。
        let head = self
            .reliable
            .front()
            .filter(|r| r.route != Some(route) || r.due.is_none_or(|(deadline, _)| now >= deadline));
        let room = self.writes.room(route);
        let ready = |index: usize| room[index] && self.blocked_until[index].is_none_or(|end| now >= end);
        let reliable = head
            .or_else(|| self.reliable.get((self.enqueued_through - self.acked) as usize))
            .filter(|r| {
                if !ready(0) {
                    return false;
                }
                // 没排完的同轮片继续。换路允许立即补缺；同路必须等旧副本全部
                // 写完或被丢弃，且退避从最后一次实际写完起算，避免在慢队列里叠副本。
                if r.route == Some(route) && r.due.is_none() {
                    return true;
                }
                let delay = if r.route == Some(route) {
                    if self.waiting_ipc(now) {
                        return false;
                    }
                    r.due.map_or(Duration::ZERO, |(_, delay)| delay)
                } else {
                    Duration::ZERO
                };
                self.writes.ready_to_repeat(route, r.number, delay, now)
            });
        let candidate = |bulk: bool| {
            self.realtime.iter().find(|r| {
                (r.packet.payload.len() > CHUNK) == bulk
                    && now < r.deadline()
                    && r.route.is_none_or(|v| v == route)
                    && ready(1 + usize::from(bulk))
            })
        };
        let realtime = candidate(self.prefer_bulk).or_else(|| candidate(!self.prefer_bulk));
        let selected = if self.prefer_lossy { realtime.or(reliable) } else { reliable.or(realtime) };
        let Some(record) = selected else {
            return Ok(None);
        };
        if now >= record.deadline()
            || (record.attempts >= MAX_ATTEMPTS && (record.due.is_some() || record.route != Some(route)))
        {
            return Err(Reason::Expired);
        }
        Ok(Some(record.prepare(route)))
    }

    pub fn submitted(&mut self, ticket: Ticket, route: Route, ok: bool, now: Instant, rtt_ms: Option<u64>) {
        let meta = ticket.fragment;
        let reliable = is_reliable(meta.send_type);
        self.prefer_lossy = reliable;
        if !reliable {
            self.prefer_bulk = meta.count() == 1;
        }
        let lane = if reliable { 0 } else { 1 + usize::from(meta.count() > 1) };
        self.blocked_until[lane] = (!ok).then(|| now + Duration::from_millis(8));
        if !ok {
            return;
        }
        let slot = if reliable {
            (meta.number - self.acked - 1) as usize
        } else {
            self.realtime.iter().position(|r| r.number == meta.number).expect("realtime ticket")
        };
        let record = if reliable { &mut self.reliable[slot] } else { &mut self.realtime[slot] };
        if meta.index == 0 {
            record.attempts += 1;
            record.route = Some(route);
            record.due = None;
        }
        record.index = meta.index + 1;
        if record.index as usize != meta.count() {
            return;
        }
        if !reliable {
            self.remove_lossy(slot, false);
            return;
        }
        self.enqueued_through = self.enqueued_through.max(meta.number);
        let first = (rtt_ms.unwrap_or(150) * 4 + meta.count() as u64 * 8).clamp(450, 3000);
        let backoff = 1u64 << (record.attempts - 1).min(4);
        let delay = Duration::from_millis((first * backoff).min(8000));
        record.due = Some((now + delay, delay));
    }

    /// 入队水位只用来限界。逐条检查实际写出的全部片；缺一片也不部分采纳越界回执。
    pub fn acknowledge(&mut self, through: u64, via: Route, now: Instant) -> Option<bool> {
        if through <= self.acked
            || through > self.enqueued_through
            || !self.writes.covers(self.acked + 1, through)
        {
            return None;
        }
        let mut stalled = false;
        while self.acked < through {
            let record = self.reliable.pop_front().expect("submitted range retained");
            let written = self.writes.release(record.number);
            // 跨路补发/回执、对端 IPC 暂缓、大包本身的传输时间不能归到一条线路；
            // 同路小包长时间停顿是触发同期比较的信号，不是纯网络 RTT。
            stalled |= !written.mixed
                && self.peer_blocked.is_none()
                && record.packet.payload.len() <= 2048
                && written.first.is_some_and(|(path, sent)| path == via && elapsed_ms(now, sent) >= 350);
            self.queued_bytes -= record.packet.payload.len();
            if written.recovered {
                self.recovered.add(record.packet.payload.len());
            }
            self.acked += 1;
        }
        self.last_ack = Some(now);
        self.peer_blocked = None;
        Some(stalled)
    }
}
