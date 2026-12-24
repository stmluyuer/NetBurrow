//! 原版客户端只提交事件和必要的快照。写盘阻塞时仍可独立采样、导出和停用客户端。
use super::{Phase, Shared, Snapshot};
pub(crate) use crate::diagnostics::Stamp;
use crate::{PathDiagnostics, diagnostics, process::ProcessState};
use netburrow_protocol::HookHealth;
use std::{
    collections::VecDeque,
    sync::{Condvar, LazyLock, Mutex, MutexGuard},
    time::Duration,
};

const EVENT_LIMIT: usize = 128;
const SLOW_WRITE: Duration = Duration::from_millis(100);
static QUEUE: LazyLock<Mutex<Queue>> = LazyLock::new(|| Mutex::new(Queue::default()));
static CHANGED: Condvar = Condvar::new();

#[derive(Default, Clone, Copy)]
struct Counts {
    omitted_periodic: u64,
    dropped_events: u64,
    dropped_hook_info: u64,
    slow_writes: u64,
    max_write_ms: u64,
}

/// 进程累计值；写入耗时含写锁等待。导出不等待磁盘或队列排空。
pub(crate) fn health() -> (u64, u64, u64) {
    let c = queue().counts;
    (c.omitted_periodic, c.dropped_events, c.max_write_ms)
}

#[derive(Default)]
struct Queue {
    events: VecDeque<Job>,
    // 每类周期摘要只保留最新一份，不占用恢复、错误、路径变化的容量。
    traffic: Option<Job>,
    sample: Option<Job>,
    counts: Counts,
    report_counts: bool,
    running: bool,
    finishing: bool,
}

struct Job {
    stamp: Stamp,
    item: Item,
}

enum Item {
    Message(&'static str, &'static str, String),
    State(Phase, String),
    Process(ProcessState),
    Note(NetworkNote),
    History(Vec<String>),
    Sample(Vec<String>),
    Traffic(Box<Traffic>),
}

pub(super) enum NetworkNote {
    DelayedPong { rtt_ms: u64, gap_ms: Option<u128> },
    Closed,
    ReadFault(std::io::ErrorKind, Option<i32>),
    WriteFault(std::io::ErrorKind, Option<i32>),
    HeartbeatTimeout(u128),
    RecoveryRetry(u32, std::io::ErrorKind),
    Members(usize, usize),
}

enum Output {
    Client(&'static str, Vec<(&'static str, String)>),
    Network(Vec<String>),
}

impl NetworkNote {
    fn render(self) -> Output {
        let line = match self {
            Self::DelayedPong { rtt_ms, gap_ms } => {
                format!("relay pong delayed rtt_ms={rtt_ms} previous_pong_gap_ms={gap_ms:?}")
            }
            Self::Closed => "relay interrupted reason=closed".into(),
            Self::ReadFault(kind, code) => {
                format!("relay interrupted reason=read_fault kind={kind:?} os_error={code:?}")
            }
            Self::WriteFault(kind, code) => {
                format!("relay interrupted reason=write_fault kind={kind:?} os_error={code:?}")
            }
            Self::HeartbeatTimeout(age_ms) => {
                format!("relay interrupted reason=heartbeat_timeout pong_age_ms={age_ms}")
            }
            Self::RecoveryRetry(attempts, kind) => {
                return Output::Client("WARN", vec![("relay recovery", format!(
                    "attempt={attempts} failed kind={kind:?}; retrying within 120s budget"
                ))]);
            }
            Self::Members(online, bound) => {
                return Output::Client("INFO", vec![("members", format!(
                    "online={online} game_bound={bound}"
                ))]);
            }
        };
        Output::Network(vec![line])
    }
}

impl Job {
    fn hook_info(&self) -> bool {
        matches!(self.item, Item::Message("INFO", "hook", _))
    }

    fn write(self, counts: Option<Counts>) -> Duration {
        // 统计随下一批写出，不为记录慢写再递归提交日志。
        let note = counts.map(|c| format!(
            "log_writer omitted_periodic={} dropped_events={} dropped_hook_info={} writes_ge_100ms={} max_lock_and_write_ms={}",
            c.omitted_periodic, c.dropped_events, c.dropped_hook_info, c.slow_writes, c.max_write_ms
        ));
        let output = match self.item {
            Item::Message(level, event, text) => Output::Client(level, vec![(event, text)]),
            Item::State(phase, detail) => Output::Client("INFO", vec![("state", format!("{phase:?}: {detail}"))]),
            Item::Process(state) => Output::Client("WARN", vec![("process monitor", format!("state={state:?}"))]),
            Item::Note(event) => event.render(),
            Item::Traffic(traffic) => Output::Client("INFO", traffic.lines()),
            Item::Sample(lines) | Item::History(lines) => Output::Network(lines),
        };
        let (level, mut records) = match output {
            Output::Client(level, records) => (level, records),
            Output::Network(mut lines) => {
                lines.extend(note);
                return diagnostics::network_history_at(self.stamp, &lines);
            }
        };
        if let Some(note) = note {
            records.push(("diagnostics", note));
        }
        diagnostics::record_batch_at(
            self.stamp,
            level,
            records.iter().map(|(event, text)| (*event, text.as_str())),
        )
    }
}

impl Queue {
    fn push(&mut self, job: Job) {
        let removed = match &job.item {
            Item::Sample(_) => self.sample.replace(job),
            Item::Traffic(_) => self.traffic.replace(job),
            _ => {
                let removed = if self.events.len() < EVENT_LIMIT {
                    None
                } else if let Some(index) = self.events.iter().position(Job::hook_info) {
                    self.events.remove(index)
                } else if job.hook_info() {
                    self.omit(job);
                    return;
                } else {
                    self.events.pop_front()
                };
                self.events.push_back(job);
                removed
            }
        };
        if let Some(job) = removed {
            self.omit(job);
        }
    }

    fn omit(&mut self, job: Job) {
        match job.item {
            Item::Sample(_) | Item::Traffic(_) => self.counts.omitted_periodic += 1,
            Item::Message("INFO", "hook", _) => self.counts.dropped_hook_info += 1,
            _ => self.counts.dropped_events += 1,
        }
        self.report_counts = true;
    }

    fn next(&mut self) -> Option<Job> {
        self.events.pop_front().or_else(|| self.traffic.take()).or_else(|| self.sample.take())
    }

    fn stopped(&mut self) {
        self.running = false;
        self.finishing = false;
        CHANGED.notify_all();
    }
}

fn queue() -> MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(|p| p.into_inner())
}

fn submit(stamp: Stamp, item: Item) {
    let mut q = queue();
    q.push(Job { stamp, item });
    if q.running {
        CHANGED.notify_one();
        return;
    }
    q.running = true;
    drop(q);
    if let Err(error) = std::thread::Builder::new().name("netburrow-log".into()).spawn(writer) {
        let mut q = queue();
        while let Some(job) = q.next() {
            q.omit(job);
        }
        q.stopped();
        drop(q);
        diagnostics::set_error(format!("Cannot start log writer: {:?}", error.kind()));
    }
}

fn writer() {
    let mut q = queue();
    loop {
        // 失败的启动、单独导出等路径可能没有对应的 Client::stop，空闲时自动回收。
        let (mut ready, _) = CHANGED
            .wait_timeout_while(q, Duration::from_secs(3), |q| {
                !q.finishing && q.events.is_empty() && q.traffic.is_none() && q.sample.is_none()
            })
            .unwrap_or_else(|p| p.into_inner());
        let Some(job) = ready.next() else {
            ready.stopped();
            return;
        };
        let counts = ready.report_counts.then_some(ready.counts);
        ready.report_counts = false;
        drop(ready);

        let elapsed = job.write(counts);
        q = queue();
        q.counts.max_write_ms = q.counts.max_write_ms.max(elapsed.as_millis() as u64);
        if elapsed >= SLOW_WRITE {
            q.counts.slow_writes += 1;
            q.report_counts = true;
        }
    }
}

/// 不 join 卡在文件系统的线程；未结束的写入和下一次启用仍共用唯一队列。
pub(super) fn finish() {
    let mut q = queue();
    if q.running {
        q.finishing = true;
        CHANGED.notify_all();
        drop(CHANGED.wait_timeout_while(q, Duration::from_millis(50), |q| q.running));
    }
}

fn bounded(message: &str) -> String {
    // IPC 原文可达 1 MiB；不要在有界队列里为每条都保留整帧，亦不截出半个敏感字段。
    if message.len() > 8192 {
        "[oversized diagnostic omitted]".into()
    } else {
        message.to_owned()
    }
}

pub(crate) fn record(level: &'static str, event: &'static str, message: &str) {
    submit(Stamp::now(), Item::Message(level, event, bounded(message)));
}

pub(super) fn state(phase: Phase, detail: &str) {
    submit(Stamp::now(), Item::State(phase, bounded(detail)));
}

pub(super) fn process_state(state: ProcessState) {
    submit(Stamp::now(), Item::Process(state));
}

pub(super) fn note(event: NetworkNote) {
    submit(Stamp::now(), Item::Note(event));
}

pub(crate) fn network_history(lines: &[String]) {
    submit(Stamp::now(), Item::History(lines.to_vec()));
}

pub(crate) fn sample(stamp: Stamp, lines: Vec<String>) {
    submit(stamp, Item::Sample(lines));
}

struct Traffic {
    sent: u64,
    received: u64,
    udp_sent: u64,
    udp_received: u64,
    ping_ms: Option<u64>,
    udp_bound: bool,
    drops: u64,
    health: Option<(HookHealth, Vec<Member>)>,
    paths: Option<PathDiagnostics>,
}

pub(super) fn periodic(shared: &Shared, udp_bound: bool, drops: u64) {
    let s = shared.lock().unwrap_or_else(|p| p.into_inner());
    let stamp = Stamp::now();
    let traffic = Traffic {
        sent: s.sent,
        received: s.received,
        udp_sent: s.udp_sent,
        udp_received: s.udp_received,
        ping_ms: s.ping_ms,
        udp_bound,
        drops,
        health: s.hook_health.as_ref().map(|h| (h.clone(), members(&s))),
        paths: (!s.relay_recovering).then(|| s.path_diagnostics.clone()),
    };
    drop(s);
    submit(stamp, Item::Traffic(Box::new(traffic)));
}

impl Traffic {
    fn lines(&self) -> Vec<(&'static str, String)> {
        let mut lines = vec![("traffic", format!(
            "sent={} received={} udp_sent={} udp_received={} ping_ms={:?} udp_bound={}",
            self.sent, self.received, self.udp_sent, self.udp_received, self.ping_ms, self.udp_bound
        ))];
        if let Some((h, members)) = &self.health {
            lines.push(("hook health", format!(
                "send_calls={} rejected={} read_calls={} consumed={} dropped={} lock_busy={} queued_packets={} queued_bytes={} oldest_ms={} interface_changed={}",
                h.send_calls, h.send_rejected, h.read_calls, h.consumed, h.dropped, h.lock_busy,
                h.queued_packets, h.queued_bytes, h.oldest_ms, h.interface_changed
            )));
            lines.extend(peer_lines(h, members).map(|line| ("peer health", line)));
        }
        if let Some(paths) = &self.paths {
            lines.extend(paths.lines().into_iter().map(|line| ("network diagnostics", line)));
        }
        lines.push(("local handoff", format!("unreliable_dropped={}", self.drops)));
        lines
    }
}

// 两个本机身份字段仅用于在同一快照内关联 Hook 计数，不复制成员昵称、状态文本和日志。
struct Member {
    steam_id: u64,
    epoch: u64,
    number: u64,
}

fn members(s: &Snapshot) -> Vec<Member> {
    s.peers.iter().filter(|p| !p.is_self).map(|p| Member {
        steam_id: p.steam_id,
        epoch: p.game_epoch,
        number: p.client_id,
    }).collect()
}

fn peer_lines<'a>(health: &'a HookHealth, members: &'a [Member]) -> impl Iterator<Item = String> + 'a {
    health.peers.iter().filter_map(move |h| {
        let member = members.iter().find(|p| p.steam_id == h.peer && p.epoch == h.epoch)?;
        Some(format!(
            "member={} hook_send_calls={} hook_send_rejected={} hook_received={} game_consumed={} dropped={} discarded={} queued_packets={} queued_bytes={} oldest_ms={} outgoing_packets={} failed={}",
            member.number, h.send_calls, h.send_rejected, h.received, h.consumed, h.dropped,
            h.discarded, h.queued_packets, h.queued_bytes, h.oldest_ms, h.outgoing_packets, h.failed
        ))
    })
}

pub(crate) fn peer_diagnostic_lines(snapshot: &Snapshot) -> Vec<String> {
    let Some(health) = &snapshot.hook_health else { return Vec::new() };
    peer_lines(health, &members(snapshot)).collect()
}
