//! 原版方向统计。收发只改计数和时间，不把包、身份或网络端点交给日志线程。

use std::{
    fmt::{self, Display},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use netburrow_protocol::{Packet, UDP_LIMIT, is_reliable, udp_data_len};

pub(crate) const MAX_DIRECTIONS: usize = 1024;
const SLOW_QUEUE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Default, Eq, Hash, PartialEq)]
pub(crate) struct Member {
    pub id: u64,
    pub generation: u64,
    pub binding: u64,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(crate) struct Direction {
    pub from: Member,
    pub to: Member,
}

#[derive(Default)]
pub(crate) struct Traffic {
    count: AtomicU64,
    bytes: AtomicU64,
}

impl Traffic {
    pub fn add(&self, bytes: usize) {
        self.bytes.fetch_add(bytes as u64, Relaxed);
        self.count.fetch_add(1, Relaxed);
    }

    fn take(&self) -> (u64, u64) {
        (self.count.swap(0, Relaxed), self.bytes.swap(0, Relaxed))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Reliable,
    Oversize,
    Eligible,
}

impl Kind {
    pub fn of(packet: &Packet) -> Self {
        if is_reliable(packet.send_type) {
            Self::Reliable
        } else if udp_data_len(packet) > UDP_LIMIT {
            Self::Oversize
        } else {
            Self::Eligible
        }
    }
}

#[derive(Default)]
pub(crate) struct Flow {
    pub tcp_in: Traffic,
    pub udp_in: Traffic,
    pub routed: Traffic,
    pub udp_to_tcp_unbound: Traffic,
    pub udp_attempted: Traffic,
    pub udp_written: Traffic,
    pub udp_failed: Traffic,
    pub udp_would_block: Traffic,
    pub unavailable: Traffic,
    pub expired: Traffic,
    pub rejected: Traffic,
    pub detached: Traffic,
    pub full_messages: Traffic,
    pub full_client_bytes: Traffic,
    pub full_group_bytes: Traffic,
    pub full_total_bytes: Traffic,
    pub closed: Traffic,
    pub invalid: Traffic,
    reliable: Traffic,
    oversize: Traffic,
    eligible: Traffic,
    queued: Traffic,
    waiting: AtomicU64,
    waiting_bytes: AtomicU64,
    writing_bytes: AtomicU64,
    discarded_unsent: Traffic,
    tcp_written: Traffic,
    interrupted: Traffic,
    replayed: Traffic,
    slow_reliable: Traffic,
    slow_oversize: Traffic,
    slow_eligible: Traffic,
    wait_peak_us: AtomicU64,
    write_peak_us: AtomicU64,
}

impl Flow {
    pub fn received(&self, kind: Option<Kind>, payload: usize, udp: bool, wire_bytes: usize) {
        let ingress = if udp { &self.udp_in } else { &self.tcp_in };
        ingress.add(wire_bytes);
        let Some(kind) = kind else { return };
        // 三类分母和慢队列子集用同一份游戏载荷长度；实际链路另按各自封装计量。
        match kind {
            Kind::Reliable => &self.reliable,
            Kind::Oversize => &self.oversize,
            Kind::Eligible => &self.eligible,
        }
        .add(payload);
    }

    pub fn snapshot(&self, direction: Direction) -> Option<FlowSample> {
        let mut traffic = Vec::new();
        for (name, counter) in [
            ("tcp_in", &self.tcp_in),
            ("udp_in", &self.udp_in),
            ("reliable_payload", &self.reliable),
            ("oversize_payload", &self.oversize),
            ("eligible_payload", &self.eligible),
            ("routed", &self.routed),
            ("udp_to_tcp_unbound", &self.udp_to_tcp_unbound),
            ("udp_attempted", &self.udp_attempted),
            ("udp_written", &self.udp_written),
            ("udp_failed", &self.udp_failed),
            ("udp_would_block", &self.udp_would_block),
            ("unavailable", &self.unavailable),
            ("expired", &self.expired),
            ("rejected", &self.rejected),
            ("detached", &self.detached),
            ("full_messages", &self.full_messages),
            ("full_client_bytes", &self.full_client_bytes),
            ("full_group_bytes", &self.full_group_bytes),
            ("full_total_bytes", &self.full_total_bytes),
            ("closed", &self.closed),
            ("invalid", &self.invalid),
            ("queued", &self.queued),
            ("discarded_unsent", &self.discarded_unsent),
            ("tcp_written", &self.tcp_written),
            ("interrupted", &self.interrupted),
            ("replayed", &self.replayed),
            ("wait_ge_100ms_reliable_payload", &self.slow_reliable),
            ("wait_ge_100ms_oversize_payload", &self.slow_oversize),
            ("wait_ge_100ms_eligible_payload", &self.slow_eligible),
        ] {
            let (count, bytes) = counter.take();
            if count != 0 || bytes != 0 {
                traffic.push((name, count, bytes));
            }
        }
        let wait_peak_us = self.wait_peak_us.swap(0, Relaxed);
        let write_peak_us = self.write_peak_us.swap(0, Relaxed);
        let waiting = self.waiting.load(Relaxed);
        let waiting_bytes = self.waiting_bytes.load(Relaxed);
        let writing_bytes = self.writing_bytes.load(Relaxed);
        let active = waiting != 0 || writing_bytes != 0 || wait_peak_us != 0 || write_peak_us != 0;
        (active || !traffic.is_empty()).then_some(FlowSample {
            direction,
            traffic,
            waiting,
            waiting_bytes,
            writing_bytes,
            wait_peak_us,
            write_peak_us,
        })
    }
}

pub(crate) struct FlowSample {
    direction: Direction,
    traffic: Vec<(&'static str, u64, u64)>,
    waiting: u64,
    waiting_bytes: u64,
    writing_bytes: u64,
    wait_peak_us: u64,
    write_peak_us: u64,
}

impl Display for FlowSample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Direction { from, to } = self.direction;
        write!(
            f,
            "from={} from_generation={} from_binding={} to={} to_generation={} to_binding={} unsent={} unsent_bytes={} writing_bytes={} wait_peak_us={} write_peak_us={}",
            from.id, from.generation, from.binding, to.id, to.generation, to.binding,
            self.waiting, self.waiting_bytes, self.writing_bytes,
            self.wait_peak_us, self.write_peak_us,
        )?;
        for (name, count, bytes) in &self.traffic {
            write!(f, " {name}_packets={count} {name}_bytes={bytes}")?;
        }
        Ok(())
    }
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u64::MAX as u128) as u64
}

pub(crate) struct Outlet {
    origin: Instant,
    waiting_bytes: AtomicU64,
    writing_since: AtomicU64,
    writing_bytes: AtomicU64,
    wait_peak_us: AtomicU64,
    write_peak_us: AtomicU64,
    replay: Traffic,
    replay_us: AtomicU64,
    interrupted: Traffic,
}

impl Outlet {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            waiting_bytes: AtomicU64::new(0),
            writing_since: AtomicU64::new(0),
            writing_bytes: AtomicU64::new(0),
            wait_peak_us: AtomicU64::new(0),
            write_peak_us: AtomicU64::new(0),
            replay: Traffic::default(),
            replay_us: AtomicU64::new(0),
            interrupted: Traffic::default(),
        }
    }

    pub fn snapshot(
        &self,
        member: Member,
        waiting: usize,
        window: netburrow_protocol::resume::WindowSnapshot,
        ack_peak: Option<(Instant, Duration)>,
    ) -> OutletSample {
        let since = self.writing_since.load(Relaxed);
        OutletSample {
            member,
            waiting,
            waiting_bytes: self.waiting_bytes.load(Relaxed),
            writing_bytes: self.writing_bytes.load(Relaxed),
            writing_us: if since == 0 { 0 } else {
                micros(self.origin.elapsed()).saturating_sub(since - 1)
            },
            wait_peak_us: self.wait_peak_us.swap(0, Relaxed),
            write_peak_us: self.write_peak_us.swap(0, Relaxed),
            replay: self.replay.take(),
            replay_us: self.replay_us.swap(0, Relaxed),
            interrupted: self.interrupted.take(),
            window,
            ack_peak_us: ack_peak.map(|(_, duration)| micros(duration)),
        }
    }
}

pub(crate) struct OutletSample {
    member: Member,
    waiting: usize,
    waiting_bytes: u64,
    writing_bytes: u64,
    writing_us: u64,
    wait_peak_us: u64,
    write_peak_us: u64,
    replay: (u64, u64),
    replay_us: u64,
    interrupted: (u64, u64),
    window: netburrow_protocol::resume::WindowSnapshot,
    ack_peak_us: Option<u64>,
}

impl Display for OutletSample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let member = self.member;
        let window = self.window;
        write!(
            f,
            "client={} generation={} binding={} unsent={} unsent_bytes={} writing_bytes={} writing_us={} wait_peak_us={} write_peak_us={} written_unacked={} written_unacked_inner_bytes={} acknowledged_through={} replay_frames={} replay_bytes={} replay_write_us={} interrupted_frames={} interrupted_bytes={}",
            member.id, member.generation, member.binding, self.waiting, self.waiting_bytes,
            self.writing_bytes, self.writing_us, self.wait_peak_us, self.write_peak_us,
            window.written_frames, window.written_bytes, window.acknowledged_through,
            self.replay.0, self.replay.1, self.replay_us, self.interrupted.0, self.interrupted.1,
        )?;
        if let Some(age) = window.oldest_ms {
            write!(f, " unacked_oldest_ms={age}")?;
        }
        if let Some(age) = self.ack_peak_us {
            write!(f, " ack_peak_us={age}")?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Trace {
    pub outlet: Arc<Outlet>,
    pub data: Option<(Arc<Flow>, Kind, usize)>,
}

impl Trace {
    pub fn queued(self, bytes: usize) -> Waiting {
        self.outlet.waiting_bytes.fetch_add(bytes as u64, Relaxed);
        if let Some((flow, ..)) = &self.data {
            flow.queued.add(bytes);
            flow.waiting.fetch_add(1, Relaxed);
            flow.waiting_bytes.fetch_add(bytes as u64, Relaxed);
        }
        Waiting { trace: self, since: Instant::now(), bytes, started: false }
    }

    pub fn writing(&self, bytes: usize, replay: bool) -> Writing {
        let now = Instant::now();
        let start = micros(now.saturating_duration_since(self.outlet.origin)).saturating_add(1);
        self.outlet.writing_bytes.store(bytes as u64, Relaxed);
        self.outlet.writing_since.store(start, Relaxed);
        if let Some((flow, ..)) = &self.data {
            flow.writing_bytes.store(bytes as u64, Relaxed);
        }
        Writing { trace: self.clone(), since: now, bytes, replay, complete: false }
    }
}

pub(crate) struct Waiting {
    pub trace: Trace,
    since: Instant,
    bytes: usize,
    started: bool,
}

impl Waiting {
    pub fn begin(mut self) -> Writing {
        self.started = true;
        let wait = self.since.elapsed();
        self.trace.outlet.wait_peak_us.fetch_max(micros(wait), Relaxed);
        if let Some((flow, kind, payload)) = &self.trace.data {
            flow.wait_peak_us.fetch_max(micros(wait), Relaxed);
            if wait >= SLOW_QUEUE {
                match kind {
                    Kind::Reliable => &flow.slow_reliable,
                    Kind::Oversize => &flow.slow_oversize,
                    Kind::Eligible => &flow.slow_eligible,
                }
                .add(*payload);
            }
        }
        self.trace.writing(self.bytes, false)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.trace.outlet.waiting_bytes.fetch_sub(self.bytes as u64, Relaxed);
        if let Some((flow, ..)) = &self.trace.data {
            flow.waiting.fetch_sub(1, Relaxed);
            flow.waiting_bytes.fetch_sub(self.bytes as u64, Relaxed);
            if !self.started {
                flow.discarded_unsent.add(self.bytes);
                flow.wait_peak_us.fetch_max(micros(self.since.elapsed()), Relaxed);
            }
        }
    }
}

pub(crate) struct Writing {
    trace: Trace,
    since: Instant,
    bytes: usize,
    replay: bool,
    pub complete: bool,
}

impl Drop for Writing {
    fn drop(&mut self) {
        let elapsed = micros(self.since.elapsed());
        let outlet = &self.trace.outlet;
        outlet.writing_since.store(0, Relaxed);
        outlet.writing_bytes.store(0, Relaxed);
        outlet.write_peak_us.fetch_max(elapsed, Relaxed);
        if self.replay {
            outlet.replay_us.fetch_add(elapsed, Relaxed);
            if self.complete {
                outlet.replay.add(self.bytes);
            }
        }
        if !self.complete {
            outlet.interrupted.add(self.bytes);
        }
        if let Some((flow, ..)) = &self.trace.data {
            flow.writing_bytes.store(0, Relaxed);
            flow.write_peak_us.fetch_max(elapsed, Relaxed);
            if !self.complete {
                flow.interrupted.add(self.bytes);
            } else if self.replay {
                flow.replayed.add(self.bytes);
            } else {
                flow.tcp_written.add(self.bytes);
            }
        }
    }
}
