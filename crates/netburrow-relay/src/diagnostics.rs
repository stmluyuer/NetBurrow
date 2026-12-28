//! Server diagnostics go to stderr so the service manager owns retention.
//! Only fixed event names, local connection numbers and aggregate counters belong here.

use std::{
    fmt,
    io::{self, Write},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::{mpsc, oneshot};

use crate::forwarding::{FlowSample, OutletSample};

// LAN 仍使用原有的日志入口；原版的转发任务只投递有界事件或最新快照。
pub(crate) fn record(level: &str, event: &str, details: fmt::Arguments<'_>) {
    let _ = write_line(SystemTime::now(), level, event, details);
}

fn write_line(
    at: SystemTime,
    level: &str,
    event: &str,
    details: fmt::Arguments<'_>,
) -> io::Result<()> {
    let timestamp = at
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    // A closed stderr must not panic or bring down the relay.
    writeln!(
        io::stderr().lock(),
        "unix_ms={timestamp} level={level} event={event} {details}"
    )
}

struct Event {
    at: SystemTime,
    level: &'static str,
    name: &'static str,
    details: Box<dyn FnOnce() -> String + Send>,
}

enum Command {
    Event(Event),
    Sample,
    Stop(oneshot::Sender<()>),
}

#[derive(Default)]
struct Background {
    sample: Mutex<Option<Sample>>,
    skipped: AtomicU64,
    dropped: AtomicU64,
    failed: AtomicU64,
    write_peak_us: AtomicU64,
}

impl Background {
    fn write(&self, at: SystemTime, level: &str, event: &str, details: fmt::Arguments<'_>) {
        let start = Instant::now();
        if write_line(at, level, event, details).is_err() {
            increment(&self.failed);
        }
        self.write_peak_us.fetch_max(start.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    fn flush_sample(&self) {
        let sample = self.sample.lock().unwrap_or_else(|p| p.into_inner()).take();
        let Some(sample) = sample else { return };
        let at = sample.at;
        let interval = sample.interval.as_millis();
        let mut totals = String::new();
        for (name, value) in sample.totals {
            use std::fmt::Write as _;
            let _ = write!(totals, " {name}={value}");
        }
        let (event, status) = match sample.stopped {
            Some(true) => ("stopped", "success=true "),
            Some(false) => ("stopped", "success=false "),
            None => ("summary", ""),
        };
        self.write(at, "INFO", event, format_args!(
            "{status}interval_ms={interval}{totals} summaries_omitted={} events_omitted={} log_write_failed={} log_write_peak_us={}",
            self.skipped.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed),
            self.write_peak_us.swap(0, Ordering::Relaxed),
        ));
        for outlet in sample.outlets {
            self.write(at, "INFO", "tcp_outlet", format_args!("interval_ms={interval} {outlet}"));
        }
        for flow in sample.flows {
            self.write(at, "INFO", "direction", format_args!("interval_ms={interval} {flow}"));
        }
    }

    fn run(&self, mut commands: mpsc::Receiver<Command>) {
        while let Some(command) = commands.blocking_recv() {
            match command {
                Command::Event(event) => {
                    let details = (event.details)();
                    self.write(event.at, event.level, event.name, format_args!("{details}"));
                    // 如果唤醒被满队列拒绝，事件排空时仍会写出最后一次快照。
                    if commands.is_empty() {
                        self.flush_sample();
                    }
                }
                Command::Sample => self.flush_sample(),
                Command::Stop(done) => {
                    self.flush_sample();
                    let _ = done.send(());
                    return;
                }
            }
        }
        self.flush_sample();
    }
}

struct Logger {
    commands: mpsc::Sender<Command>,
    background: Arc<Background>,
}

pub(crate) struct Sample {
    at: SystemTime,
    interval: Duration,
    totals: Vec<(&'static str, u64)>,
    pub flows: Vec<FlowSample>,
    pub outlets: Vec<OutletSample>,
    pub stopped: Option<bool>,
}

#[derive(Default)]
pub(crate) struct Stats {
    log: OnceLock<Logger>,
    pub accepted: AtomicU64,
    pub handshake_rejected: AtomicU64,
    pub capacity_rejected: AtomicU64,
    pub joined: AtomicU64,
    pub disconnected: AtomicU64,
    pub tcp_data_received: AtomicU64,
    pub tcp_data_written: AtomicU64,
    pub pair_received: AtomicU64,
    pub pair_written: AtomicU64,
    pub pair_rejected: AtomicU64,
    pub udp_data_received: AtomicU64,
    pub udp_data_sent: AtomicU64,
    pub udp_invalid: AtomicU64,
    pub udp_bind_rejected: AtomicU64,
    pub protocol_rejected: AtomicU64,
    pub target_unavailable: AtomicU64,
    pub target_epoch_expired: AtomicU64,
    pub queue_failed: AtomicU64,
    pub io_failed: AtomicU64,
    pub resume_pending: AtomicU64,
    pub resume_rejected: AtomicU64,
    pub handover_started: AtomicU64,
    pub handover_unproved: AtomicU64,
    pub handover_confirmed: AtomicU64,
    pub handover_cancelled: AtomicU64,
    pub handover_released: AtomicU64,
    pub sequence_duplicate: AtomicU64,
    pub sequence_gap: AtomicU64,
    pub full_messages: AtomicU64,
    pub full_client_bytes: AtomicU64,
    pub full_group_bytes: AtomicU64,
    pub full_total_bytes: AtomicU64,
    pub queue_closed: AtomicU64,
    pub queue_invalid: AtomicU64,
    pub unreliable_rejected: AtomicU64,
    pub telemetry_rejected: AtomicU64,
    pub direction_omitted: AtomicU64,
    pub lock_wait_peak_us: AtomicU64,
}

impl Stats {
    pub fn start_logging(&self) -> io::Result<()> {
        let (commands, receiver) = mpsc::channel(256);
        let background = Arc::new(Background::default());
        let worker = background.clone();
        std::thread::Builder::new()
            .name("relay-diagnostics".into())
            .spawn(move || worker.run(receiver))?;
        self.log.set(Logger { commands, background })
            .map_err(|_| io::Error::other("relay diagnostics already started"))
    }

    pub fn event(
        &self,
        level: &'static str,
        name: &'static str,
        details: impl FnOnce() -> String + Send + 'static,
    ) {
        let Some(logger) = self.log.get() else { return };
        match logger.commands.try_reserve() {
            Ok(slot) => slot.send(Command::Event(Event {
                at: SystemTime::now(),
                level,
                name,
                details: Box::new(details),
            })),
            Err(_) => increment(&logger.background.dropped),
        }
    }

    pub fn publish(&self, sample: Sample) {
        let Some(logger) = self.log.get() else { return };
        // 后台只在取走快照时持有这把锁，绝不带锁格式化或写 stderr。
        let previous = logger.background.sample.lock()
            .unwrap_or_else(|p| p.into_inner()).replace(sample);
        if previous.is_some() {
            increment(&logger.background.skipped);
        } else {
            let _ = logger.commands.try_send(Command::Sample);
        }
    }

    pub async fn stop_logging(&self) {
        let Some(logger) = self.log.get() else { return };
        let (done, received) = oneshot::channel();
        // 日志设备失去响应不能阻止服务停止。
        let _ = tokio::time::timeout(Duration::from_millis(150), async {
            if logger.commands.send(Command::Stop(done)).await.is_ok() {
                let _ = received.await;
            }
        }).await;
    }

    pub fn summary(
        &self,
        online: usize,
        game_bound: usize,
        udp_bound: usize,
        queued_bytes: usize,
        interval: Duration,
    ) -> Sample {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let totals = vec![
            ("online", online as u64),
            ("game_bound", game_bound as u64),
            ("udp_bound", udp_bound as u64),
            ("queued_bytes", queued_bytes as u64),
            ("accepted", get(&self.accepted)),
            ("joined", get(&self.joined)),
            ("disconnected", get(&self.disconnected)),
            ("handshake_rejected", get(&self.handshake_rejected)),
            ("capacity_rejected", get(&self.capacity_rejected)),
            ("tcp_data_received", get(&self.tcp_data_received)),
            ("tcp_data_written", get(&self.tcp_data_written)),
            ("pair_received", get(&self.pair_received)),
            ("pair_written", get(&self.pair_written)),
            ("pair_rejected", get(&self.pair_rejected)),
            ("udp_data_received", get(&self.udp_data_received)),
            ("udp_data_sent", get(&self.udp_data_sent)),
            ("udp_invalid", get(&self.udp_invalid)),
            ("udp_bind_rejected", get(&self.udp_bind_rejected)),
            ("protocol_rejected", get(&self.protocol_rejected)),
            ("target_unavailable", get(&self.target_unavailable)),
            ("target_epoch_expired", get(&self.target_epoch_expired)),
            ("queue_failed", get(&self.queue_failed)),
            ("io_failed", get(&self.io_failed)),
            ("resume_pending", get(&self.resume_pending)),
            ("resume_rejected", get(&self.resume_rejected)),
            ("handover_started", get(&self.handover_started)),
            ("handover_unproved", get(&self.handover_unproved)),
            ("handover_confirmed", get(&self.handover_confirmed)),
            ("handover_cancelled", get(&self.handover_cancelled)),
            ("handover_released", get(&self.handover_released)),
            ("sequence_duplicate", get(&self.sequence_duplicate)),
            ("sequence_gap", get(&self.sequence_gap)),
            ("full_messages", get(&self.full_messages)),
            ("full_client_bytes", get(&self.full_client_bytes)),
            ("full_group_bytes", get(&self.full_group_bytes)),
            ("full_total_bytes", get(&self.full_total_bytes)),
            ("queue_closed", get(&self.queue_closed)),
            ("queue_invalid", get(&self.queue_invalid)),
            ("unreliable_rejected", get(&self.unreliable_rejected)),
            ("telemetry_rejected", get(&self.telemetry_rejected)),
            ("direction_omitted", get(&self.direction_omitted)),
            ("lock_wait_peak_us", self.lock_wait_peak_us.swap(0, Ordering::Relaxed)),
        ];
        Sample {
            at: SystemTime::now(),
            interval,
            totals,
            flows: Vec::new(),
            outlets: Vec::new(),
            stopped: None,
        }
    }
}

pub(crate) fn increment(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}
