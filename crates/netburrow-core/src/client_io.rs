//! Local bounded socket handoff. Never await a data-queue permit in a socket reader.
use crate::IoSample;
use netburrow_protocol::{
    MAX_FRAME, Message, decode, encode,
    local::{Admission, Frames, IPC_TIMEOUT, Limits},
};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::tcp::OwnedWriteHalf,
    sync::Notify,
    task::JoinHandle,
};

#[derive(Clone, Default)]
pub(crate) struct Session {
    pub window: Arc<Mutex<netburrow_protocol::resume::Window>>,
    pub enabled: Arc<AtomicBool>,
}
impl Session {
    pub fn enabled(&self) -> bool {self.enabled.load(Ordering::Acquire)}
    pub fn enable(&self) {self.enabled.store(true,Ordering::Release);}
    pub fn received(&self)->u64 {self.window.lock().unwrap_or_else(|p|p.into_inner()).received_through()}
    pub fn acknowledge(&self,n:u64)->io::Result<()> {self.window.lock().unwrap_or_else(|p|p.into_inner()).acknowledge(n)}
    pub fn resume_acknowledge(&self, n: u64) -> io::Result<()> {
        self.window.lock().unwrap_or_else(|p| p.into_inner()).resume_acknowledge(n)
    }
}

struct State {
    frames: Frames,
    barriers: (usize, usize),
    handoff: Charge,
    closed: bool,
    error: Option<io::Error>,
    active: Instant,
    writing_since: Option<Instant>,
    replay_since: Option<Instant>,
    sample: IoSample,
}

#[derive(Default, Clone, Copy)]
struct Charge {
    bytes: usize,
    source: Option<((u64, u64), usize)>,
}

impl Charge {
    fn of(message: &Message) -> Self {
        if !netburrow_protocol::replayable(message) { return Self::default(); }
        match message {
            Message::Data(p) => Self {
                bytes: netburrow_protocol::tcp_data_len(p),
                source: Some(((p.from, p.source_epoch), p.payload.len())),
            },
            _ => Self { bytes: encode(message).map_or(MAX_FRAME, |b| b.len()), source: None },
        }
    }
}

struct Staging {
    total: (usize, usize),
    peer: (usize, usize),
    compatible: bool,
}

impl Staging {
    fn adjust(&self, state: &State, p: &netburrow_protocol::Packet, limits: &mut Limits) {
        use netburrow_protocol::local::{DATA_BYTES, DATA_PACKETS, PEER_BYTES, PEER_PACKETS};
        // 未确认、已排队和出队尚未编号三段共用 4096 帧 / 8 MiB；屏障按实际内帧
        // 计量，另保留一轮控制槽。投递给 Hook 的所有游戏包都已经移除 Delivery。
        const CONTROLS: usize = 64;
        const CONTROL_BYTES: usize = 128 * 1024;
        let header = netburrow_protocol::tcp_data_len(p) - p.payload.len();
        let headers = (state.frames.usage(None).0 + 1) * header;
        let other_frames = self.total.0 + state.barriers.0 + usize::from(state.handoff.bytes != 0) + CONTROLS;
        let other_bytes = self.total.1 + state.barriers.1 + state.handoff.bytes + CONTROL_BYTES + headers;
        limits.packets = limits.packets.saturating_sub(other_frames);
        if other_bytes > limits.bytes { limits.packets = 0; }
        limits.bytes = limits.bytes.saturating_sub(other_bytes);
        let mut peer = self.peer;
        if let Some((id, bytes)) = state.handoff.source && id == (p.from, p.source_epoch) {
            peer.0 += 1;
            peer.1 += bytes;
        }
        if !self.compatible {
            // 最多两个新版来源与一个旧来源共存时，旧来源仍有自己原来的预算。
            limits.peer_packets = limits.peer_packets.min((DATA_PACKETS - PEER_PACKETS - CONTROLS) / 2);
            limits.peer_bytes = limits.peer_bytes.min(
                (DATA_BYTES - PEER_BYTES - CONTROL_BYTES - DATA_PACKETS * header) / 2,
            );
        }
        limits.peer_packets = limits.peer_packets.saturating_sub(peer.0);
        limits.peer_bytes = limits.peer_bytes.saturating_sub(peer.1);
    }
}

impl State {
    fn discarded(&mut self, bytes: usize) {
        self.sample.discarded_packets += 1;
        self.sample.discarded_bytes += bytes as u64;
    }

    fn removed_since(&mut self, expected: (usize, usize)) {
        let (count, bytes) = self.frames.usage(None);
        self.sample.discarded_packets += (expected.0 - count) as u64;
        self.sample.discarded_bytes += (expected.1 - bytes) as u64;
    }

    fn admission(&mut self, result: Admission, bytes: usize, before: (usize, usize), drops: u64) {
        match result {
            Admission::Queued => {
                self.sample.accepted(bytes, Instant::now());
                // 可靠包入队时可能挤掉一个或多个已接纳的不可靠包。
                self.removed_since((before.0 + 1, before.1 + bytes));
            }
            Admission::Dropped if self.frames.dropped == drops => {
                // 旧游戏、已隔离成员的包不消耗队列容量，也不属于拥堵。
                self.discarded(bytes);
            }
            Admission::Dropped | Admission::PeerFailed(..) => {
                self.sample.rejected_packets += 1;
                self.sample.rejected_bytes += bytes as u64;
                self.sample.rejected_at.get_or_insert_with(Instant::now);
                self.removed_since(before);
            }
        }
    }

    fn finish_write(&mut self, now: Instant) {
        self.handoff = Charge::default();
        if let Some(start) = self.writing_since.take() {
            self.sample.write_elapsed(start, now);
        }
    }

    fn account_replay(&mut self, now: Instant) {
        if let Some(start) = &mut self.replay_since {
            // 跨采样的重放只计本段，保留不足一毫秒的余量。
            let elapsed = (now - *start).as_millis() as u64;
            self.sample.replay_ms += elapsed;
            *start += Duration::from_millis(elapsed);
        }
    }
}
enum CompletedFrame {
    Control,
    Game { bytes: usize, udp: bool },
    Replay { inner_bytes: usize },
}

#[derive(Clone, Default)]
pub(crate) struct Budget(Arc<Mutex<Vec<std::sync::Weak<Mutex<State>>>>>);
#[derive(Clone)]
pub(crate) struct Mailbox {
    state: Arc<Mutex<State>>,
    notify: Arc<Notify>,
    budget: Budget,
}
impl Mailbox {
    pub fn reopen(&self) {
        let mut s=self.state.lock().unwrap_or_else(|p|p.into_inner());
        let before = s.frames.usage(None);
        s.frames.discard_lossy();
        s.removed_since(before);
        s.closed=false;s.error=None;s.active=Instant::now();
    }
    #[cfg(any(windows, target_os = "macos"))]
    pub fn retain_bindings(&self, peers: &[netburrow_protocol::Peer]) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let before = state.frames.usage(None);
        state.frames.retain_bindings(peers);
        state.removed_since(before);
    }
    #[cfg(test)]
    pub fn new(by_source: bool) -> Self {
        Self::with_budget(by_source, Budget::default())
    }
    pub fn with_budget(by_source: bool, budget: Budget) -> Self {
        let state = Arc::new(Mutex::new(State {
            frames: Frames::new(by_source),
            barriers: (0, 0),
            handoff: Charge::default(),
            closed: false,
            error: None,
            active: Instant::now(),
            writing_since: None,
            replay_since: None,
            sample: IoSample::default(),
        }));
        {
            let mut queues = budget.0.lock().unwrap_or_else(|p| p.into_inner());
            queues.retain(|q| q.strong_count() > 0);
            queues.push(Arc::downgrade(&state));
        }
        Self {
            state,
            notify: Arc::new(Notify::new()),
            budget,
        }
    }
    pub fn post(&self, message: Message) -> io::Result<Admission> {
        self.post_tagged(message, false)
    }
    fn post_tagged(&self, message: Message, udp: bool) -> io::Result<Admission> {
        self.post_inner(message, udp, None).map(|v| v.expect("ordinary admission"))
    }
    fn post_inner(
        &self, message: Message, udp: bool, staging: Option<Staging>,
    ) -> io::Result<Option<Admission>> {
        let queues = self.budget.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            if let Message::Data(packet) = &message {
                state.discarded(packet.payload.len());
            }
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "local queue closed",
            ));
        }
        let mut limits = Limits::default();
        let game = if let Message::Data(p) = &message {
            let key = state.frames.packet_key(p);
            for queue in queues
                .iter()
                .filter_map(|q| q.upgrade())
                .filter(|q| !Arc::ptr_eq(q, &self.state))
            {
                let other = queue.lock().unwrap_or_else(|p| p.into_inner());
                let (count, bytes) = other.frames.usage(None);
                let (peer_count, peer_bytes) = other.frames.account_usage(key.0);
                limits.packets = limits.packets.saturating_sub(count);
                limits.bytes = limits.bytes.saturating_sub(bytes);
                limits.peer_packets = limits.peer_packets.saturating_sub(peer_count);
                limits.peer_bytes = limits.peer_bytes.saturating_sub(peer_bytes);
            }
            // 新版可靠记录仍在逐对层，给旧端留出空间；检查和接纳共用同一预算锁。
            if let Some(staging) = staging {
                staging.adjust(&state, p, &mut limits);
                if !staging.compatible && !state.frames.can_stage(p, limits) {
                    return Ok(None);
                }
            }
            Some((p.payload.len(), state.frames.usage(None), state.frames.dropped))
        } else {
            None
        };
        let charge = Charge::of(&message);
        let result = state
            .frames
            .push_limited(message, udp, limits)
            .map_err(io::Error::other);
        if let (Some((bytes, before, drops)), Ok(admission)) = (game, &result) {
            state.admission(*admission, bytes, before, drops);
        } else if charge.bytes != 0 && matches!(result, Ok(Admission::Queued)) {
            state.barriers.0 += 1;
            state.barriers.1 += charge.bytes;
        }
        drop(state);
        self.notify.notify_one();
        result.map(Some)
    }
    fn observed(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).active = Instant::now();
    }
    pub fn age(&self) -> Duration {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active
            .elapsed()
    }
    pub fn take_sample(&self) -> IoSample {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        state.account_replay(now);
        let mut sample = std::mem::take(&mut state.sample);
        let (packets, bytes) = state.frames.usage(None);
        sample.queued_packets = packets as u64;
        sample.queued_bytes = bytes as u64;
        sample.oldest_ms = state.frames.oldest_packet_at().map(|at| (now - at).as_millis() as u64);
        sample.writing_ms = state.writing_since.map(|at| (now - at).as_millis() as u64);
        sample
    }
    fn completed(&self, session: &Session, sequence: Option<u64>, frame: CompletedFrame) {
        let now = Instant::now();
        // 与 Writer::take_sample 一样先锁窗口再锁队列。采样不能把一帧同时算成在写和已写。
        let mut window = sequence.map(|n| {
            (session.window.lock().unwrap_or_else(|p| p.into_inner()), n)
        });
        if let Some((window, n)) = &mut window {
            window.mark_written(*n);
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.finish_write(now);
        match frame {
            CompletedFrame::Control => {}
            CompletedFrame::Game { bytes, udp } => {
                state.sample.written_packets += 1;
                state.sample.written_bytes += bytes as u64;
                if udp {
                    state.sample.udp_packets += 1;
                    state.sample.udp_bytes += bytes as u64;
                }
            }
            CompletedFrame::Replay { inner_bytes } => {
                state.sample.replay_frames += 1;
                state.sample.replay_bytes += inner_bytes as u64;
            }
        }
    }
    fn finish_writing(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        state.finish_write(now);
        state.account_replay(now);
        state.replay_since = None;
    }
    pub fn fail_peer(&self, peer: u64, epoch: u64) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let before = state.frames.usage(None);
        state.frames.fail(peer, epoch);
        state.removed_since(before);
        drop(state);
        self.notify.notify_one();
    }
    pub fn set_local_epoch(&self, epoch: u64) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let before = state.frames.usage(None);
        state.frames.set_local_epoch(epoch);
        state.removed_since(before);
    }
    pub fn dropped(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .frames
            .dropped
    }
    pub fn fault(&self) -> Option<(u64, u64)> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .frames
            .fault()
    }
    pub fn close(&self, error: Option<io::Error>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        state.error = error;
        drop(state);
        self.notify.notify_one();
    }
    pub async fn recv(&self) -> Option<io::Result<Message>> {
        self.next(true).await.map(|v| v.map(|(m, _)| m))
    }
    async fn next(&self, faults: bool) -> Option<io::Result<(Message, bool)>> {
        loop {
            let notified = self.notify.notified();
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(e) = state.error.take() {
                    return Some(Err(e));
                }
                if faults {
                    if let Some((peer, epoch)) = state.frames.fault() {
                        return Some(Ok((Message::IpcPeerFault { peer, epoch }, false)));
                    }
                }
                if let Some((message, udp, queued_at)) = state.frames.pop_timed() {
                    let now = Instant::now();
                    let charge = Charge::of(&message);
                    if charge.bytes != 0 && charge.source.is_none() {
                        state.barriers.0 -= 1;
                        state.barriers.1 -= charge.bytes;
                    }
                    // 入口交给主循环、出口开始写都在这里计一次；心跳和控制帧不稀释游戏包分布。
                    if matches!(message, Message::Data(_)) {
                        state.sample.dequeued(queued_at, now);
                    }
                    if !faults {
                        state.handoff = charge;
                        state.writing_since = Some(now);
                    }
                    return Some(Ok((message, udp)));
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

pub(crate) struct Writer {
    pub session: Session,
    pub queue: Mailbox,
    pub completed: Arc<AtomicU64>,
    pub udp_completed: Arc<AtomicU64>,
    failure: Arc<Mutex<Option<(io::ErrorKind,String)>>>,
    deadline: Duration,
    task: JoinHandle<()>,
}
impl Writer {
    pub fn with_budget(
        socket: OwnedWriteHalf,
        by_source: bool,
        deadline: Duration,
        budget: Budget,
    ) -> Self {
        let queue = Mailbox::with_budget(by_source, budget);
        let input = queue.clone();
        let completed = Arc::new(AtomicU64::new(0));
        let done = completed.clone();
        let failure = Arc::new(Mutex::new(None));
        let udp_completed = Arc::new(AtomicU64::new(0));
        let session=Session::default();
        let task=spawn_writer(socket,input,done,udp_completed.clone(),failure.clone(),deadline,session.clone());
        Self {session,queue,completed,udp_completed,failure,deadline,task}
    }
    pub async fn suspend(&mut self) {
        self.task.abort();
        // Cancellation must finish before a replacement snapshots the replay window.
        let _ = (&mut self.task).await;
        self.queue.finish_writing();
    }
    pub fn rebind(&mut self,socket:OwnedWriteHalf) {
        self.task.abort();self.queue.reopen();
        *self.failure.lock().unwrap_or_else(|p|p.into_inner())=None;
        self.task=spawn_writer(socket,self.queue.clone(),self.completed.clone(),self.udp_completed.clone(),self.failure.clone(),self.deadline,self.session.clone());
    }
    pub fn send(&self, message: Message) -> io::Result<Admission> {
        self.send_data(message, false)
    }
    #[cfg(any(windows, target_os = "macos"))]
    pub fn stage(&self, packet: netburrow_protocol::Packet) -> io::Result<Option<Admission>> {
        self.check()?;
        self.stage_ipc(packet, false)
    }
    #[cfg(any(windows, target_os = "macos"))]
    pub fn stage_compat(&self, packet: netburrow_protocol::Packet) -> io::Result<Admission> {
        if !self.session.enabled() { self.check()?; }
        self.stage_ipc(packet, true).map(|v| v.expect("compatibility admission"))
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn stage_ipc(&self, packet: netburrow_protocol::Packet, compatible: bool) -> io::Result<Option<Admission>> {
        // 与 completed / take_sample 保持同一锁序，窗口确认与队列接纳只能二选一先发生。
        let window = self.session.window.lock().unwrap_or_else(|p| p.into_inner());
        let usage = Staging {
            total: (window.pending_len(), window.pending_bytes()),
            peer: window.pending_for((packet.from, packet.source_epoch)),
            compatible,
        };
        self.queue.post_inner(Message::Data(packet), false, Some(usage))
    }
    pub fn take_sample(&self) -> IoSample {
        let mut window = self.session.window.lock().unwrap_or_else(|p| p.into_inner());
        let mut sample = self.queue.take_sample();
        sample.window = window.snapshot();
        if let Some((at, elapsed)) = window.take_ack_peak() {
            sample.max_ack_ms = elapsed.as_millis() as u64;
            sample.max_ack_at = Some(at);
        }
        sample
    }
    pub fn check(&self) -> io::Result<()> {
        match self.failure.lock().unwrap_or_else(|p|p.into_inner()).as_ref() {
            Some((kind,e)) => Err(io::Error::new(*kind,e.clone())), None => Ok(())
        }
    }
    pub fn report_failure(&self, error: io::Error) {
        *self.failure.lock().unwrap_or_else(|p| p.into_inner()) = Some((error.kind(),error.to_string()));
        self.task.abort();
        self.queue.close(None);
    }
    pub fn count(&self) -> u64 { self.completed.load(Ordering::Relaxed) }
    pub fn slow(&self) -> bool {
        self.queue.state.lock().unwrap_or_else(|p| p.into_inner()).writing_since.is_some_and(|t| t.elapsed() >= netburrow_protocol::local::IPC_WARNING)
    }
    pub fn udp_count(&self) -> u64 {self.udp_completed.load(Ordering::Relaxed)}
    pub fn send_data(&self, message: Message, udp: bool) -> io::Result<Admission> {
        if !self.session.enabled() {
            if let Err(error) = self.check() {
                if let Message::Data(packet) = &message {
                    self.queue.state.lock().unwrap_or_else(|p| p.into_inner()).discarded(packet.payload.len());
                }
                return Err(error);
            }
        }
        self.queue.post_tagged(message, udp)
    }
    pub async fn drain(&self) -> io::Result<()> {
        tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                self.check()?;
                let idle = {
                    let state = self.queue.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.replay_since.is_none() && state.writing_since.is_none() && state.frames.is_empty()
                };
                if idle {return self.check();}
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "control drain deadline"))?
    }
}

fn spawn_writer(mut socket:OwnedWriteHalf,input:Mailbox,done:Arc<AtomicU64>,udp_done:Arc<AtomicU64>,error:Arc<Mutex<Option<(io::ErrorKind,String)>>>,deadline:Duration,session:Session)->JoinHandle<()> {
    tokio::spawn(async move {
        let result = async {
            let replay_start = Instant::now();
            let replay = session.window.lock().unwrap_or_else(|p| p.into_inner()).pending();
            if !replay.is_empty() {
                input.state.lock().unwrap_or_else(|p| p.into_inner()).replay_since = Some(replay_start);
                for (sequence, body) in replay {
                    let inner_bytes = body.len();
                    input.state.lock().unwrap_or_else(|p| p.into_inner()).writing_since = Some(Instant::now());
                    let bytes = encode(&Message::SessionFrame { sequence, body })?;
                    tokio::time::timeout(deadline, socket.write_all(&bytes))
                        .await
                        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "replay write deadline"))??;
                    input.completed(&session, Some(sequence), CompletedFrame::Replay { inner_bytes });
                }
                input.finish_writing();
            }
            while let Some(message) = input.next(false).await {
                let (message, udp) = message?;
                let frame = match &message {
                    Message::Data(p) => CompletedFrame::Game { bytes: p.payload.len(), udp },
                    _ => CompletedFrame::Control,
                };
                let (bytes, sequence) = if session.enabled() && netburrow_protocol::replayable(&message) {
                    let body = encode(&message)?;
                    let retained = body.clone();
                    let sequence = {
                        let mut window = session.window.lock().unwrap_or_else(|p| p.into_inner());
                        let mut state = input.state.lock().unwrap_or_else(|p| p.into_inner());
                        let sequence = window.retain_tagged(retained, state.handoff.source)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("resume buffer exhausted: {e}")))?;
                        state.handoff = Charge::default();
                        sequence
                    };
                    (encode(&Message::SessionFrame { sequence, body })?, Some(sequence))
                } else {
                    (encode(&message)?, None)
                };
                drop(message);
                tokio::time::timeout(deadline, socket.write_all(&bytes))
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "socket frame write deadline"))??;
                if matches!(frame, CompletedFrame::Game { .. }) {
                    done.fetch_add(1, Ordering::Relaxed);
                    if udp {
                        udp_done.fetch_add(1, Ordering::Relaxed);
                    }
                }
                input.completed(&session, sequence, frame);
            }
            Ok::<_,io::Error>(())
        }.await;
        if let Err(e)=result {
            *error.lock().unwrap_or_else(|p|p.into_inner())=Some((e.kind(),e.to_string()));
            input.finish_writing();
            if !session.enabled() {input.close(None);}
        }
    })
}
impl Drop for Writer {
    fn drop(&mut self) {
        self.task.abort();
        self.queue.close(None);
    }
}

#[cfg(test)]
pub(crate) fn reader(
    socket: impl AsyncRead + Unpin + Send + 'static,
    queue: Mailbox,
    ipc: bool,
) -> JoinHandle<()> {
    reader_inner(socket,queue,ipc,None)
}
pub(crate) fn reader_resumable(socket:impl AsyncRead+Unpin+Send+'static,queue:Mailbox,ipc:bool,session:Session,ack_queue:Mailbox)->JoinHandle<()> {
    reader_inner(socket,queue,ipc,Some((session,ack_queue)))
}
fn reader_inner(mut socket:impl AsyncRead+Unpin+Send+'static,queue:Mailbox,ipc:bool,session:Option<(Session,Mailbox)>)->JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let result = read_frame(&mut socket, ipc).await;
            match result {
                Ok(mut message) => {
                    let mut sequence=None;
                    if let Some((link,ack))=&session {
                        let result=(||->io::Result<bool>{
                            match &message {
                                Message::SessionAck(n)=>{link.acknowledge(*n)?;return Ok(false);}
                                Message::RecoveryOffer(_)=>link.enable(),
                                Message::SessionFrame {sequence:n,body}=>{
                                    if !link.enabled(){return Err(io::Error::new(io::ErrorKind::InvalidData,"resume frame before negotiation"));}
                                    if !link.window.lock().unwrap_or_else(|p|p.into_inner()).classify(*n)? {
                                        ack.post(Message::SessionAck(link.received()))?;return Ok(false);
                                    }
                                    sequence=Some(*n);
                                    message=netburrow_protocol::decode_session_body(body)?;
                                }
                                _=>{}
                            }
                            Ok(true)
                        })();
                        match result {Ok(false)=>continue,Ok(true)=>{},Err(e)=>{queue.close(Some(e));return;}}
                    }
                    if matches!(message, Message::Online(_)) {
                        queue.close(Some(io::Error::other("secure session frame on incompatible stream")));
                        return;
                    }
                    if !ipc
                        && matches!(
                            message,
                            Message::IpcHelloV2 { .. }
                                | Message::IpcAccepted(_)
                                | Message::IpcHealth(_)
                                | Message::IpcPeerFault { .. }
                        )
                    {
                        queue.close(Some(io::Error::other("local message received from Relay")));
                        return;
                    }
                    queue.observed();
                    if let Err(e) = queue.post(message) {
                        queue.close(Some(e));
                        return;
                    }
                    if let (Some(n),Some((link,ack)))=(sequence,&session) {
                        let result=link.window.lock().unwrap_or_else(|p|p.into_inner()).received(n);
                        if let Err(e)=result.and_then(|_|ack.post(Message::SessionAck(link.received())).map(|_|())) {queue.close(Some(e));return;}
                    }
                }
                Err(e) => {
                    queue.close(Some(e));
                    return;
                }
            }
        }
    })
}
async fn read_frame(input: &mut (impl AsyncRead + Unpin), ipc: bool) -> io::Result<Message> {
    let mut length = [0; 4];
    // Idle and in-progress framing have separate deadlines; no cancellation loses a prefix.
    if ipc {
        tokio::time::timeout(IPC_TIMEOUT, input.read_exact(&mut length[..1]))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC liveness deadline"))??;
    } else {
        input.read_exact(&mut length[..1]).await?;
    }
    let body = async {
        input.read_exact(&mut length[1..]).await?;
        let size = u32::from_be_bytes(length) as usize;
        if !(5..=MAX_FRAME - 4).contains(&size) {
            return Err(io::Error::other("invalid frame length"));
        }
        let mut body = vec![0; size];
        input.read_exact(&mut body).await?;
        decode(&body)
    };
    if ipc {
        tokio::time::timeout(IPC_TIMEOUT, body)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC partial frame deadline"))?
    } else {
        body.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn all_handoff_stages_share_one_direction_budget() {
        let budget = Budget::default();
        let first = Mailbox::with_budget(true, budget.clone());
        let second = Mailbox::with_budget(true, budget);
        let packet = || {
            Message::Data(netburrow_protocol::Packet {
                delivery: None,
                from: 20,
                to: 10,
                source_epoch: 200,
                target_epoch: 100,
                channel: 0,
                send_type: 2,
                payload: vec![1; 256],
            })
        };
        for _ in 0..2000 {
            first.post(packet()).unwrap();
        }
        for _ in 0..1072 {
            assert_eq!(second.post(packet()).unwrap(), Admission::Queued);
        }
        assert_eq!(
            second.post(packet()).unwrap(),
            Admission::PeerFailed(20, 200)
        );
        first.fail_peer(20, 200);
        assert_eq!(
            first.recv().await.unwrap().unwrap(),
            Message::IpcPeerFault {
                peer: 20,
                epoch: 200
            }
        );
    }
    #[tokio::test]
    async fn relay_cannot_send_local_fault_commands() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let queue = Mailbox::new(true);
        let task = reader(rx, queue.clone(), false);
        tx.write_all(
            &encode(&Message::IpcPeerFault {
                peer: 10,
                epoch: 100,
            })
            .unwrap(),
        )
        .await
        .unwrap();
        assert!(queue.recv().await.unwrap().is_err());
        task.await.unwrap();
    }
}
