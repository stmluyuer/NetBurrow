//! 先占用整条消息的预算，再接纳第一片。无论最早缺口的一片是否已经抵达，
//! 后序消息和实时流量合在一起也不能用掉留给它的空间。
use super::{Acceptance, Reason, Route};
use crate::PacketCount;
use netburrow_protocol::{MAX_PAYLOAD, Packet, Peer, delivery::Fragment, is_reliable};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const MAX_BYTES: usize = MAX_PAYLOAD * 5 / 2;
const MAX_MESSAGES: usize = 512;

struct Assembly {
    meta: Fragment,
    data: Vec<u8>,
    seen: u128,
    created: Instant,
    via: Route,
}

impl Assembly {
    fn new(meta: Fragment, via: Route, now: Instant) -> Self {
        Self { meta, data: vec![0; meta.length as usize], seen: 0, created: now, via }
    }

    fn complete(&self) -> bool {
        self.seen.count_ones() as usize == self.meta.count()
    }

    fn insert(&mut self, f: Fragment, bytes: &[u8]) -> bool {
        // 片长、偏移已在协议层按唯一切分规则检查。重复片只有逐字节一致才有效。
        if (Fragment { index: f.index, ..self.meta }) != f {
            return false;
        }
        let range = f.offset()..f.offset() + bytes.len();
        let bit = 1u128 << f.index;
        if self.seen & bit != 0 {
            return &self.data[range] == bytes;
        }
        self.data[range].copy_from_slice(bytes);
        self.seen |= bit;
        true
    }
}

/// 实时包不等缺号。有限乱序窗口保证逾期和已交给 IPC 的消息不被迟到片重新组装。
#[derive(Default)]
struct Finished {
    high: u64,
    seen: u128,
}
impl Finished {
    fn contains(&self, number: u64) -> bool {
        number <= self.high && (self.high - number >= 128 || self.seen & (1u128 << (self.high - number)) != 0)
    }

    fn remember(&mut self, number: u64) {
        if number > self.high {
            let gap = number - self.high;
            self.seen = if gap >= 128 { 0 } else { self.seen << gap };
            self.high = number;
        }
        if self.high - number < 128 {
            self.seen |= 1u128 << (self.high - number);
        }
    }
}

#[derive(Default)]
pub(super) struct Receiver {
    reliable: BTreeMap<u64, Assembly>,
    realtime: BTreeMap<u64, Assembly>,
    retired: Finished,
    allocated: usize,
    defer_until: Option<Instant>,
    pub accepted: u64,
    /// 最后一个有效副本的来路，不一定是本机游戏发送的选路。
    pub receipt_via: Option<Route>,
    pub last_admission: Option<Instant>,
    pub logical: PacketCount,
    pub dropped: u64,
    pub invalid: u64,
    pub blocked_at: Option<Instant>,
}

impl Receiver {
    pub fn stop(&mut self) {
        self.reliable.clear();
        self.realtime.clear();
        self.allocated = 0;
    }

    pub fn blocked_via(&self) -> Option<Route> {
        self.blocked_at?;
        Some(self.reliable.get(&self.accepted.checked_add(1)?)?.via)
    }

    pub fn insert(&mut self, meta: Fragment, bytes: &[u8], via: Route, now: Instant) -> bool {
        let reliable = is_reliable(meta.send_type);
        let number = meta.number;
        if reliable && number <= self.accepted {
            // 即使原确认丢了，也不向 Hook 再写一遍已经接纳的编号。
            self.receipt_via = Some(via);
            return true;
        }
        if !reliable && self.retired.contains(number) && !self.realtime.contains_key(&number) {
            return false;
        }
        if reliable && number - self.accepted > MAX_MESSAGES as u64 {
            return false;
        }
        let slots = self.reliable.len() + self.realtime.len();
        let head = self.reliable.get(&self.accepted.saturating_add(1));
        let held = head.map_or(0, |r| r.data.len());
        let reserved_slot = usize::from(head.is_none());
        let store = if reliable { &mut self.reliable } else { &mut self.realtime };
        if !store.contains_key(&number) {
            let length = meta.length as usize;
            let first = reliable && number == self.accepted + 1;
            if !first
                && (slots + reserved_slot >= MAX_MESSAGES
                    || self.allocated - held + length > MAX_BYTES - MAX_PAYLOAD
                    || (!reliable && store.len() >= 128))
            {
                if !reliable {
                    self.retired.remember(number);
                    self.dropped += 1;
                }
                return false;
            }
            self.allocated += length;
        }
        let assembly = store.entry(number).or_insert_with(|| Assembly::new(meta, via, now));
        let ok = assembly.insert(meta, bytes);
        if ok {
            assembly.via = via;
        } else {
            self.invalid += 1;
        }
        ok
    }

    pub fn next(&self, source: &Peer, target: &Peer, now: Instant) -> Option<(Packet, Fragment)> {
        if self.defer_until.is_some_and(|until| now < until) {
            return None;
        }
        let assembly = self
            .reliable
            .get(&self.accepted.saturating_add(1))
            .filter(|r| r.complete())
            .or_else(|| self.realtime.values().find(|r| r.complete()))?;
        let meta = assembly.meta;
        // 只允许一个同步交接副本；暂不可用时仍由本层持有原件，不把结果猜成已接纳。
        let packet = Packet {
            delivery: None,
            from: source.steam_id,
            to: target.steam_id,
            source_epoch: source.epoch,
            target_epoch: target.epoch,
            channel: meta.channel,
            send_type: meta.send_type,
            payload: assembly.data.clone(),
        };
        Some((packet, meta))
    }

    pub fn admitted(&mut self, meta: Fragment, result: Acceptance, now: Instant) -> Result<(), Reason> {
        let reliable = is_reliable(meta.send_type);
        match result {
            Acceptance::Queued => {
                self.logical.add(meta.length as usize);
                self.last_admission = Some(now);
                if reliable {
                    self.accepted = meta.number;
                    self.receipt_via = Some(self.reliable[&meta.number].via);
                    self.blocked_at = None;
                }
            }
            Acceptance::Deferred if reliable => {
                self.defer_until = Some(now + Duration::from_millis(25));
                self.blocked_at.get_or_insert(now);
                return Ok(());
            }
            Acceptance::Failed => return Err(Reason::Rejected),
            Acceptance::Expired if reliable => return Err(Reason::Stale),
            Acceptance::Dropped if reliable => return Err(Reason::Rejected),
            _ => self.dropped += 1,
        }
        if reliable {
            self.reliable.remove(&meta.number);
        } else {
            self.realtime.remove(&meta.number);
            self.retired.remember(meta.number);
        }
        self.allocated -= meta.length as usize;
        self.defer_until = None;
        Ok(())
    }

    pub fn tick(&mut self, now: Instant) -> Result<(), Reason> {
        self.realtime.retain(|&number, r| {
            let timeout = if r.meta.count() == 1 { 250 } else { 1000 };
            // 已经在重组的实时大包仍享有原先的短时预算，不因小包先到而提前退役。
            if now.saturating_duration_since(r.created) >= Duration::from_millis(timeout) {
                self.retired.remember(number);
                self.dropped += 1;
                self.allocated -= r.data.len();
                return false;
            }
            true
        });
        // 时间从第一片开始；重复片不能给半条消息续期。
        if self.reliable.values().any(|r| now.saturating_duration_since(r.created) >= Duration::from_secs(36)) {
            return Err(if self.blocked_at.is_some() { Reason::Rejected } else { Reason::Expired });
        }
        Ok(())
    }
}
