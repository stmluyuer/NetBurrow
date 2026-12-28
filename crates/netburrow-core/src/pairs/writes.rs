//! 排队只推进分片调度，真正的确认上界来自出口写完后的逐片位图。
//! 写任务只持有本次关系的弱引用，不持有游戏包，也不能访问 IPC 或推进接纳位置。
use super::{Route, Ticket};
use crate::PacketCount;
use netburrow_protocol::{
    delivery::{CHUNK, Fragment},
    is_reliable,
};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    pub frames: [PacketCount; 2],
    pub data_at: [Option<Instant>; 2],
    pub probe: PacketCount,
    pub control: PacketCount,
    pub retransmitted: PacketCount,
}

#[derive(Default)]
pub(super) struct Coverage {
    seen: u128,
    count: usize,
    pub first: Option<(Route, Instant)>,
    pub mixed: bool,
    pub recovered: bool,
    progress: [Option<Instant>; 2],
    pending: [usize; 2],
    last_write: [Option<Instant>; 2],
}

impl Coverage {
    fn complete(&self) -> bool {
        self.count > 0 && self.seen.count_ones() as usize == self.count
    }

    fn insert(&mut self, f: Fragment, retry: bool, route: Route, now: Instant) -> bool {
        let bit = 1u128 << f.index;
        self.mixed |= self.first.get_or_insert((route, now)).0 != route;
        self.recovered |= retry;
        if self.seen & bit != 0 {
            return false;
        }
        self.seen |= bit;
        true
    }
}

#[derive(Default)]
struct State {
    routes: [Option<Route>; 2],
    revisions: [u64; 2],
    stopped: bool,
    counts: Counts,
    reliable: BTreeMap<u64, Coverage>,
    pending: [[usize; 3]; 2],
}

// 两条出口都有独立的可靠和实时窗口。每条路上最多 8 个可靠片、3 个实时大包片
// 和 3 个实时小包等写出，低于两条出口各自的容量。小包不断到来也占不走大包的槽。
const LIMITS: [usize; 3] = [8, 3, 3];

fn lane(f: Fragment) -> usize {
    if is_reliable(f.send_type) { 0 } else { 1 + usize::from(f.count() > 1) }
}

fn lock(mutex: &Mutex<State>) -> MutexGuard<'_, State> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[derive(Default)]
pub(super) struct Writes(Arc<Mutex<State>>);

impl Writes {
    pub fn paths(&self, relay: Option<u64>, direct: Option<u64>) {
        let mut state = lock(&self.0);
        for (i, route) in [relay.map(Route::Relay), direct.map(Route::Direct)].into_iter().enumerate() {
            if state.routes[i] != route {
                state.revisions[i] += 1;
                state.routes[i] = route;
                state.counts.data_at[i] = None;
                state.pending[i] = [0; 3];
                for record in state.reliable.values_mut() {
                    record.pending[i] = 0;
                    record.last_write[i] = None;
                    record.progress[i] = None;
                }
            }
        }
    }

    pub fn stop(&self) {
        let mut state = lock(&self.0);
        state.stopped = true;
        state.reliable.clear();
    }

    pub fn track(&self, f: Fragment) {
        lock(&self.0).reliable.insert(f.number, Coverage { count: f.count(), ..Default::default() });
    }

    pub fn progress(&self, number: u64, route: Route) -> Option<Instant> {
        let state = lock(&self.0);
        let i = route.index();
        if state.routes[i] != Some(route) {
            return None;
        }
        state.reliable.get(&number)?.progress[i]
    }

    pub fn room(&self, route: Route) -> [bool; 3] {
        let queued = lock(&self.0).pending[route.index()];
        std::array::from_fn(|lane| queued[lane] < LIMITS[lane])
    }

    pub fn ready_to_repeat(&self, route: Route, number: u64, delay: Duration, now: Instant) -> bool {
        let state = lock(&self.0);
        let Some(message) = state.reliable.get(&number) else { return false };
        let i = route.index();
        message.pending[i] == 0
            && message.last_write[i].is_none_or(|sent| now.saturating_duration_since(sent) >= delay)
    }

    pub fn covers(&self, first: u64, through: u64) -> bool {
        // 消息数受发送窗约束；调用者已先排除超出提交号的输入。
        let state = lock(&self.0);
        (first..=through).all(|n| state.reliable.get(&n).is_some_and(Coverage::complete))
    }

    pub fn release(&self, number: u64) -> Coverage {
        lock(&self.0).reliable.remove(&number).expect("confirmed range still tracked")
    }

    pub fn counts(&self) -> Counts {
        lock(&self.0).counts
    }

    pub fn issue(&self, route: Route, ticket: &Ticket, bytes: usize) -> WriteProof {
        let (kind, expires) = match ticket {
            Ticket::Fragment(t) => (Kind::Data(t.fragment, t.retry), Some(t.expires)),
            Ticket::Probe(_) => (Kind::Probe, Some(Instant::now() + Duration::from_millis(300))),
            Ticket::Fault | Ticket::FaultReceipt => (Kind::Terminal, None),
            _ => (Kind::Control, None),
        };
        // 在调用出口前预占，既允许写出先于 submitted(true)，也覆盖出队前直接丢弃。
        let index = route.index();
        let mut state = lock(&self.0);
        if let Kind::Data(f, _) = kind {
            state.pending[index][lane(f)] += 1;
            if is_reliable(f.send_type) && let Some(record) = state.reliable.get_mut(&f.number) {
                record.pending[index] += 1;
            }
        }
        WriteProof(Arc::new(CopyInfo {
            owner: Arc::downgrade(&self.0),
            route,
            revision: state.revisions[index],
            kind,
            bytes,
            expires,
            done: AtomicBool::new(false),
        }))
    }
}

impl Drop for Writes {
    fn drop(&mut self) {
        // 另一线程可能已经临时升级了弱引用，仍须撤销正在退役的两条出口。
        self.paths(None, None);
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Data(Fragment, bool),
    Control,
    Probe,
    Terminal,
}

struct CopyInfo {
    owner: Weak<Mutex<State>>,
    route: Route,
    revision: u64,
    kind: Kind,
    bytes: usize,
    expires: Option<Instant>,
    done: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct WriteProof(Arc<CopyInfo>);

impl fmt::Debug for WriteProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WriteProof")
    }
}

impl WriteProof {
    fn allowed(&self, started: bool) -> bool {
        let info = &self.0;
        let Some(owner) = info.owner.upgrade() else { return false };
        let state = lock(&owner);
        let index = info.route.index();
        if info.done.load(Ordering::Acquire)
            || state.routes[index] != Some(info.route)
            || state.revisions[index] != info.revision
        {
            return false;
        }
        if started {
            return true;
        }
        if info.expires.is_some_and(|end| Instant::now() >= end)
            || (state.stopped && !matches!(info.kind, Kind::Terminal))
        {
            return false;
        }
        match info.kind {
            Kind::Data(f, _) if is_reliable(f.send_type) => state.reliable.contains_key(&f.number),
            _ => true,
        }
    }

    pub(crate) fn live(&self) -> bool {
        self.allowed(false)
    }

    /// 只供已向 TLS 字节流写入了非零前缀的帧使用。撤权、退组、换代仍须禁止；
    /// 但首份回执处理、时效届满或本地积压隔离不能靠撕掉半帧来中断其他成员。
    pub(crate) fn authorized(&self) -> bool {
        self.allowed(true)
    }

    pub(super) fn cancel(&self) {
        self.0.finish(false);
    }

    pub(crate) fn written(&self) {
        self.0.finish(true);
    }
}

impl Drop for CopyInfo {
    fn drop(&mut self) {
        // 最后一个副本无写出回调地离开出口（例如队列超时、不再可写）。
        self.finish(false);
    }
}

impl CopyInfo {
    fn finish(&self, written: bool) {
        let info = self;
        if info.done.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(owner) = info.owner.upgrade() else { return };
        let mut state = lock(&owner);
        let index = info.route.index();
        if state.revisions[index] == info.revision && let Kind::Data(f, _) = info.kind {
            state.pending[index][lane(f)] -= 1;
            if is_reliable(f.send_type) && let Some(record) = state.reliable.get_mut(&f.number) {
                record.pending[index] -= 1;
                if written {
                    record.last_write[index] = Some(Instant::now());
                }
            }
        }
        if !written {
            return;
        }
        state.counts.frames[index].add(info.bytes);
        match info.kind {
            Kind::Probe => state.counts.probe.add(info.bytes),
            Kind::Control | Kind::Terminal => state.counts.control.add(info.bytes),
            Kind::Data(f, retry) => {
                let now = Instant::now();
                // 原路在途片写完时可能已换路。它仍覆盖同一条可靠消息，但不能
                // 为新代路线提供活跃证据；已经撤销的消息也不能凭此复活。
                let current = state.revisions[index] == info.revision && !state.stopped;
                if current {
                    state.counts.data_at[index] = Some(now);
                }
                if is_reliable(f.send_type) {
                    let repeated = match state.reliable.get_mut(&f.number) {
                        Some(message) => {
                            let new = message.insert(f, retry, info.route, now);
                            if new && current {
                                message.progress[index] = Some(now);
                            }
                            !new
                        }
                        // 入队前已登记；除隔离外只有完整写出并收到接纳回执才会释放。
                        None => !state.stopped,
                    };
                    if repeated {
                        state.counts.retransmitted.add((f.length as usize - f.offset()).min(CHUNK));
                    }
                }
            }
        }
    }
}
