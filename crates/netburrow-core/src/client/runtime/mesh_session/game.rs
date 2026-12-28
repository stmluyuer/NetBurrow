//! 复用原版进程监视、接入组件、回环身份及原 IPC 重放窗口。
//! 接入超时从实际启动 helper 计，不是每次向新组确认绑定时重新使用。
use super::*;

pub(super) enum Event {
    Socket(io::Result<(TcpStream, std::net::SocketAddr)>),
    Attached(Result<io::Result<Hook>, tokio::task::JoinError>),
    Resumed(u64, Result<io::Result<TcpStream>, tokio::task::JoinError>),
    Input(Option<io::Result<Message>>),
}

pub(super) struct Game {
    source: GameSource,
    listener: TcpListener,
    port: u16,
    seen: HashSet<(u32, u64)>,
    discovery: Option<Task<io::Result<Vec<GameProcess>>>>,
    next_discovery: Instant,
    candidate: Option<Task<io::Result<Hook>>>,
    resume: Option<(u64, Task<io::Result<TcpStream>>)>,
    pub pending: Option<Launch>,
    pub hook: Option<Hook>,
}

impl Game {
    pub(super) async fn new(settings: &Settings, source: GameSource) -> Result<Self, String> {
        let seen = game_baseline(settings, &source)?;
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|_| ipc_unavailable())?;
        let port = listener.local_addr().map_err(|_| ipc_unavailable())?.port();
        Ok(Self {
            source,
            listener,
            port,
            seen,
            discovery: None,
            next_discovery: Instant::now(),
            candidate: None,
            resume: None,
            pending: None,
            hook: None,
        })
    }

    pub(super) fn waiting(&self, state: &Shared) {
        if self.seen.is_empty() {
            status(
                state,
                Phase::WaitingForGame,
                text!("已在工具房间，请从 Steam 启动游戏。", "In the tool room. Start the game from Steam."),
            );
        } else {
            status(
                state,
                Phase::RestartRequired,
                text!(
                    "游戏已在运行，请退出后从 Steam 重开。",
                    "Game already running. Exit and restart it from Steam."
                ),
            );
        }
    }

    pub(super) async fn next(&mut self) -> Event {
        tokio::select! {
            value = self.listener.accept() => Event::Socket(value),
            result = async {
                match &mut self.candidate {
                    Some(job) => job.await,
                    None => std::future::pending().await,
                }
            } => Event::Attached(result),
            (key, result) = async {
                match &mut self.resume {
                    Some((key, job)) => (*key, job.await),
                    None => std::future::pending().await,
                }
            } => Event::Resumed(key, result),
            message = async {
                match self.hook.as_ref() {
                    Some(h) if h.recovering_since.is_none() => h.input.recv().await,
                    _ => std::future::pending().await,
                }
            } => Event::Input(message),
        }
    }

    fn socket(&mut self, socket: TcpStream) {
        if self.candidate.is_some() || self.resume.is_some() {
            return;
        }
        if let Some(h) = self.hook.as_ref() {
            if h.recovering_since.is_some() {
                self.resume = Some((
                    h.epoch,
                    tokio::spawn(Hook::resume_candidate(
                        socket,
                        h.pid,
                        h.nonce,
                        h.steam_id,
                        h.epoch,
                        h.writer.session.clone(),
                    )),
                ));
            }
        } else if let Some(p) = self.pending.as_ref() {
            self.candidate = Some(tokio::spawn(Hook::accept(
                socket,
                p.game.pid,
                p.nonce,
                p.epoch,
                Budget::default(),
                Budget::default(),
            )));
        }
    }

    fn close(&mut self) {
        if let Some(task) = self.candidate.take() {
            task.abort();
        }
        if let Some((_, task)) = self.resume.take() {
            task.abort();
        }
        self.pending = None;
        self.hook = None;
    }

    pub(super) async fn shutdown(&mut self) {
        if let Some(task) = self.discovery.take() {
            task.abort();
        }
        if let Some(h) = self.hook.as_ref()
            && h.recovering_since.is_none()
        {
            let _ = h.writer.send(Message::Stop);
            let _ = h.writer.drain().await;
        }
        self.close();
    }

    async fn discover(&mut self, state: &Shared) {
        if self.discovery.as_ref().is_some_and(Task::is_finished) {
            match self.discovery.take().unwrap().await {
                Ok(Ok(games)) => {
                    self.seen.retain(|key| games.iter().any(|p| (p.pid, p.created) == *key));
                    if games.len() > 1 {
                        status(
                            state,
                            Phase::RestartRequired,
                            text!(
                                "检测到多个游戏进程，请仅保留一个并重开。",
                                "Multiple games found. Keep one instance and restart it."
                            ),
                        );
                    } else if let Some(game) = games.into_iter().next() {
                        if self.seen.insert((game.pid, game.created)) {
                            match launch(game, &self.source, self.port) {
                                Ok(p) => {
                                    self.pending = Some(p);
                                    status(
                                        state,
                                        Phase::Attaching,
                                        text!("已检测到游戏，正在接入…", "Game detected. Connecting…"),
                                    );
                                }
                                Err(_) => status(
                                    state,
                                    Phase::RestartRequired,
                                    text!(
                                        "无法启动接入组件，请检查文件权限并重开游戏。",
                                        "Cannot start the helper. Check permissions and restart the game."
                                    ),
                                ),
                            }
                        }
                    } else {
                        self.waiting(state);
                    }
                }
                _ => log("WARN", "process discovery", "process list temporarily unavailable"),
            }
        }
        if self.pending.is_none() && self.discovery.is_none() && Instant::now() >= self.next_discovery {
            let source = self.source.clone();
            self.discovery = Some(tokio::task::spawn_blocking(move || source.find()));
            self.next_discovery = Instant::now() + Duration::from_secs(1);
        }
    }
}

fn ipc_unavailable() -> String {
    text!(
        "本机游戏通信不可用，请重新启用联机。",
        "Local game communication unavailable. Restart the connection."
    )
    .into()
}

impl Session {
    pub(super) fn bind_game(&mut self, steam_id: u64, epoch: u64) -> Result<(), String> {
        self.pending_bind = Some(PendingBind { steam_id, epoch, since: Moment::now(), submitted: false });
        self.commit_binding()
    }

    pub(super) fn commit_binding(&mut self) -> Result<(), String> {
        if !self.control || !self.roster_current {
            return Ok(());
        }
        if let Some(bind) = &mut self.pending_bind {
            if !bind.submitted {
                bind.submitted =
                    self.link.send(RoomCommand::Bind { steam_id: bind.steam_id, epoch: bind.epoch });
            }
            if bind.since.elapsed() > Duration::from_secs(12) {
                return Err(text!(
                    "未能确认游戏身份更新，已停止旧关系。请重新加入。",
                    "Game binding was not confirmed. Old relationships stopped. Rejoin the room."
                )
                .into());
            }
        }
        Ok(())
    }

    fn detach(&mut self, phase: Phase, reason: &'static str) -> Result<(), String> {
        // 控制线中断时 Bind 要等待恢复。先同步撤销旧兼容上行，不能等到恢复重放之后。
        if let Link::Secure(room) = &self.link {
            room.invalidate_game();
        }
        self.forget_game();
        self.sample();
        if let Some(h) = &self.game.hook {
            let _ = h.writer.send(Message::Stop);
            if h.ready {
                self.bind_game(0, 0)?;
            }
        }
        self.game.close();
        self.book.shown.clear();
        self.last_admission = None;
        change(&self.state, |s| {
            s.end_incident_game(Moment::now());
            s.clear_game();
            s.pairs.clear();
            for p in &mut s.peers {
                p.ready = false;
            }
        });
        status(&self.state, phase, reason);
        Ok(())
    }

    pub(super) async fn game_event(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event::Socket(value) => {
                let (socket, address) = value.map_err(|_| ipc_unavailable())?;
                if address.ip().is_loopback() {
                    self.game.socket(socket);
                }
            }
            Event::Attached(result) => {
                self.game.candidate = None;
                match result {
                    Ok(Ok(mut h))
                        if self.game.pending.as_ref().is_some_and(|p| {
                            p.epoch == h.epoch && *p.monitor.borrow() != ProcessState::Exited
                        }) =>
                    {
                        change(&self.state, |s| {
                            s.clear_game();
                            h.received_base = s.received;
                        });
                        h.input.set_local_epoch(h.epoch);
                        h.writer.queue.set_local_epoch(h.epoch);
                        self.game.hook = Some(h);
                    }
                    Ok(Err(e)) if e.kind() == io::ErrorKind::Unsupported => {
                        self.detach(
                            Phase::RestartRequired,
                            text!(
                                "游戏组件版本不匹配，请完整解压同版程序后重开游戏。",
                                "Component mismatch. Extract a complete matching package and restart the game."
                            ),
                        )?;
                    }
                    _ => log("WARN", "ipc", "invalid or stale game handshake"),
                }
            }
            Event::Resumed(key, result) => {
                self.game.resume = None;
                if let Ok(Ok(socket)) = result
                    && let Some(h) = self.game.hook.as_mut().filter(|h| {
                        h.epoch == key
                            && h.recovering_since.is_some_and(|t| t.elapsed() < Duration::from_secs(3))
                    })
                {
                    h.finish_resume(socket);
                    change(&self.state, |s| {
                        s.clear_hook_health();
                        s.ipc_recovering = false;
                        s.ipc_recoveries += 1;
                    });
                    self.publish_ready()?;
                }
            }
            Event::Input(message) => match message {
                Some(Ok(Message::IpcReady)) => {
                    if let Some(h) = &mut self.game.hook
                        && !h.ready
                    {
                        h.ready = true;
                        let (steam, epoch) = (h.steam_id, h.epoch);
                        self.bind_game(steam, epoch)?;
                    }
                }
                Some(Ok(Message::Data(packet))) => self.outgoing(packet),
                Some(Ok(Message::IpcHealth(mut health))) => {
                    health.peers.retain(|p| self.book.from_hook(p.peer, p.epoch).is_some());
                    let now = Moment::now();
                    change(&self.state, |s| {
                        if let Some(previous_at) = s.hook_health_at
                            && s.hook_health.as_ref().is_some_and(|prev| health.consumed > prev.consumed)
                        {
                            s.recovery.game_consumed(previous_at, now);
                        }
                        s.hook_health = Some(health);
                        s.hook_health_at = Some(now);
                    });
                }
                Some(Ok(Message::IpcPeerFault { peer, epoch })) => {
                    if let Some(id) = self.book.from_hook(peer, epoch) {
                        self.isolate(id);
                    }
                }
                Some(Ok(Message::Ping(n))) => {
                    if let Some(h) = &mut self.game.hook {
                        h.send(&Message::Pong(n)).await.map_err(|_| ipc_unavailable())?;
                    }
                }
                Some(Ok(Message::Diagnostic(_))) => log("INFO", "hook", "component diagnostic received"),
                None | Some(Err(_)) if !matches!(&message, Some(Err(e)) if !recoverable(e)) => {
                    if let Some(h) = &mut self.game.hook {
                        h.interrupt(&self.state).await;
                    }
                }
                _ => self.detach(
                    Phase::RestartRequired,
                    text!("游戏接入已停止，请重开游戏。", "Game connection stopped. Restart the game."),
                )?,
            },
        }
        Ok(())
    }

    pub(super) async fn game_tick(&mut self) -> Result<(), String> {
        self.game.source.check().map_err(str::to_owned)?;
        if self.game.pending.is_none() {
            // 仅在已进入工具房间后发现游戏；本地房不等待任何在线状态扩展。
            if self.control && self.roster_current {
                self.game.discover(&self.state).await;
            }
            return Ok(());
        }
        let p = self.game.pending.as_mut().unwrap();
        #[cfg(target_os = "macos")]
        if let Some(error) = p.process_monitor.helper_error() {
            return self.detach(Phase::RestartRequired, error);
        }
        let process = *p.monitor.borrow();
        change(&self.state, |s| s.process_unknown = matches!(process, ProcessState::Unknown(_)));
        if process == ProcessState::Exited {
            return self.detach(
                Phase::WaitingForGame,
                text!("游戏已退出，请从 Steam 重开。", "Game exited. Restart it from Steam."),
            );
        }
        #[cfg(windows)]
        if let Some(child) = &mut p.helper {
            match child.try_wait() {
                Ok(None) => {}
                Ok(Some(exit)) if exit.success() => p.helper = None,
                _ => {
                    return self.detach(
                        Phase::RestartRequired,
                        text!(
                            "游戏接入组件加载失败。请确认文件完整，再从 Steam 重开。",
                            "Cannot load the game component. Check the package and restart from Steam."
                        ),
                    );
                }
            }
        }
        if p.since.elapsed() > Duration::from_secs(35) && !self.game.hook.as_ref().is_some_and(|h| h.ready) {
            return self.detach(
                Phase::RestartRequired,
                text!(
                    "本机游戏接入超时。请确认使用受支持的忏悔+，再重开游戏。",
                    "Game attachment timed out. Check the Repentance+ version and restart the game."
                ),
            );
        }
        if let Some(h) = &mut self.game.hook {
            if let Some(since) = h.recovering_since {
                if since.elapsed() >= Duration::from_secs(3) {
                    return self.detach(
                        Phase::RestartRequired,
                        text!(
                            "本机通信恢复超时，请重开游戏。",
                            "Local game recovery timed out. Restart the game."
                        ),
                    );
                }
            } else {
                let error = h.writer.check().err().or_else(|| {
                    (h.input.age() >= IPC_TIMEOUT).then(|| io::Error::from(io::ErrorKind::TimedOut))
                });
                if let Some(error) = error {
                    if !recoverable(&error) {
                        return self.detach(
                            Phase::RestartRequired,
                            text!(
                                "游戏通信无法恢复，请重开游戏。",
                                "Cannot restore local game communication. Restart the game."
                            ),
                        );
                    }
                    h.interrupt(&self.state).await;
                }
            }
        }
        while let Some((peer, epoch)) = self.game.hook.as_ref().and_then(|h| h.writer.queue.fault()) {
            if let Some(id) = self.book.from_hook(peer, epoch) {
                self.isolate(id);
            }
        }
        Ok(())
    }
}
