//! 新版原版入口。只有本循环改变成员、游戏映射和接纳水位。
//! 旧原版、Isaac LAN 仍由各自的入口负责；这里没有匿名或明文回退。
use super::*;
use crate::{
    direct::Engine,
    mesh::{DirectCommand, DirectEvent, Grant, Policy, RoomCommand, RoomEvent, RoomMember},
    pairs::{Acceptance, Action, Pairs, Route},
    text,
};
use game::Game;
use roster::Book;
use std::{collections::BTreeMap, time::Instant as Moment};

mod game;
mod roster;
mod transport;

enum Link {
    Secure(crate::online::RoomLink),
    Local(crate::local_room::RoomLink),
}

impl Link {
    async fn connect(
        request: &StartRequest,
        changes: &request::Changes,
        stop: watch::Receiver<bool>,
    ) -> Result<Self, String> {
        match request.room {
            Room::Trusted { .. } => {
                crate::online::connect(request, changes.policy.clone(), stop).await.map(Self::Secure)
            }
            Room::Local { .. } => crate::local_room::connect(request, stop).await.map(Self::Local),
            Room::Legacy => unreachable!(),
        }
    }

    fn send(&self, command: RoomCommand) -> bool {
        match self {
            Self::Secure(link) => link.send(command),
            Self::Local(link) => link.send(command),
        }
    }

    async fn recv(&mut self) -> Option<RoomEvent> {
        match self {
            Self::Secure(link) => link.recv().await,
            Self::Local(link) => link.recv().await,
        }
    }

    async fn shutdown(&mut self) {
        match self {
            Self::Secure(link) => link.shutdown().await,
            Self::Local(link) => link.shutdown().await,
        }
    }
}

/// 只有在当前成员身份生效后才能提交。已提交的 Bind 归原会话有序重放，
/// 主循环不自行重复投递；显式重新入组时从当前 Hook 重新申请。
struct PendingBind {
    steam_id: u64,
    epoch: u64,
    since: Moment,
    submitted: bool,
}

struct Session {
    link: Link,
    direct: Engine,
    game: Game,
    // 最新期望的绑定只在当前成员快照可见后提交，避免把新 Bind 投给刚退役的成员。
    pending_bind: Option<PendingBind>,
    book: Book,
    pairs: Pairs,
    policy: Policy,
    changes: request::Changes,
    state: Shared,
    local: bool,
    control: bool,
    /// 控制会话续上后等当前快照；旧成员重放不能重新开放出口。
    roster_current: bool,
    sent: u64,
    metrics: TransferMetrics,
    last_admission: Option<Moment>,
    sample_at: Moment,
}

pub(in crate::client) async fn run(
    request: StartRequest,
    directory: PathBuf,
    mut changes: request::Changes,
    mut stop: watch::Receiver<bool>,
    state: Shared,
) {
    let local = matches!(request.room, Room::Local { .. });
    let _history = crate::network_history::Monitor::start(state.clone());
    let result: Result<(), String> = async {
        status(
            &state,
            Phase::Connecting,
            if local {
                text!("正在选定网卡上建立本地房间…", "Opening the local room on the selected adapter…")
            } else {
                text!("正在核对服务器身份并加入在线组…", "Verifying the server and joining the online group…")
            },
        );
        if *stop.borrow() {
            return Ok(());
        }
        let source = GameSource::open(&request.settings, directory, &stop, &state)?;
        if *stop.borrow() { return Ok(()); }
        let game = Game::new(&request.settings, source).await?;
        let link_stop = stop.clone();
        let link = tokio::select! {
            biased;
            _ = stop.changed() => return Ok(()),
            result = Link::connect(&request, &changes, link_stop) => result?,
        };
        let direct = Engine::new(&request, changes.policy.clone(), stop.clone());
        if !local {
            // 可信握手已同时确认恢复凭据和本次连接代次，本地介绍协议不宣称中继能力。
            change(&state, |s| {
                s.relay_recovery_negotiated = true;
                s.fast_resume_negotiated = true;
            });
        }
        let policy = *changes.policy.borrow_and_update();
        let mut session = Session {
            link,
            direct,
            game,
            pending_bind: None,
            book: Book::default(),
            pairs: Pairs::default(),
            changes,
            policy,
            state: state.clone(),
            local,
            control: true,
            roster_current: false,
            sent: 0,
            metrics: TransferMetrics::default(),
            last_admission: None,
            sample_at: Moment::now(),
        };
        let outcome = session.connected(&request.settings, &mut stop).await;
        // 先关直连出口；任务只持有本次监听和队列，不得被下一次启动复用。
        session.revoke_all();
        session.pairs.clear();
        session.sample();
        tokio::join!(session.direct.shutdown(), session.link.shutdown(), session.game.shutdown());
        // 收尾前后都取一次：先保留 IPC 最终状态，再计入关停时已交给系统的尾包。
        session.sample();
        outcome
    }
    .await;
    let stopped = *stop.borrow();
    let failed = result.is_err() && !stopped;
    change(&state, |s| {
        let now = Moment::now();
        s.recovery.finish(now, if failed { RecoveryEnd::Failed } else { RecoveryEnd::Cancelled });
        s.end_incident_game(now);
        s.clear_game();
        s.clear_relay();
    });
    if let Err(detail) = result
        && !stopped
    {
        status(&state, Phase::Failed, detail);
    } else {
        let detail = if steam_hooked_game_running() {
            text!("已离开房间。请重开已接入的游戏。", "Left room. Restart the attached game.")
        } else {
            text!("已离开房间。", "Left room.")
        };
        status(&state, Phase::Stopped, detail);
    }
}

impl Session {
    async fn connected(&mut self, settings: &Settings, stop: &mut watch::Receiver<bool>) -> Result<(), String> {
        let mut flight = interval(Duration::from_millis(8));
        let mut observe = interval(Duration::from_millis(200));
        let mut report = interval(Duration::from_secs(3));
        for timer in [&mut flight, &mut observe, &mut report] {
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        }
        // 读写者和重连者均在后台。等中继时继续处理独立的直连和本机 IPC。
        while !*stop.borrow() {
            self.enforce_policy();
            tokio::select! {
                _ = stop.changed() => break,
                result = self.changes.policy.changed() => {
                    if result.is_err() { break; }
                    self.enforce_policy();
                }
                command = self.changes.renew.recv(), if self.local => {
                    if command.is_none() { break; }
                    if !self.link.send(RoomCommand::RenewInvite) {
                        self.notice(text!("邀请更新未提交，请检查本地入口。", "Could not renew the invitation. Check the local listener.").into());
                    }
                }
                value = self.link.recv() => {
                    let event = value.ok_or_else(|| text!("房间连接已结束，请重新加入。", "Room connection ended. Rejoin the room.").to_owned())?;
                    self.room_event(event)?;
                }
                value = self.direct.recv() => {
                    let event = value.ok_or_else(|| text!("直连工作线程已退出，请重新加入。", "Direct worker exited. Rejoin the room.").to_owned())?;
                    self.direct_event(event)?;
                }
                event = self.game.next() => self.game_event(event).await?,
                _ = flight.tick() => {
                    self.expire_grants();
                    self.pairs.tick();
                }
                _ = observe.tick() => {
                    if *stop.borrow() { break; }
                    self.game_tick().await?;
                    self.commit_binding()?;
                    self.publish_ready()?;
                    self.sample();
                }
                _ = report.tick(), if self.control && self.roster_current => self.report(settings.display_name.trim()),
            }
            if *stop.borrow() {
                break;
            }
            self.enforce_policy();
            self.flush_pairs();
        }
        Ok(())
    }

    fn notice(&self, detail: String) {
        change(&self.state, |s| s.room_notice = Some(detail));
    }

    fn report(&self, name: &str) {
        let report = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let phase = if s.ipc_recovering && s.phase == Phase::Ready { Phase::Attaching } else { s.phase };
            MemberStatus {
                name: name.to_owned(),
                phase: phase_code(phase),
                ping_ms: s.ping_ms.map(|ms| ms.min(u32::MAX as u64 - 1) as u32),
                transport: 0,
                sent: self.sent,
                received: s.received,
            }
        };
        // 状态是覆盖式快照，排队失败不重放旧值。
        let _ = self.link.send(RoomCommand::Status(report));
    }

    fn sample(&mut self) {
        let now = Moment::now();
        let mut metrics = std::mem::take(&mut self.metrics);
        let (packets, bytes) = self.direct.take_writes();
        metrics.written_pair(true, packets, bytes);
        if let Link::Secure(room) = &self.link {
            let (packets, bytes) = room.take_writes();
            metrics.written_pair(false, packets, bytes);
        }
        metrics.tick(self.sample_at, now);
        self.sample_at = now;
        metrics.observed_at = Some(now);
        metrics.last_incoming_at = self.last_admission;
        metrics.pair_unknown = self.pairs.take_unknown();
        if let Some(h) = &self.game.hook {
            metrics.ipc_observed = true;
            metrics.ipc_in = h.input.take_sample();
            metrics.ipc_out = h.writer.take_sample();
        }
        let mut pairs = self.pairs.snapshot();
        pairs.retain_mut(|pair| {
            let Some(member) = self.book.members.get(&pair.member) else {
                return false;
            };
            pair.member = member.slot;
            true
        });
        let (peers, routes) = self.views();
        change(&self.state, |s| {
            if let Some(h) = &self.game.hook {
                s.received = h.received_base + h.writer.count();
                s.ipc_recovering = h.recovering_since.is_some();
                s.ipc_slow = s.ipc_recovering || h.input.age() >= IPC_WARNING || h.writer.slow();
                s.peer_faults = h.failed.len() as u64;
            }
            s.sent = self.sent;
            if let Some(at) = self.last_admission {
                s.recovery.game_packet(at);
            }
            s.metrics.merge(metrics);
            // 与界面并发收紧时，不用旧批次的取样覆盖其即时结果。
            if self.policy.revision == s.policy_revision {
                s.pairs = pairs;
                s.routes = routes;
                s.peers = peers;
            }
        });
    }
}
