//! 房间事实、可收发的游戏关系、Hook 看见的匿名成员是三份不同视图。
//! 旧 IPC 和旧端都不知道“重入”：给每个关系投影一次不复用的远端代次。
use super::*;

#[derive(Default)]
pub(super) struct Book {
    pub own: Option<Peer>,
    own_slot: u64,
    pub members: BTreeMap<u64, Member>,
    /// 已按序提交的 IPC 成员屏障。旧数据即使在重放窗口也只在旧屏障之前出现。
    pub shown: Vec<Peer>,
    reports: BTreeMap<u64, (u64, MemberStatus, Moment)>,
    next_slot: u64,
    next_epoch: u64,
}

pub(super) struct Member {
    pub record: RoomMember,
    pub slot: u64,
    pub relay_generation: u64,
    pub grant: Option<Grant>,
    pub direct: Option<(u64, RouteKind)>,
    pub last_generation: u64,
    pub note: String,
    pub game: Option<Binding>,
}

pub(super) struct Binding {
    pub projected: Peer,
    pub published: bool,
    pub failed: bool,
    ready_sent: Option<Moment>,
    ready_received: bool,
}

impl Member {
    pub fn valid_grant(&self, policy: Policy) -> Option<&Grant> {
        self.grant.as_ref().filter(|g| {
            !self.record.compatible
                && policy.smart
                && g.local == policy.revision
                && self.record.smart
                && g.live()
        })
    }

    pub fn current_direct(&self, policy: Policy) -> Option<u64> {
        self.valid_grant(policy)?;
        self.direct.map(|path| path.0)
    }

    pub fn matches(&self, policy: Policy, local: u64, remote: u64) -> bool {
        self.valid_grant(policy).is_some_and(|g| g.authority.open() && g.local == local && g.remote == remote)
    }
}

impl Book {
    pub fn statuses(&mut self, reports: Vec<PeerStatus>) {
        let now = Moment::now();
        self.reports.clear();
        for r in reports {
            if let Some(at) = now.checked_sub(Duration::from_millis(r.age_ms as u64)) {
                self.reports.insert(r.client_id, (r.game_epoch, r.status, at));
            }
        }
    }

    pub fn own_id(&self) -> u64 {
        self.own.as_ref().map_or(0, |p| p.client_id)
    }

    pub fn from_hook(&self, steam: u64, epoch: u64) -> Option<u64> {
        self.members.iter().find_map(|(&id, m)| {
            let b = m.game.as_ref()?;
            (b.published && b.projected.steam_id == steam && b.projected.epoch == epoch).then_some(id)
        })
    }

    fn info(&self, real: &Peer, slot: u64, epoch: u64, ready: bool) -> PeerInfo {
        let status = self.reports.get(&real.client_id).filter(|r| r.0 == real.epoch);
        PeerInfo {
            client_id: slot,
            is_self: self.own_id() == real.client_id,
            game_epoch: epoch,
            steam_id: if epoch != 0 { real.steam_id } else { 0 },
            ready,
            status: status.map(|r| r.1.clone()),
            status_updated: status.map(|r| r.2),
        }
    }

    fn slot(&mut self) -> u64 {
        self.next_slot += 1;
        self.next_slot
    }
}

impl Session {
    pub(super) fn members(&mut self, own: u64, peers: Vec<RoomMember>) -> Result<(), String> {
        let invalid = || {
            text!("房间成员身份不一致。请退出后重新加入。", "Inconsistent room membership. Leave and rejoin.")
                .to_owned()
        };
        let mut known = HashSet::new();
        if own == 0 || peers.iter().any(|p| p.peer.client_id == 0 || !known.insert(p.peer.client_id)) {
            return Err(invalid());
        }
        let me = peers.iter().find(|m| m.peer.client_id == own).ok_or_else(invalid)?.peer.clone();
        let first = self.book.own.is_none();
        if !first && self.book.own_id() != own {
            return Err(invalid());
        }
        if self.book.own.as_ref() != Some(&me) {
            self.forget_game();
            if first {
                self.book.own_slot = self.book.slot();
            }
            self.book.own = Some(me.clone());
        }
        let gone: Vec<_> = self.book.members.keys().copied().filter(|id| !known.contains(id)).collect();
        for id in gone {
            self.revoke(id);
            self.book.members.remove(&id);
            self.pairs.remove(id);
            self.book.reports.remove(&id);
        }
        for record in peers {
            let id = record.peer.client_id;
            if id == own {
                continue;
            }
            // 对方的快速交接可能没有经过 offline 快照。只换这一对的路径证据，
            // 保留同一成员和游戏绑定的接纳水位，不牵连其他成员。
            if self.book.members.get(&id).is_some_and(|m| m.record.connection != record.connection) {
                self.revoke(id);
                self.book.members.get_mut(&id).unwrap().relay_generation += 1;
            }
            if let Some(m) = self.book.members.get_mut(&id) {
                if m.record.compatible != record.compatible {
                    return Err(invalid());
                }
                if m.record.online != record.online {
                    self.direct.send(DirectCommand::PeerOffline { peer: id, offline: !record.online });
                }
                if m.record.peer != record.peer {
                    m.game = None;
                    self.pairs.remove(id);
                    self.book.reports.remove(&id);
                }
                m.record = record;
                if !m.record.smart && m.grant.is_some() {
                    self.revoke(id);
                }
            } else {
                let slot = self.book.slot();
                self.book.members.insert(
                    id,
                    Member {
                        record,
                        slot,
                        relay_generation: 1,
                        grant: None,
                        direct: None,
                        note: String::new(),
                        game: None,
                        last_generation: 0,
                    },
                );
            }
        }
        self.roster_current = true;
        if self
            .pending_bind
            .as_ref()
            .is_some_and(|b| b.submitted && (b.steam_id, b.epoch) == (me.steam_id, me.epoch))
        {
            self.pending_bind = None;
        }
        self.commit_binding()?;
        if first && self.game.hook.is_none() && self.game.pending.is_none() {
            self.game.waiting(&self.state);
        }
        if let Some(h) = &mut self.game.hook {
            h.bound = h.ready && me.steam_id == h.steam_id && me.epoch == h.epoch;
        }
        self.publish_ready()?;
        self.sample();
        Ok(())
    }

    pub(super) fn forget_game(&mut self) {
        self.pairs.clear();
        for m in self.book.members.values_mut() {
            m.game = None;
        }
        if let Some(h) = &mut self.game.hook {
            h.bound = false;
        }
    }

    pub(super) fn rejoined(&mut self) -> Result<(), String> {
        self.forget_game();
        self.book.members.clear();
        self.book.own = None;
        self.book.reports.clear();
        self.pending_bind = None;
        self.replace_shown(Vec::new())?;
        if let Some(h) = self.game.hook.as_mut() {
            // 既有游戏已收到过 IpcReady，不把它当新进程，尤其不重启 35 秒时限。
            h.failed.clear();
            if h.ready {
                let (steam, epoch) = (h.steam_id, h.epoch);
                self.bind_game(steam, epoch)?;
            }
        }
        Ok(())
    }

    pub(super) fn peer_ready(&mut self, from: Peer, to: Peer) -> Result<(), String> {
        if self.book.own.as_ref() != Some(&to) || !self.roster_current {
            return Ok(());
        }
        let Some(m) = self.book.members.get_mut(&from.client_id) else {
            return Ok(());
        };
        if !m.record.compatible
            && m.record.peer == from
            && m.record.online
            && let Some(b) = &mut m.game
            && !b.ready_received
        {
            b.ready_received = true;
            b.ready_sent = None;
            self.publish_ready()?;
        }
        Ok(())
    }

    /// 必须先安装接收关系。Ready 不依赖另一个 Ready；交错到达或丢失可幂等补发。
    pub(super) fn publish_ready(&mut self) -> Result<(), String> {
        let Some(h) = &self.game.hook else {
            return Ok(());
        };
        let ipc_live = h.recovering_since.is_none();
        let Some(own) = self
            .book
            .own
            .clone()
            .filter(|p| h.ready && h.bound && h.steam_id == p.steam_id && h.epoch == p.epoch)
        else {
            return self.replace_shown(Vec::new());
        };
        let now = Moment::now();
        let mut shown = vec![Peer { client_id: self.book.own_slot, ..own.clone() }];
        let mut established = HashSet::from([own.steam_id]);
        let mut duplicates = HashSet::new();
        let mut seen = HashSet::new();
        for m in self.book.members.values() {
            let steam = m.record.peer.steam_id;
            if steam == 0 {
                continue;
            }
            if m.game.is_some() {
                established.insert(steam);
            }
            if !seen.insert(steam) {
                duplicates.insert(steam);
            }
        }
        for (&id, m) in &mut self.book.members {
            let peer = &m.record.peer;
            if peer.steam_id == 0 || peer.epoch == 0 {
                continue;
            }
            let direct = m.current_direct(self.policy);
            let relay = (!self.local && self.control && self.roster_current && m.record.online)
                .then_some(m.relay_generation);
            if m.game.is_none() {
                // 当前快照中的旧成员可能在本机恢复前刚断线。其已证实的非零绑定
                // 仍可接收早先排进原会话的可靠首包，不把暂离显示为在线。
                if (!m.record.online && !m.record.compatible) || !self.control || !self.roster_current {
                    continue;
                }
                if duplicates.contains(&peer.steam_id) || established.contains(&peer.steam_id) {
                    m.note = text!(
                        "Steam 身份冲突，已暂停这条关系。",
                        "Steam identity conflict. This pair is paused."
                    )
                    .into();
                    continue;
                }
                if !m.record.compatible && !self.pairs.bind(own.clone(), peer.clone()) {
                    m.note =
                        text!("本机已达三条新版玩家关系上限。", "Limit of three modern peers reached.").into();
                    continue;
                }
                self.book.next_epoch = self
                    .book
                    .next_epoch
                    .checked_add(1)
                    .ok_or_else(|| text!("请重新启用联机。", "Restart the connection.").to_owned())?;
                m.game = Some(Binding {
                    projected: Peer { client_id: m.slot, steam_id: peer.steam_id, epoch: self.book.next_epoch },
                    ready_received: false,
                    ready_sent: None,
                    published: false,
                    failed: false,
                });
            }
            let binding = m.game.as_mut().expect("installed above");
            if m.record.compatible {
                // 已有服务器成员屏障，且只有本机 IpcReady 后才向服务器 Bind。
                binding.published |= m.record.online;
            } else {
                self.pairs.paths(id, relay, direct);
                let usable = relay.is_some() || direct.is_some();
                if usable
                    && ipc_live
                    && self.control
                    && self.roster_current
                    && m.record.online
                    && !binding.failed
                {
                    let period =
                        if binding.published { Duration::from_secs(4) } else { Duration::from_millis(400) };
                    if binding.ready_sent.is_none_or(|at| now.saturating_duration_since(at) >= period)
                        && self.link.send(RoomCommand::Ready { from: own.clone(), to: peer.clone() })
                    {
                        binding.ready_sent = Some(now);
                    }
                    binding.published |= binding.ready_received && binding.ready_sent.is_some();
                }
            }
            // 暂时断路不换身份，不能让 Hook 清掉已入队、尚未读取的可靠包。
            if binding.published {
                shown.push(binding.projected.clone());
            }
        }
        self.replace_shown(shown)?;
        if let Some(h) = &mut self.game.hook
            && !h.acknowledged
        {
            if !matches!(h.writer.send(Message::IpcReady), Ok(netburrow_protocol::local::Admission::Queued)) {
                return Err(ipc_barrier_error());
            }
            h.acknowledged = true;
            status(
                &self.state,
                Phase::Ready,
                text!(
                    "本机游戏已接入。等对应好友就绪后，在 Steam 原版大厅邀请。",
                    "Game attached. When your peer is ready, invite them in the Steam lobby."
                ),
            );
        }
        Ok(())
    }

    fn replace_shown(&mut self, shown: Vec<Peer>) -> Result<(), String> {
        if self.book.shown == shown {
            return Ok(());
        }
        if let Some(h) = &mut self.game.hook {
            // 不等旧包占满 IPC 才在出口拒绝。窗口中已编号的旧记录由成员屏障隔开。
            h.input.retain_bindings(&shown);
            h.writer.queue.retain_bindings(&shown);
            if !matches!(
                h.writer.send(Message::Members(shown.clone())),
                Ok(netburrow_protocol::local::Admission::Queued)
            ) {
                return Err(ipc_barrier_error());
            }
            h.failed.retain(|&(steam, epoch)| shown.iter().any(|p| p.steam_id == steam && p.epoch == epoch));
        }
        self.book.shown = shown;
        Ok(())
    }

    pub(super) fn views(&self) -> (Vec<PeerInfo>, Vec<MemberRoute>) {
        let mut peers = Vec::new();
        let mut routes = Vec::new();
        if let Some(me) = &self.book.own {
            let ready = self.game.hook.as_ref().is_some_and(|h| h.bound && h.acknowledged);
            peers.push(self.book.info(me, self.book.own_slot, if ready { me.epoch } else { 0 }, ready));
        }
        for m in self.book.members.values() {
            let relay = !self.local && self.control && self.roster_current && m.record.online;
            let allowed = m.valid_grant(self.policy).is_some();
            let direct = m.current_direct(self.policy).is_some();
            let ready = (relay || direct) && m.game.as_ref().is_some_and(|b| b.published && !b.failed);
            let epoch = m.game.as_ref().map_or(0, |b| b.projected.epoch);
            peers.push(self.book.info(&m.record.peer, m.slot, epoch, ready));
            let kind = if m.record.compatible {
                RouteKind::Compatible
            } else if direct {
                m.direct.map_or(RouteKind::Direct, |v| v.1)
            } else if allowed && self.control && m.record.online {
                RouteKind::Checking
            } else if relay {
                RouteKind::Relay
            } else {
                RouteKind::Missing
            };
            let note = if m.game.as_ref().is_some_and(|b| b.failed) {
                text!(
                    "该玩家的可靠投递已停止，未确认数据的结果未知。",
                    "Reliable delivery to this peer stopped. Unconfirmed packets have unknown outcomes."
                )
                .to_owned()
            } else if !m.note.is_empty() {
                m.note.clone()
            } else if self.local && !m.record.online {
                text!(
                    "尚未与此成员互证，请核对双方选择的网卡和本地路由。",
                    "Not mutually verified. Check both adapters and local routes."
                )
                .into()
            } else if !relay && !direct && !self.local {
                text!("中继与直连均不可用，正在等待恢复。", "No relay or direct path. Waiting for recovery.")
                    .into()
            } else if !self.local && !m.record.compatible && !self.policy.smart {
                text!("本机仅用中继", "Relay only on this device").into()
            } else if !self.local && !m.record.compatible && !m.record.smart {
                text!("对方未允许直连", "Peer has not allowed direct connections").into()
            } else if m.record.peer.steam_id == 0 {
                text!("等待对方接入游戏", "Waiting for the peer's game").into()
            } else {
                String::new()
            };
            routes.push(MemberRoute { client_id: m.slot, kind, ready, allowed, note });
        }
        peers.sort_by_key(|p| p.client_id);
        routes.sort_by_key(|r| r.client_id);
        (peers, routes)
    }
}

fn ipc_barrier_error() -> String {
    text!(
        "无法按序更新游戏成员。已停止接入，请重开游戏。",
        "Cannot update game members in order. Connection stopped; restart the game."
    )
    .into()
}
