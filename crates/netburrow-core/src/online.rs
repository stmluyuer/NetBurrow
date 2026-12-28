//! 可信原版组。连接断开时逐对记录仍由主循环持有；本层只恢复旧协议的必要逐跳进度。
mod queue;
mod transport;

use crate::{
    Room, StartRequest, TrustedServer,
    mesh::{Awake, Grant, Policy, RoomCommand, RoomEvent, RoomMember},
    text as tr,
};
use netburrow_protocol::{
    Group, Message, Peer, RECOVERY_TIMEOUT, RESUME_INVALID_PROGRESS, RESUME_REJOIN_ALLOWED, Token,
    decode_session_body,
    delivery::{Frame as Pair, Lane},
    online::{Endpoint, Frame, LEASE, Member, Permit, Roster},
    replayable,
    resume::Window,
};
use queue::{Inbox, Outbound, Outbox, Signals};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    task::JoinHandle,
    time::{MissedTickBehavior, interval, timeout},
};

type Result<T> = std::result::Result<T, Fault>;

#[derive(Clone, Copy)]
enum Fault {
    Network,
    Identity,
    Protocol,
    Unauthorized,
    Rejected,
    Conflict,
    Pending,
    Rejoin,
    Progress,
    Expired,
}

impl Fault {
    fn response(reason: &str) -> Self {
        match reason {
            "group is not allowed" => Self::Unauthorized,
            "steam_id is already bound in this group" => Self::Conflict,
            "session resume pending" => Self::Pending,
            RESUME_REJOIN_ALLOWED => Self::Rejoin,
            RESUME_INVALID_PROGRESS => Self::Progress,
            _ => Self::Rejected,
        }
    }

    fn hint(self) -> String {
        match self {
            Self::Network => tr!("无法联系可信入口，请检查网络和管理员提供的地址。", "Cannot reach the trusted endpoint. Check the network and administrator's settings."),
            Self::Identity => tr!("未能验证服务器身份。请核对管理员提供的证书、服务名和系统时间；没有改用明文。", "Server identity could not be verified. Check the administrator's certificate, server name and clock. No plaintext fallback."),
            Self::Protocol => tr!("可信入口的协议或能力应答不匹配，请核对配套 Relay 版本。", "Trusted protocol or capability mismatch. Check the Relay version."),
            Self::Unauthorized => tr!("组码未授权，请联系管理员。", "Group code is not authorized. Contact the administrator."),
            Self::Conflict => tr!("组内已有该游戏身份。请确认没有重复接入，原绑定不会被覆盖。", "This game identity is in use. Check for duplicate clients. The existing binding is preserved."),
            Self::Rejected | Self::Pending | Self::Rejoin => tr!("可信入口未接受本次会话。请核对组授权和服务器状态。", "The trusted endpoint did not accept the session. Check group access and server status."),
            Self::Progress => tr!("可靠记录无法连续恢复，已停止接续。未确认消息的结果未知。", "Reliable progress could not be restored. Unconfirmed delivery is unknown."),
            Self::Expired => tr!("可信入口恢复超时，请重新启用联机。未确认消息的结果未知。", "Trusted session recovery timed out. Reconnect. Unconfirmed delivery is unknown."),
        }.into()
    }
}

fn target(request: &StartRequest) -> std::result::Result<(&TrustedServer, Group), String> {
    let Room::Trusted { server, .. } = &request.room else { return Err(Fault::Protocol.hint()) };
    Ok((server, crate::settings::parse_group(&request.settings.group)?))
}

pub(crate) async fn probe(request: &StartRequest) -> std::result::Result<(), String> {
    let (server, group) = target(request)?;
    transport::check(server, group).await.map_err(Fault::hint)
}

#[derive(Clone)]
struct Session {
    own: u64,
    key: Token,
    direct: bool,
    roster: Roster,
}

impl Session {
    fn new(own: u64, key: Token, direct: bool, roster: Roster) -> Result<Self> {
        let session = Self { own, key, direct, roster };
        if !session.roster.members.windows(2).all(|m| m[0].peer.client_id < m[1].peer.client_id)
            || !session.member(own).is_some_and(|m| m.online && m.secure)
        {
            return Err(Fault::Protocol);
        }
        Ok(session)
    }

    fn member(&self, id: u64) -> Option<&Member> {
        let members = &self.roster.members;
        members.binary_search_by_key(&id, |m| m.peer.client_id).ok().map(|i| &members[i])
    }

    fn me(&self) -> &Member {
        self.member(self.own).expect("validated roster")
    }

    fn members(&self) -> RoomEvent {
        RoomEvent::Members {
            own: self.own,
            peers: self
                .roster
                .members
                .iter()
                .map(|m| RoomMember {
                    peer: m.peer.clone(),
                    compatible: !m.secure,
                    online: m.online,
                    smart: m.smart,
                    connection: m.connection,
                })
                .collect(),
        }
    }

    fn targets(&self) -> Vec<Endpoint> {
        self.roster
            .members
            .iter()
            .filter(|m| m.peer.client_id != self.own && m.secure && m.online && m.smart)
            .map(Member::endpoint)
            .collect()
    }

    fn valid(&self, from: &Peer, to: &Peer, outgoing: bool) -> bool {
        let (own, remote) = if outgoing { (from, to) } else { (to, from) };
        own == &self.me().peer
            && own.steam_id != 0
            && remote.steam_id != 0
            && remote.client_id != self.own
            && self.member(remote.client_id).is_some_and(|m| m.secure && m.online && &m.peer == remote)
    }
}

struct LeaseRequest {
    nonce: u64,
    awake: Awake,
    sent: Instant,
    wall: SystemTime,
    revision: u64,
    targets: Vec<Endpoint>,
}

impl LeaseRequest {
    fn deadline(&self, valid: Duration) -> Option<Instant> {
        let elapsed = self.sent.elapsed();
        let wall = self.wall.elapsed().ok()?;
        let available = LEASE.min(valid).saturating_sub(Duration::from_secs(1));
        if !self.awake.valid() || elapsed.abs_diff(wall) > Duration::from_secs(1) || elapsed.max(wall) >= available {
            return None;
        }
        Some(self.sent + available.saturating_sub(wall.saturating_sub(elapsed)))
    }
}

struct State {
    session: Session,
    window: Window,
    game: Option<(u64, u64)>,
    retired_through: u64,
    inbox: Inbox,
    outbox: Outbox,
    grants: HashMap<u64, Grant>,
    series: HashMap<u64, u64>,
    restart: HashSet<u64>,
    delivered: HashMap<u64, (Endpoint, Endpoint, Grant)>,
    control_visible: bool,
    wait_snapshot: bool,
    requests: VecDeque<LeaseRequest>,
    refresh: bool,
    current: Policy,
    connected: bool,
    next: u64,
    pings: VecDeque<(u64, Instant)>,
    last_pong: Instant,
    recovery_deadline: Option<tokio::time::Instant>,
}

impl State {
    fn new(session: Session, current: Policy) -> Self {
        Self {
            session,
            current,
            connected: true,
            next: 0,
            window: Window::default(),
            game: None,
            retired_through: 0,
            inbox: Inbox::default(),
            outbox: Outbox::default(),
            grants: HashMap::new(),
            series: HashMap::new(),
            restart: HashSet::new(),
            delivered: HashMap::new(),
            control_visible: true,
            wait_snapshot: false,
            requests: VecDeque::new(),
            refresh: true,
            pings: VecDeque::new(),
            last_pong: Instant::now(),
            recovery_deadline: None,
        }
    }

    fn joined(&mut self) -> Result<()> {
        self.inbox.push(self.session.members())?;
        if !self.session.direct {
            self.inbox.push(RoomEvent::Notice {
                peer: None,
                detail: tr!(
                    "此可信入口已关闭直连协商，仅使用加密中继。",
                    "Direct signaling is disabled here. Using the encrypted relay."
                )
                .into(),
            })?;
        }
        Ok(())
    }

    fn current_game(&self) -> bool {
        let peer = &self.session.me().peer;
        self.game == Some((peer.steam_id, peer.epoch))
    }

    fn invalidate_game(&mut self) {
        self.game = None;
        self.retired_through =
            self.window.snapshot().acknowledged_through + self.window.pending_len() as u64;
        self.outbox.invalidate_game();
        self.inbox.invalidate_game();
    }

    fn revoke(&mut self, peer: u64) -> Result<()> {
        self.series.remove(&peer);
        // 与该关系有关的未决续权也一并失效；不能凭快照中碰巧相同的端点复活。
        for request in &mut self.requests {
            request.targets.retain(|e| e.id != peer);
        }
        self.delivered.remove(&peer);
        self.inbox.retire(peer, false);
        self.outbox.retire(peer, false);
        if let Some(grant) = self.grants.remove(&peer) {
            grant.authority.close();
            self.inbox.push(RoomEvent::Grant { peer, grant: None })?;
        }
        Ok(())
    }

    fn reset_grants(&mut self) -> Result<()> {
        self.requests.clear();
        self.restart.clear();
        for peer in self.grants.keys().copied().collect::<Vec<_>>() {
            self.revoke(peer)?;
        }
        Ok(())
    }

    fn expire(&mut self, peer: u64) -> Result<()> {
        self.revoke(peer)?;
        if self.session.member(peer).is_some_and(|m| m.online && m.smart) {
            self.restart.insert(peer);
            self.refresh = true;
        }
        Ok(())
    }

    fn targets(&self) -> Vec<Endpoint> {
        self.session.targets().into_iter().filter(|e| !self.restart.contains(&e.id)).collect()
    }

    fn roster(&mut self, roster: Roster) -> Result<()> {
        // 恢复握手先给当前视图；旧的有序屏障仅消费序号，不允许旧关系再度开放。
        if roster.serial <= self.session.roster.serial {
            return Ok(());
        }
        let session = Session::new(self.session.own, self.session.key, self.session.direct, roster)?;
        if session.me().connection != self.session.me().connection {
            return Err(Fault::Protocol);
        }
        for previous in &self.session.roster.members {
            let id = previous.peer.client_id;
            if id != self.session.own
                && session.member(id).is_none_or(|m| !m.online || m.connection != previous.connection)
            {
                self.inbox.retire(id, true);
                self.outbox.retire(id, true);
            }
        }
        for id in self.grants.keys().copied().collect::<Vec<_>>() {
            let old = self.session.member(id);
            let keep = session.member(id).is_some_and(|m| {
                // 对端仅掉线时保留原期限；换连接、退出、换许可或身份失效不会被旧响应续期。
                m.smart && m.secure && old.is_some_and(|o| o.endpoint() == m.endpoint())
            });
            if !keep {
                self.revoke(id)?;
            } else if session.member(id).is_some_and(|m| !m.online) {
                self.grants[&id].authority.freeze();
            }
        }
        if self.current.smart && session.direct && session.targets() != self.session.targets() {
            self.refresh = true;
        }
        self.session = session;
        self.inbox.push(self.session.members())
    }

    fn lease(&mut self, policy: Policy) -> Result<Outbound> {
        self.refresh = false;
        if policy != self.current {
            self.reset_grants()?;
            self.current = policy;
        }
        for peer in self.grants.keys().copied().collect::<Vec<_>>() {
            if !self.grants[&peer].live() {
                self.expire(peer)?;
            }
        }
        self.next += 1;
        let nonce = self.next;
        let smart = self.session.direct && policy.smart;
        let targets = if smart { self.targets() } else { Vec::new() };
        if smart {
            self.requests.retain(|r| r.deadline(LEASE).is_some());
            while self.requests.len() >= 6 {
                self.requests.pop_front();
            }
            self.requests.push_back(LeaseRequest {
                nonce,
                awake: Awake::now(),
                sent: Instant::now(),
                wall: SystemTime::now(),
                revision: policy.revision,
                targets: targets.clone(),
            });
        }
        Ok(Outbound::control(Message::Online(Frame::Lease {
            nonce,
            revision: policy.revision,
            smart,
            targets,
        })))
    }

    fn permit(&mut self, nonce: u64, own: Endpoint, others: Vec<Permit>, policy: Policy) -> Result<()> {
        if !self.session.direct
            || !policy.smart
            || own.revision != policy.revision
            || self.session.me().endpoint() != own
            || !self.session.me().smart
        {
            return Ok(());
        }
        let Some(request) = self.requests.iter().find(|r| r.nonce == nonce && r.revision == policy.revision)
        else {
            return Ok(());
        };
        let mut approved = Vec::new();
        for Permit { endpoint: remote, valid_ms, series } in others {
            if !request.targets.contains(&remote) {
                continue;
            }
            let Some(expires) = request.deadline(Duration::from_millis(u64::from(valid_ms))) else { continue };
            if remote.id == self.session.own
                || !self
                    .session
                    .member(remote.id)
                    .is_some_and(|m| m.secure && m.smart && m.online && m.endpoint() == remote)
            {
                continue;
            }
            if self.series.get(&remote.id).is_some_and(|s| *s > series)
                || (self.series.get(&remote.id) == Some(&series)
                    && self.grants.get(&remote.id).is_some_and(|g| g.negotiable() && g.expires >= expires))
            {
                continue;
            }
            approved.push((remote, expires, series));
        }
        for (remote, expires, series) in approved {
            let peer = remote.id;
            if self.grants.get(&peer).is_some_and(|g| !g.negotiable()) {
                self.expire(peer)?;
                continue;
            }
            if self.series.get(&peer).is_some_and(|s| *s != series) {
                self.revoke(peer)?;
            }
            let authority = self.grants.get(&peer).map(|g| g.authority.clone()).unwrap_or_default();
            let grant = Grant::new(policy.revision, remote.revision, expires, authority);
            self.series.insert(peer, series);
            self.grants.insert(peer, grant.clone());
            self.inbox.push(RoomEvent::Grant { peer, grant: Some(grant) })?;
        }
        Ok(())
    }

    fn heartbeat(&mut self) -> Result<Outbound> {
        if self.last_pong.elapsed() >= Duration::from_secs(8) {
            return Err(Fault::Network);
        }
        for peer in self.grants.keys().copied().collect::<Vec<_>>() {
            if !self.grants[&peer].live() {
                self.expire(peer)?;
            }
        }
        self.next += 1;
        self.pings.push_back((self.next, Instant::now()));
        Ok(Outbound::control(Message::Ping(self.next)))
    }

    fn receive(&mut self, msg: Message, policy: Policy) -> Result<()> {
        let (message, sequence) = match msg {
            Message::SessionAck(through) => {
                return self.window.acknowledge(through).map_err(|_| Fault::Progress);
            }
            Message::SessionFrame { sequence, body } => {
                if !self.window.classify(sequence).map_err(|_| Fault::Progress)? {
                    self.outbox.ack(self.window.received_through());
                    return Ok(());
                }
                (decode_session_body(&body).map_err(|_| Fault::Protocol)?, Some(sequence))
            }
            other if replayable(&other) => return Err(Fault::Protocol),
            other => (other, None),
        };
        match message {
            Message::Pong(n) => {
                if let Some(i) = self.pings.iter().position(|&(sent, _)| sent == n) {
                    let now = Instant::now();
                    let ms = now.duration_since(self.pings[i].1).as_millis() as u64;
                    self.last_pong = now;
                    self.recovery_deadline = None;
                    self.pings.drain(..=i);
                    self.inbox.push(RoomEvent::Ping(ms))?;
                }
            }
            Message::Error(reason) if matches!(reason.as_str(), "target connection is slow" | "target connection closed") => {
                // 旧端没有逐对确认。用随后的名单移除该成员，不能因此关闭其它关系。
                self.inbox.push(RoomEvent::Notice {
                    peer: None,
                    detail: tr!("一位兼容成员断开，发给该成员的未确认结果未知；其他连接仍可用。",
                        "A compatible peer disconnected. Unconfirmed delivery to them is unknown; other paths remain available.").into(),
                })?;
            }
            Message::Error(reason) => return Err(Fault::response(&reason)),
            Message::Statuses(statuses) => self.inbox.push(RoomEvent::Statuses(statuses))?,
            Message::Data(p) if sequence.is_some() && p == netburrow_protocol::online::retired_record() => {
                // 消费原序号；没有游戏载荷，也没有当前投递关系。
            }
            Message::Data(p) => {
                if self.current_game() && self.session.compatible(&p, false) {
                    self.inbox.push(RoomEvent::Compat(p))?;
                }
            }
            Message::Online(Frame::Roster(roster)) => self.roster(roster)?,
            Message::Online(Frame::Permit { nonce, own, others }) => self.permit(nonce, own, others, policy)?,
            Message::Online(Frame::Ready { from, to }) => {
                if self.current_game() && self.session.valid(&from, &to, false) {
                    self.inbox.push(RoomEvent::Ready { from, to })?;
                }
            }
            Message::Online(Frame::Signal { from, to, series, bytes }) => {
                if self.session.me().endpoint() == to
                    && self.series.get(&from.id) == Some(&series)
                    && self.session.member(from.id).is_some_and(|m| m.endpoint() == from)
                    && self.session.signal_valid(&self.grants, policy, from.id, to.revision, from.revision)
                {
                    self.inbox.push(RoomEvent::Signal {
                        peer: from.id,
                        local: to.revision,
                        remote: from.revision,
                        bytes,
                    })?;
                }
            }
            Message::Online(Frame::Data(bytes)) => {
                if self.current_game() && let Ok(data) = Pair::decode(&bytes)
                    && self.session.valid(data.from(), data.to(), false)
                {
                    self.inbox.push(RoomEvent::Data { peer: data.from().client_id, bytes })?;
                }
            }
            _ => return Err(Fault::Protocol),
        }
        if let Some(n) = sequence {
            self.window.received(n).map_err(|_| Fault::Progress)?;
            self.outbox.ack(n);
        }
        Ok(())
    }

    fn disconnected(&mut self) {
        for grant in self.grants.values() {
            grant.authority.freeze();
        }
        self.connected = false;
        self.control_visible = false;
        self.wait_snapshot = false;
        self.delivered.clear();
        self.refresh = true;
        self.requests.clear();
        self.pings.clear();
        self.outbox.disconnected();
        self.inbox.disconnected();
    }

    fn recovered(&mut self, session: Session, received: Option<u64>) -> Result<()> {
        let mut pending = Vec::new();
        if let Some(through) = received {
            self.window.resume_acknowledge(through).map_err(|_| Fault::Progress)?;
            self.reset_grants()?;
            pending = self.inbox.recover_compatible(&session);
            self.session = session;
            self.last_pong = Instant::now();
            self.connected = true;
            self.inbox.push(RoomEvent::Recovered)?;
        } else {
            for grant in self.grants.values() {
                grant.authority.close();
            }
            let deadline = self.recovery_deadline;
            let written = std::mem::take(&mut self.inbox.written);
            *self = Self::new(session, self.current);
            self.recovery_deadline = deadline;
            self.inbox.written = written;
            self.control_visible = false;
            self.inbox.push(RoomEvent::Rejoined)?;
        }
        self.joined()?;
        self.inbox.restore_compatible(pending);
        Ok(())
    }

    fn event(&mut self, policy: Policy) -> Option<RoomEvent> {
        while let Some(event) = self.inbox.pop() {
            let current = match &event {
                RoomEvent::Grant { peer, grant: Some(g) } => {
                    self.connected
                        && g.negotiable()
                        && self.grants.get(peer).is_some_and(|active| {
                            active.authority.same(&g.authority) && active.expires >= g.expires
                        })
                        && self.session.signal_valid(&self.grants, policy, *peer, g.local, g.remote)
                }
                RoomEvent::Signal { peer, local, remote, .. } => {
                    self.connected && self.session.signal_valid(&self.grants, policy, *peer, *local, *remote)
                        && self.delivered.get(peer).is_some_and(|(_, _, shown)| shown.negotiable()
                            && self.grants.get(peer).is_some_and(|g| g.authority.same(&shown.authority)))
                }
                RoomEvent::Compat(p) => self.current_game() && self.session.compatible(p, false),
                _ => true,
            };
            if current {
                match &event {
                    RoomEvent::Grant { peer, grant: Some(g) } => {
                        let own = self.session.me().endpoint();
                        let remote = self.session.member(*peer).expect("validated permit").endpoint();
                        self.delivered.insert(*peer, (own, remote, g.clone()));
                    }
                    RoomEvent::Recovered | RoomEvent::Rejoined => self.wait_snapshot = true,
                    RoomEvent::Members { .. } if self.wait_snapshot => {
                        self.control_visible = true;
                        self.wait_snapshot = false;
                    }
                    RoomEvent::Disconnected => self.control_visible = false,
                    _ => {}
                }
                return Some(event);
            }
        }
        None
    }

    fn send(&mut self, cmd: RoomCommand, policy: Policy) -> bool {
        let binding = match &cmd {
            RoomCommand::Bind { steam_id, epoch } => Some((*steam_id, *epoch)),
            RoomCommand::Data { .. } | RoomCommand::Ready { .. } | RoomCommand::Compat(_)
                if !self.current_game() => return false,
            _ => None,
        };
        if let Some(identity) = binding && self.game.is_some_and(|current| current != identity) {
            self.invalidate_game();
        }
        // 在主循环消费新快照及新许可前，旧异步任务不能借重复的许可数字发出信令。
        if let RoomCommand::Signal { peer, local, remote, grant: submitted, .. } = &cmd
            && !self.delivered.get(peer).is_some_and(|(a, b, grant)| {
                a.revision == *local
                    && b.revision == *remote
                    && grant.negotiable()
                    && submitted.negotiable()
                    && grant.authority.same(&submitted.authority)
                    && self.session.me().endpoint() == *a
                    && self.session.member(*peer).is_some_and(|m| m.endpoint() == *b)
            })
        {
            return false;
        }
        let sent = self.outbox.push(&self.session, policy, &self.grants, &self.series, self.connected && self.control_visible, cmd);
        if sent && let Some(identity) = binding {
            self.game = (identity != (0, 0)).then_some(identity);
        }
        sent
    }
}

struct Shared {
    state: Mutex<State>,
    signals: Signals,
    policy: watch::Receiver<Policy>,
    stop: watch::Receiver<bool>,
    close: watch::Receiver<bool>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn policy(&self) -> Policy {
        *self.policy.borrow()
    }

    fn stopped(&self) -> bool {
        *self.stop.borrow() || *self.close.borrow()
    }

    async fn next(&self) -> Result<Outbound> {
        loop {
            let notified = self.signals.commands.notified();
            {
                let mut state = self.lock();
                if state.refresh {
                    let lease = state.lease(self.policy())?;
                    self.signals.events.notify_one();
                    return Ok(lease);
                }
                let State { outbox, session, grants, window, .. } = &mut *state;
                if let Some(frame) = outbox.pop(session, self.policy(), grants, window)? {
                    return Ok(frame);
                }
            }
            notified.await;
        }
    }
}

pub(crate) struct RoomLink {
    shared: Arc<Shared>,
    task: Option<JoinHandle<()>>,
    visible_own: u64,
    close: watch::Sender<bool>,
}

impl RoomLink {
    pub(crate) fn take_writes(&self) -> (u64, u64) {
        std::mem::take(&mut self.shared.lock().inbox.written)
    }

    /// 本机游戏离开不依赖控制在线。必须先关闭旧接纳和旧重放，再向 Relay 请求解绑。
    pub(crate) fn invalidate_game(&self) {
        self.shared.lock().invalidate_game();
        self.shared.signals.commands.notify_one();
    }

    pub(crate) fn send(&self, cmd: RoomCommand) -> bool {
        if self.shared.stopped() {
            return false;
        }
        let mut state = self.shared.lock();
        if state.session.own != self.visible_own || !state.send(cmd, self.shared.policy()) {
            return false;
        }
        drop(state);
        self.shared.signals.commands.notify_one();
        true
    }

    pub(crate) async fn recv(&mut self) -> Option<RoomEvent> {
        loop {
            let notified = self.shared.signals.events.notified();
            if let Some(event) = self.shared.lock().event(self.shared.policy()) {
                if let RoomEvent::Members { own, .. } = &event {
                    self.visible_own = *own;
                }
                return Some(event);
            }
            let task = self.task.as_mut()?;
            tokio::select! {
                _ = notified => {}
                _ = task => self.task = None,
            }
        }
    }

    pub(crate) async fn shutdown(&mut self) {
        self.close.send_replace(true);
        for grant in self.shared.lock().grants.values() {
            grant.authority.close();
        }
        if let Some(mut task) = self.task.take() {
            if timeout(Duration::from_millis(400), &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl Drop for RoomLink {
    fn drop(&mut self) {
        self.close.send_replace(true);
        for grant in self.shared.lock().grants.values() {
            grant.authority.close();
        }
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn cancelled(flag: &mut watch::Receiver<bool>) {
    let _ = flag.wait_for(|v| *v).await;
}

pub(crate) async fn connect(
    request: &StartRequest,
    policy: watch::Receiver<Policy>,
    mut stop: watch::Receiver<bool>,
) -> std::result::Result<RoomLink, String> {
    let (server, group) = target(request)?;
    let (stream, session) = tokio::select! {
        biased;
        _ = cancelled(&mut stop) => return Err(tr!("已取消连接。", "Connection cancelled.").into()),
        joined = timeout(Duration::from_secs(12), transport::join(server, group)) =>
            joined.unwrap_or(Err(Fault::Network)).map_err(Fault::hint)?,
    };
    let (close, closed) = watch::channel(false);
    let visible_own = session.own;
    let mut state = State::new(session, *policy.borrow());
    state.joined().map_err(Fault::hint)?;
    let shared = Arc::new(Shared {
        state: Mutex::new(state),
        signals: Signals::default(),
        policy,
        stop: stop.clone(),
        close: closed.clone(),
    });
    let room = shared.clone();
    let server = server.clone();
    let task = tokio::spawn(async move {
        if let Err(error) = run(room.clone(), stream, server, group, stop, closed).await {
            let mut state = room.lock();
            state.disconnected();
            for grant in state.grants.values() {
                grant.authority.close();
            }
            state.inbox.fail(error.hint());
            drop(state);
            room.signals.events.notify_one();
        }
    });
    Ok(RoomLink { shared, task: Some(task), visible_own, close })
}

async fn reader(socket: &mut (impl AsyncRead + Unpin), room: &Shared) -> Result<()> {
    loop {
        let input =
            timeout(Duration::from_secs(9), transport::read(socket)).await.map_err(|_| Fault::Network)??;
        let mut state = room.lock();
        state.receive(input, room.policy())?;
        drop(state);
        room.signals.events.notify_one();
        room.signals.commands.notify_one();
    }
}

async fn transmit(room: &Shared, socket: &mut (impl AsyncWrite + Unpin), item: Outbound) -> Result<()> {
    use std::{future::poll_fn, pin::Pin, task::Poll};
    let mut bytes = netburrow_protocol::encode(&item.message).map_err(|_| Fault::Protocol)?;
    let mut offset = 0;
    let mut retired = false;
    // write_all 可能在一次 poll 内连续提交多块；TLS 的最后一次 write 还可能只是
    // 接纳到本机缓冲。每一步（含 flush 重新唤醒）重新持有会话与用户策略的读屏障。
    let write = poll_fn(|cx| {
        loop {
            let mut state = room.lock();
            let policy = room.policy.borrow();
            let stop = room.stop.borrow();
            let close = room.close.borrow();
            let _commit = item.committing();
            if !retired && item.retired(&state)
                && let Message::SessionFrame { sequence, .. } = &item.message
            {
                if offset != 0 {
                    return Poll::Ready(Err(Fault::Network));
                }
                let body = netburrow_protocol::encode(&Message::Data(netburrow_protocol::online::retired_record()))
                    .map_err(|_| Fault::Protocol)?;
                bytes = netburrow_protocol::encode(&Message::SessionFrame { sequence: *sequence, body })
                    .map_err(|_| Fault::Protocol)?;
                retired = true;
            }
            if *stop || *close || !item.live(&state, *policy, offset != 0) {
                if offset != 0 {
                    // 部分提交后绝不能补写下一帧或 Leave；上层丢掉整条流并按原水位恢复。
                    return Poll::Ready(Err(Fault::Network));
                }
                // 策略变化与目标变化分别经 watch / refresh 推进。若只因时钟不可用，
                // 等下一轮心跳重采样，不能在此处反复立即申请。
                return Poll::Ready(Ok(false));
            }
            if offset == bytes.len() {
                std::task::ready!(Pin::new(&mut *socket).poll_flush(cx))?;
                item.written();
                if matches!(item.message, Message::Online(Frame::Lease { smart: true, .. }))
                    && !state.restart.is_empty()
                {
                    // 本机保守截止会早于 Relay。先在同一有序流明确撤掉过期的方向，
                    // 再申请新许可，强制重新起期；否则迟到的旧信令会借连续的站端期号复活。
                    state.restart.clear();
                    state.refresh = true;
                }
                if let Message::SessionFrame { sequence, .. } = &item.message {
                    state.window.mark_written(*sequence);
                }
                if item.metered && !retired {
                    state.inbox.written(bytes.len());
                }
                return Poll::Ready(Ok(true));
            }
            let n = std::task::ready!(Pin::new(&mut *socket).poll_write(cx, &bytes[offset..]))?;
            if n == 0 {
                return Poll::Ready(Err(Fault::Network));
            }
            offset += n;
        }
    });
    if timeout(Duration::from_secs(6), write).await.map_err(|_| Fault::Network)?? && item.metered && !retired {
        room.signals.events.notify_one();
    }
    Ok(())
}

async fn writer(
    socket: &mut (impl AsyncWrite + Unpin),
    room: &Shared,
    mut stop: watch::Receiver<bool>,
    mut close: watch::Receiver<bool>,
) -> Result<()> {
    let mut policy = room.policy.clone();
    let mut beats = interval(Duration::from_secs(1));
    beats.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last_lease = None;
    let replay = room.lock().window.pending();
    for (sequence, body) in replay {
        if *stop.borrow() || *close.borrow() {
            break;
        }
        if sequence <= room.lock().window.snapshot().acknowledged_through {
            continue;
        }
        transmit(room, socket, Outbound::replay(sequence, body)?).await?;
    }
    loop {
        let item = tokio::select! {
            biased;
            _ = cancelled(&mut stop) => break,
            _ = cancelled(&mut close) => break,
            result = policy.changed() => {
                if result.is_err() { break; }
                last_lease = Some(Instant::now());
                let value = *policy.borrow_and_update();
                let lease = room.lock().lease(value)?;
                room.signals.events.notify_one();
                lease
            }
            _ = beats.tick() => {
                if last_lease.is_none_or(|at: Instant| at.elapsed() >= Duration::from_secs(3)) {
                    last_lease = Some(Instant::now());
                    let value = *policy.borrow_and_update();
                    let lease = room.lock().lease(value)?;
                    room.signals.events.notify_one();
                    transmit(room, socket, lease).await?;
                }
                let ping = room.lock().heartbeat()?;
                room.signals.events.notify_one();
                ping
            }
            next = room.next() => next?,
        };
        transmit(room, socket, item).await?;
    }
    let _ = timeout(Duration::from_millis(220), transport::write(socket, &Message::Leave)).await;
    Ok(())
}

async fn attached(
    stream: transport::Stream,
    room: &Shared,
    stop: watch::Receiver<bool>,
    close: watch::Receiver<bool>,
) -> Result<()> {
    let (mut input, mut output) = tokio::io::split(stream);
    let expire = async {
        // 仅恢复应答不等于已恢复双向收发。拿到新连接上的实际 Pong 前，
        // 反复成功握手又断开的连接共用首次故障的剩余时间。
        let deadline = room.lock().recovery_deadline;
        if let Some(until) = deadline {
            tokio::time::sleep_until(until).await;
            if room.lock().recovery_deadline.is_some() {
                return Err(Fault::Expired);
            }
        }
        std::future::pending().await
    };
    // 两个循环独立推进，同一 future 作用域结束才可替换连接。读半帧不会被心跳取消。
    tokio::select! {
        result = expire => result,
        read = reader(&mut input, room) => read,
        write = writer(&mut output, room, stop, close) => write,
    }
}

async fn recover(
    server: &TrustedServer,
    group: Group,
    session: &Session,
    received: u64,
) -> Result<(transport::Stream, Session, Option<u64>)> {
    let mut fresh = false;
    let mut delay_ms = 200u64;
    loop {
        let result = if fresh {
            transport::join(server, group).await.map(|(s, m)| (s, m, None))
        } else {
            transport::resume(server, session, received).await.map(|(s, m, n)| (s, m, Some(n)))
        };
        let delay = match result {
            Err(Fault::Pending) => 1350,
            Err(Fault::Rejoin) if !fresh => {
                // 只有可信入口明确宣布原会话不存在，才能再发 Join；旧身份和记录绝不移交。
                fresh = true;
                continue;
            }
            Err(Fault::Network) => {
                let delay = delay_ms;
                delay_ms = (delay_ms * 2).min(3000);
                delay
            }
            other => return other,
        };
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
}

async fn run(
    room: Arc<Shared>,
    mut stream: transport::Stream,
    server: TrustedServer,
    group: Group,
    mut stop: watch::Receiver<bool>,
    mut close: watch::Receiver<bool>,
) -> Result<()> {
    loop {
        match attached(stream, &room, stop.clone(), close.clone()).await {
            Err(Fault::Network) if !*stop.borrow() && !*close.borrow() => {}
            other => return other,
        }
        let (session, received, deadline) = {
            let mut state = room.lock();
            state.disconnected();
            let deadline = *state.recovery_deadline.get_or_insert_with(|| tokio::time::Instant::now() + RECOVERY_TIMEOUT);
            (state.session.clone(), state.window.received_through(), deadline)
        };
        room.signals.events.notify_one();
        let (socket, restored, through) = tokio::select! {
            biased;
            _ = cancelled(&mut stop) => return Ok(()),
            _ = cancelled(&mut close) => return Ok(()),
            recovered = tokio::time::timeout_at(deadline, recover(&server, group, &session, received)) =>
                recovered.map_err(|_| Fault::Expired)??,
        };
        room.lock().recovered(restored, through)?;
        room.signals.events.notify_one();
        stream = socket;
    }
}
