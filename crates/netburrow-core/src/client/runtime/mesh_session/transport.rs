//! 已认证事件到逐对层的最后一道边界。断线和许可收紧只改变允许的路径；
//! 改变成员/游戏关系才会销毁交付记录。
use super::*;
use netburrow_protocol::is_reliable;

impl Session {
    pub(super) fn enforce_policy(&mut self) {
        let current = *self.changes.policy.borrow_and_update();
        if current != self.policy {
            self.policy = current;
            self.revoke_all();
            self.sample();
        }
    }

    pub(super) fn revoke_all(&mut self) {
        let ids = self.book.members.keys().copied().collect::<Vec<_>>();
        for id in ids {
            self.revoke(id);
        }
    }

    pub(super) fn revoke(&mut self, id: u64) {
        let own = self.book.own_id();
        if let Some(m) = self.book.members.get_mut(&id) {
            if m.grant.take().is_some() || m.direct.is_some() {
                m.direct = None;
                m.note.clear();
                self.direct.send(DirectCommand::Grant { own, peer: id, grant: None });
            }
            self.sync_paths(id);
        }
    }

    pub(super) fn expire_grants(&mut self) {
        let expired = self
            .book
            .members
            .iter()
            .filter_map(|(&id, m)| (m.grant.is_some() && m.valid_grant(self.policy).is_none()).then_some(id))
            .collect::<Vec<_>>();
        for id in expired {
            self.revoke(id);
        }
    }

    fn grant(&mut self, peer: u64, grant: Grant) {
        let Some(member) = self.book.members.get(&peer) else {
            return;
        };
        if !self.control
            || !self.roster_current
            || !self.policy.smart
            || self.policy.revision != grant.local
            || !grant.negotiable()
            || member.record.compatible
            || !member.record.online
            || !member.record.smart
        {
            return;
        }
        if let Some(previous) = &member.grant {
            if previous.local == grant.local
                && previous.remote == grant.remote
                && previous.authority.same(&grant.authority)
            {
                if grant.expires <= previous.expires {
                    return;
                }
                if !previous.live() {
                    self.revoke(peer);
                }
            } else {
                if grant.remote < previous.remote {
                    return;
                }
                self.revoke(peer);
            }
        }
        let own = self.book.own_id();
        if self.direct.send(DirectCommand::Grant { own, peer, grant: Some(grant.clone()) }) {
            self.book.members.get_mut(&peer).unwrap().grant = Some(grant);
        }
    }

    fn allow_signal(&self, peer: u64, local: u64, remote: u64) -> bool {
        self.control
            && self.roster_current
            && self
                .book
                .members
                .get(&peer)
                .is_some_and(|m| m.record.online && m.matches(*self.changes.policy.borrow(), local, remote))
    }

    fn relay_path(&self, id: u64) -> Option<u64> {
        let member = self.book.members.get(&id)?;
        (!self.local
            && self.control
            && self.roster_current
            && member.record.online
            && !member.record.compatible)
            .then_some(member.relay_generation)
    }

    fn direct_path(&self, id: u64) -> Option<u64> {
        self.book.members.get(&id)?.current_direct(*self.changes.policy.borrow())
    }

    fn sync_paths(&mut self, id: u64) {
        self.pairs.paths(id, self.relay_path(id), self.direct_path(id));
    }

    fn interruption(&mut self) {
        if !self.control {
            return;
        }
        self.control = false;
        self.roster_current = false;
        self.direct.send(DirectCommand::Offline(true));
        self.sample();
        change(&self.state, |s| s.begin_relay_recovery(RecoveryReason::Closed, Moment::now()));
        // 仅剩原短许可覆盖的既有路径。监控和 IPC 计时继续走各自的时钟。
        for (&id, m) in &self.book.members {
            self.pairs.paths(id, None, m.current_direct(self.policy));
        }
    }

    fn restored(&mut self, fresh: bool) -> Result<(), String> {
        self.revoke_all();
        self.control = true;
        self.roster_current = false;
        for m in self.book.members.values_mut() {
            m.relay_generation += 1;
        }
        if let Some(bind) = self.pending_bind.as_mut() {
            bind.since = Moment::now();
        }
        if fresh {
            self.rejoined()?;
        }
        self.direct.send(DirectCommand::Offline(false));
        change(&self.state, |s| {
            s.relay_recovering = false;
            s.relay_recoveries += 1;
            s.clear_latency();
            if fresh {
                s.peers.clear();
                s.pairs.clear();
                s.routes.clear();
                s.room_notice = None;
            }
            s.recovery.confirmed(Moment::now(), fresh);
        });
        Ok(())
    }

    pub(super) fn room_event(&mut self, event: RoomEvent) -> Result<(), String> {
        match event {
            RoomEvent::Members { own, peers } if self.control => self.members(own, peers)?,
            RoomEvent::Statuses(reports) if self.control && self.roster_current => self.book.statuses(reports),
            RoomEvent::Ready { from, to } if self.control => self.peer_ready(from, to)?,
            RoomEvent::Grant { peer, grant: None } => self.revoke(peer),
            RoomEvent::Grant { peer, grant: Some(grant) } => self.grant(peer, grant),
            RoomEvent::Invitation(invite) if self.local => {
                change(&self.state, |s| {
                    s.local_invite = Some(invite);
                    s.room_notice = None;
                });
            }
            RoomEvent::InvitationUnavailable(detail) if self.local => {
                change(&self.state, |s| {
                    s.local_invite = None;
                    s.room_notice = Some(detail);
                });
            }
            RoomEvent::Signal { peer, local, remote, bytes } if self.allow_signal(peer, local, remote) => {
                if !self.direct.send(DirectCommand::Signal { peer, local, remote, bytes }) {
                    self.signal_busy(peer);
                }
            }
            RoomEvent::Data { peer, bytes } => {
                if let Some(generation) = self.relay_path(peer) {
                    self.pairs.recv(peer, Route::Relay(generation), &bytes);
                }
            }
            RoomEvent::Compat(packet) if !self.local => self.compat_in(packet)?,
            RoomEvent::Disconnected => self.interruption(),
            RoomEvent::Recovered => self.restored(false)?,
            RoomEvent::Rejoined => self.restored(true)?,
            RoomEvent::Failed(detail) => return Err(detail),
            RoomEvent::Notice { peer: None, detail } => self.notice(detail),
            RoomEvent::Notice { peer: Some(id), detail } => {
                if let Some(m) = self.book.members.get_mut(&id) {
                    m.note = detail;
                }
            }
            RoomEvent::Ping(ms) if !self.local && self.control => change(&self.state, |s| {
                let now = Moment::now();
                s.ping_ms = Some(ms);
                s.last_pong_at = Some(now);
                s.recovery.round_trip(now);
                s.rtt_samples.push_back(ms);
                if s.rtt_samples.len() > 20 {
                    s.rtt_samples.pop_front();
                }
            }),
            RoomEvent::Written { packets, bytes } => self.metrics.written_pair(false, packets, bytes),
            _ => {}
        }
        Ok(())
    }

    fn signal_busy(&mut self, peer: u64) {
        if let Some(m) = self.book.members.get_mut(&peer) {
            m.note = text!(
                "直连协商繁忙，正在等待下一次机会。",
                "Direct signaling busy. Waiting for another opportunity."
            )
            .into();
        }
    }

    pub(super) fn direct_event(&mut self, event: DirectEvent) -> Result<(), String> {
        match event {
            DirectEvent::Up { peer, local, remote, generation, kind }
                if self.allow_signal(peer, local, remote) =>
            {
                let m = self.book.members.get_mut(&peer).unwrap();
                if generation > m.last_generation {
                    m.last_generation = generation;
                    m.direct = Some((generation, kind));
                    m.note.clear();
                    self.sync_paths(peer);
                    self.publish_ready()?;
                }
            }
            DirectEvent::Down { peer, generation } => {
                if let Some(m) = self.book.members.get_mut(&peer)
                    && m.direct.is_some_and(|p| p.0 == generation)
                {
                    m.direct = None;
                    m.note = if self.local {
                        text!(
                            "直连中断，请检查所选网卡。",
                            "Direct connection lost. Check the selected adapter."
                        )
                    } else {
                        text!(
                            "直连中断，有可用中继时会自动接续。",
                            "Direct connection lost. An available relay will take over."
                        )
                    }
                    .into();
                    self.sync_paths(peer);
                }
            }
            DirectEvent::Signal { peer, local, remote, grant, bytes }
                if grant.negotiable() && self.allow_signal(peer, local, remote)
                    && self.book.members[&peer].grant.as_ref().is_some_and(|g| g.authority.same(&grant.authority)) =>
            {
                if !self.link.send(RoomCommand::Signal { peer, local, remote, grant, bytes }) {
                    self.signal_busy(peer);
                }
            }
            DirectEvent::Data { peer, generation, bytes } if self.direct_path(peer) == Some(generation) => {
                self.pairs.recv(peer, Route::Direct(generation), &bytes);
            }
            DirectEvent::Notice { peer, local, remote, detail } if self.allow_signal(peer, local, remote) => {
                self.book.members.get_mut(&peer).unwrap().note = detail;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn outgoing(&mut self, mut packet: Packet) {
        let Some(h) = self.game.hook.as_ref() else {
            return;
        };
        if !h.acknowledged
            || !h.bound
            || packet.from != h.steam_id
            || packet.source_epoch != h.epoch
            || h.failed.contains(&(packet.to, packet.target_epoch))
        {
            return;
        }
        // 先核对来自 Hook 的旧投影，再反查实际身份，不能用当前代次修补旧包。
        let Some(id) = self.book.from_hook(packet.to, packet.target_epoch) else {
            return;
        };
        let remote = &self.book.members[&id];
        if remote.game.as_ref().is_none_or(|g| g.failed) {
            return;
        }
        packet.target_epoch = remote.record.peer.epoch;
        packet.delivery = None;
        let reliable = is_reliable(packet.send_type);
        let bytes = packet.payload.len();
        let compatible = remote.record.compatible;
        let admitted = if compatible {
            self.link.send(RoomCommand::Compat(packet))
        } else {
            // 唯一编号点；不先走旧 UDP/TCP，也不在 ICE 回退时重新构造 Packet。
            self.pairs.send(id, packet)
        };
        if admitted {
            self.sent += 1;
            if reliable {
                self.metrics.reliable.add(bytes);
            }
        } else if compatible && reliable {
            self.isolate(id);
        }
    }

    fn compat_in(&mut self, mut packet: Packet) -> Result<(), String> {
        let Some((&id, remote)) = self.book.members.iter_mut().find(|(_, m)| {
            m.record.compatible
                && m.record.peer.steam_id == packet.from
                && m.record.peer.epoch == packet.source_epoch
        }) else {
            return Ok(());
        };
        let Some(game) = remote.game.as_mut().filter(|b| !b.failed) else {
            return Ok(());
        };
        let reliable = is_reliable(packet.send_type);
        let need_barrier = !game.published;
        if need_barrier {
            // 原会话重放可先于旧端本次上线。只有本绑定的可靠包能触发这道补发屏障。
            if !reliable
                || !self.game.hook.as_ref().is_some_and(|h| {
                    h.bound && h.ready && packet.to == h.steam_id && packet.target_epoch == h.epoch
                })
            {
                return Ok(());
            }
            game.published = true;
        }
        packet.source_epoch = game.projected.epoch;
        if need_barrier {
            self.publish_ready()?;
        }
        match admit_to_hook(packet, Handoff::Compatible, &self.book.shown, &mut self.game.hook) {
            Acceptance::Queued => self.progress(),
            Acceptance::Expired => {}
            _ if reliable => self.isolate(id),
            _ => {}
        }
        Ok(())
    }

    fn progress(&mut self) {
        let now = Moment::now();
        if let Some(previous) = self.last_admission {
            self.metrics.max_incoming_gap_ms = self
                .metrics
                .max_incoming_gap_ms
                .max(now.saturating_duration_since(previous).as_millis() as u64);
        }
        self.last_admission = Some(now);
    }

    fn accept_pair(&mut self, id: u64, mut packet: Packet) -> Acceptance {
        let Some(m) = self.book.members.get(&id) else {
            return Acceptance::Expired;
        };
        let Some(game) = &m.game else {
            return Acceptance::Expired;
        };
        if m.record.compatible
            || packet.from != m.record.peer.steam_id
            || packet.source_epoch != m.record.peer.epoch
        {
            return Acceptance::Expired;
        }
        if game.failed {
            return Acceptance::Failed;
        }
        if !game.published || (self.relay_path(id).is_none() && self.direct_path(id).is_none()) {
            return Acceptance::Deferred;
        }
        packet.source_epoch = game.projected.epoch;
        admit_to_hook(packet, Handoff::Pair, &self.book.shown, &mut self.game.hook)
    }

    pub(super) fn isolate(&mut self, id: u64) {
        self.pairs.fail(id);
        let Some(m) = self.book.members.get_mut(&id) else {
            return;
        };
        let Some(game) = &mut m.game else {
            return;
        };
        if game.failed {
            return;
        }
        game.failed = true;
        if let Some(h) = &mut self.game.hook {
            let _ = h.fail_peer(game.projected.steam_id, game.projected.epoch);
        }
        log("WARN", "peer isolated", &format!("member={} uncertain delivery; isolated", m.slot));
    }

    pub(super) fn flush_pairs(&mut self) {
        // 每次只走一小轮。大包分批交给有界出口；任何一对都不能持有异步写等待。
        let mut large = 0;
        for _ in 0..16 {
            match self.pairs.poll() {
                Some(Action::Wire { id, route, lane, bytes, proof }) => {
                    if bytes.len() > 4096 {
                        large += 1;
                    }
                    let queued = match route {
                        Route::Relay(generation) if self.relay_path(id) == Some(generation) => {
                            self.link.send(RoomCommand::Data { peer: id, lane, bytes, proof })
                        }
                        Route::Direct(generation) if self.direct_path(id) == Some(generation) => {
                            self.direct.send(DirectCommand::Data { peer: id, generation, lane, bytes, proof })
                        }
                        _ => false,
                    };
                    self.pairs.submitted(queued);
                    if large >= 4 {
                        break;
                    }
                }
                Some(Action::Deliver { id, packet }) => {
                    let acceptance = self.accept_pair(id, packet);
                    // 不插入 await、信令处理或第二个收包；仅 Queued 允许推进累计确认。
                    self.pairs.admitted(acceptance);
                    if acceptance == Acceptance::Queued {
                        self.progress();
                    }
                }
                Some(Action::Failed { id }) => self.isolate(id),
                None => break,
            }
        }
    }
}
