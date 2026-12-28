//! 唯一游戏直连通道：完整 ICE + 经房间信令认证的 DTLS 指纹 + 三个 SCTP 流。
use super::{
    socket::{Bundle, Controlled},
    Attempt, DirectEvent, Frame, Lane, Queued, Queues, Signal, Sink, Stage, Tagged, MAX_WIRE,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, Semaphore},
    time::{interval, sleep, timeout, Instant, MissedTickBehavior},
};
use webrtc::{
    api::{
        setting_engine::{SctpMaxMessageSize, SettingEngine},
        APIBuilder,
    },
    data_channel::{
        data_channel_init::RTCDataChannelInit, data_channel_state::RTCDataChannelState, RTCDataChannel,
    },
    ice::{
        mdns::MulticastDnsMode,
        network_type::NetworkType,
        udp_mux::{UDPMux, UDPMuxDefault, UDPMuxParams},
        udp_network::UDPNetwork,
    },
    peer_connection::{
        configuration::RTCConfiguration, peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription, RTCPeerConnection,
    },
    util::vnet::{interface::Interface as IceInterface, net::Net},
};

// 不转交未经筛选的 SDP，也没有 mDNS、任意媒体描述、TURN 或增量候选入口。
// 只传递该版本数据通道实际协商的字段，每个地址都必须能从本地允许的接口到达。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Description {
    frag: String,
    password: String,
    fingerprint: String,
    mid: String,
    role: String,
    hosts: Vec<SocketAddr>,
    external: Vec<SocketAddr>,
}

impl Description {
    pub fn family(&self) -> Option<bool> {
        let v4 = self.hosts.first()?.is_ipv4();
        self.hosts
            .iter()
            .chain(&self.external)
            .all(|h| h.is_ipv4() == v4)
            .then_some(v4)
    }

    pub fn local_only(&self, ip: IpAddr) -> bool {
        self.hosts.len() == 1 && self.hosts[0].ip() == ip && self.external.is_empty()
    }

    fn extract(sdp: &str, bundle: &Bundle, mut external: Vec<SocketAddr>) -> Result<Self, ()> {
        let field = |prefix: &str| {
            sdp.lines()
                .find_map(|line| line.strip_prefix(prefix))
                .map(str::to_owned)
                .ok_or(())
        };
        let mut hosts = bundle.hosts();
        hosts.retain(|a| {
            sdp.lines()
                .filter_map(|s| s.strip_prefix("a=candidate:"))
                .any(|line| {
                    let mut parts = line.split_ascii_whitespace();
                    let ip = parts.nth(4).and_then(|ip| ip.parse::<IpAddr>().ok());
                    let port = parts.next().and_then(|s| s.parse::<u16>().ok());
                    ip == Some(a.ip()) && port == Some(a.port())
                })
        });
        if hosts.is_empty() {
            return Err(());
        }
        external.retain(|addr| !hosts.contains(addr) && hosts.iter().any(|h| h.is_ipv4() == addr.is_ipv4()));
        Ok(Self {
            frag: field("a=ice-ufrag:")?,
            password: field("a=ice-pwd:")?,
            fingerprint: field("a=fingerprint:sha-256 ")?,
            mid: field("a=mid:")?,
            role: field("a=setup:")?,
            hosts,
            external,
        })
    }

    fn import(mut self, offer: bool, bundle: &Bundle) -> Result<RTCSessionDescription, ()> {
        let credential = |s: &str, min| {
            (min..=256).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
        };
        if !credential(&self.frag, 4)
            || !credential(&self.password, 22)
            || self.fingerprint.len() != 95
            || !self
                .fingerprint
                .split(':')
                .all(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            || self.mid.is_empty()
            || self.mid.len() > 16
            || !self.mid.bytes().all(|b| b.is_ascii_alphanumeric())
            || (offer && self.role != "actpass")
            || (!offer && !matches!(self.role.as_str(), "active" | "passive"))
        {
            return Err(());
        }
        bundle.authorize(&mut self.hosts, &mut self.external)?;
        let mut sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=group:BUNDLE {}\r\n\
             a=fingerprint:sha-256 {}\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
             c=IN IP4 0.0.0.0\r\na=setup:{}\r\na=mid:{}\r\na=sendrecv\r\na=sctp-port:5000\r\n\
             a=max-message-size:{}\r\na=ice-ufrag:{}\r\na=ice-pwd:{}\r\n",
            self.mid, self.fingerprint, self.role, self.mid, MAX_WIRE, self.frag, self.password,
        );
        let mut n = 1u32;
        for addr in self.hosts {
            sdp.push_str(&format!(
                "a=candidate:{n} 1 udp {} {} {} typ host\r\n",
                2_130_706_431 - n * 256,
                addr.ip(),
                addr.port()
            ));
            n += 1;
        }
        for addr in self.external {
            // 隐去 related-address；实际路径只能从内层受控 socket 上成功提名。
            let related = if addr.is_ipv4() { "0.0.0.0" } else { "::" };
            sdp.push_str(&format!(
                "a=candidate:{n} 1 udp {} {} {} typ srflx raddr {related} rport 0\r\n",
                1_694_498_815 - n * 256,
                addr.ip(),
                addr.port()
            ));
            n += 1;
        }
        sdp.push_str("a=end-of-candidates\r\n");
        if offer {
            RTCSessionDescription::offer(sdp)
        } else {
            RTCSessionDescription::answer(sdp)
        }
        .map_err(|_| ())
    }
}

#[derive(Default)]
pub(super) struct Session {
    pc: Option<RTCPeerConnection>,
    bundle: Option<Arc<Bundle>>,
    mux: Option<Arc<UDPMuxDefault>>,
    channels: Vec<Arc<RTCDataChannel>>,
}

pub(super) struct Exchange {
    pub challenge: u64,
    pub attempt: u64,
    pub offer: Option<Description>,
    pub v4: bool,
    pub cards: Vec<super::Interface>,
    pub adapter: Option<u16>,
    pub target: Option<u16>,
}

impl Session {
    pub async fn connect(
        &mut self,
        attempt: &Arc<Attempt>,
        sink: &Sink,
        exchange: Exchange,
        signals: &mut mpsc::Receiver<Vec<u8>>,
    ) -> Result<(Arc<Bundle>, SocketAddr), ()> {
        let sockets = Bundle::bind(attempt.clone(), exchange.cards, exchange.v4, exchange.adapter)?;
        let reflexive = sockets.discover().await;
        if !attempt.live() {
            return Err(());
        }
        if reflexive.is_empty() && !attempt.lease.shared.scope.stun.is_empty() {
            sink.notice(
                attempt,
                crate::text!(
                    "STUN 未返回可用外部地址，继续尝试已允许的网卡地址。",
                    "STUN returned no usable external address. Trying authorized adapter addresses."
                ),
            );
        }
        let mux = UDPMuxDefault::new(UDPMuxParams::new(Controlled(Arc::downgrade(&sockets))));
        self.mux = Some(mux.clone());
        self.bundle = Some(sockets.clone());
        let mut settings = SettingEngine::default();
        settings.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
        // 上游 Mux 给所有候选同一个 Conn，但不同族的接收循环会互相取走并拒绝数据。
        // 每个关联只含协商好的地址族；直接把真实绑定结果作为 ICE 的接口清单。
        let addrs = sockets
            .hosts()
            .into_iter()
            .map(|a| IceInterface::convert(a, None))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ())?;
        settings.set_vnet(Some(Arc::new(Net::Ifs(vec![IceInterface::new(
            "selected".into(),
            addrs,
        )]))));
        settings.set_network_types(vec![if exchange.v4 {
            NetworkType::Udp4
        } else {
            NetworkType::Udp6
        }]);
        settings.set_udp_network(UDPNetwork::Muxed(mux));
        settings.set_sctp_max_message_size_can_receive(MAX_WIRE as u32);
        settings.set_sctp_max_message_size_can_send(SctpMaxMessageSize::Bounded(MAX_WIRE as u32));
        settings.set_ice_timeouts(
            Some(Duration::from_secs(3)),
            Some(Duration::from_secs(6)),
            Some(Duration::from_secs(1)),
        );
        let filter = Arc::downgrade(&sockets);
        settings.set_ip_filter(Box::new(move |ip| {
            filter.upgrade().is_some_and(|bundle| bundle.has_ip(ip))
        }));
        let api = APIBuilder::new().with_setting_engine(settings).build();
        self.pc = Some(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .map_err(|_| ())?,
        );
        let pc = self.pc.as_ref().ok_or(())?;
        let lease = &attempt.lease;
        let hello = Arc::new(AtomicU8::new(0));
        let greeting = |source: u64, target: u64, ack: u8| {
            let ids = [source, target, exchange.challenge, exchange.attempt];
            let mut bytes = b"NB050/data/1".to_vec();
            bytes.push(ack);
            for id in ids {
                bytes.extend_from_slice(&id.to_be_bytes());
            }
            Bytes::from(bytes)
        };
        let local_hello = greeting(lease.own, lease.peer, 0);
        let remote_hello = greeting(lease.peer, lease.own, 0);
        let local_ack = greeting(lease.own, lease.peer, 1);
        let remote_ack = greeting(lease.peer, lease.own, 1);
        const LANES: [(Lane, &str); 3] = [
            (Lane::Control, "nb-control"),
            (Lane::Reliable, "nb-reliable"),
            (Lane::Realtime, "nb-realtime"),
        ];
        let answering = exchange.offer.is_some();
        let (incoming, mut offered) = mpsc::channel(3);
        let guard = attempt.clone();
        pc.on_data_channel(Box::new(move |channel| {
            if !answering
                || !guard
                    .commit(Stage::Negotiating, |_| Ok(incoming.try_send(channel).is_ok()))
                    .unwrap_or(false)
            {
                guard.end();
            }
            Box::pin(async {})
        }));
        // webrtc-data 0.17.5 在 DCEP OPEN/ACK 时才把可靠参数提交给 SCTP。
        // 不使用双方人工指定流号的 negotiated 模式，否则实时流可能仍按可靠流发送。
        if !answering {
            for (lane, label) in LANES {
                let realtime = lane == Lane::Realtime;
                let init = RTCDataChannelInit {
                    ordered: Some(!realtime),
                    max_retransmits: realtime.then_some(0),
                    ..Default::default()
                };
                self.channels
                    .push(pc.create_data_channel(label, Some(init)).await.map_err(|_| ())?);
            }
        }
        let local = if let Some(offer) = exchange.offer {
            pc.set_remote_description(offer.import(true, &sockets)?)
                .await
                .map_err(|_| ())?;
            pc.create_answer(None).await.map_err(|_| ())?
        } else {
            pc.create_offer(None).await.map_err(|_| ())?
        };
        let mut gathered = pc.gathering_complete_promise().await;
        pc.set_local_description(local).await.map_err(|_| ())?;
        gathered.recv().await;
        let local = pc.local_description().await.ok_or(())?;
        let spec = Description::extract(&local.sdp, &sockets, reflexive)?;
        if answering {
            sink.signal(
                attempt,
                Signal::Answer {
                    challenge: exchange.challenge,
                    attempt: exchange.attempt,
                    spec,
                },
            )?;
        } else {
            sink.signal(
                attempt,
                Signal::Offer {
                    challenge: exchange.challenge,
                    attempt: exchange.attempt,
                    spec,
                    adapter: exchange.target,
                },
            )?;
            loop {
                let bytes = signals.recv().await.ok_or(())?;
                if let Ok(Signal::Answer {
                    challenge,
                    attempt: echoed,
                    spec,
                }) = serde_json::from_slice::<Signal>(&bytes)
                {
                    if challenge == exchange.challenge && echoed == exchange.attempt {
                        if spec.family() != Some(exchange.v4) {
                            return Err(());
                        }
                        pc.set_remote_description(spec.import(false, &sockets)?)
                            .await
                            .map_err(|_| ())?;
                        break;
                    }
                }
            }
        }
        if answering {
            let mut accepted: [Option<Arc<RTCDataChannel>>; 3] = Default::default();
            for _ in 0..3 {
                let channel = offered.recv().await.ok_or(())?;
                let idx = LANES
                    .iter()
                    .position(|(_, label)| *label == channel.label())
                    .ok_or(())?;
                let realtime = LANES[idx].0 == Lane::Realtime;
                if channel.negotiated()
                    || !channel.protocol().is_empty()
                    || channel.ordered() == realtime
                    || channel.max_retransmits() != realtime.then_some(0)
                    || channel.max_packet_lifetime().is_some()
                    || accepted[idx].replace(channel).is_some()
                {
                    return Err(());
                }
            }
            self.channels.extend(accepted.into_iter().flatten());
        }
        drop(offered);
        let reliable = Arc::new(Semaphore::new(12));
        let realtime_slots = Arc::new(Semaphore::new(8));
        let controls = Arc::new(Semaphore::new(4));
        for (idx, channel) in self.channels.iter().enumerate() {
            let lane = LANES[idx].0;
            let path = attempt.clone();
            let budget = match lane {
                Lane::Control => controls.clone(),
                Lane::Reliable => reliable.clone(),
                Lane::Realtime => realtime_slots.clone(),
            };
            let events = sink.messages.clone();
            let confirmed = hello.clone();
            let expected = remote_hello.clone();
            let ack = remote_ack.clone();
            channel.on_message(Box::new(move |msg| {
                let (path, budget, events) = (path.clone(), budget.clone(), events.clone());
                let (confirmed, expected, ack) = (confirmed.clone(), expected.clone(), ack.clone());
                Box::pin(async move {
                    if msg.is_string || msg.data.len() > MAX_WIRE || !path.live() {
                        return;
                    }
                    let marker = if msg.data == expected {
                        1 << idx
                    } else if lane == Lane::Control && msg.data == ack {
                        8
                    } else {
                        0
                    };
                    if marker != 0 {
                        let _ = path.commit(Stage::Negotiating, |_| {
                            confirmed.fetch_or(marker, Ordering::Release);
                            Ok(())
                        });
                        return;
                    }
                    if !path.open() {
                        return;
                    }
                    // 只反压本成员的该条有序通道；不能让整条大消息每次只交到最前面的几块。
                    let permit = match lane {
                        Lane::Realtime => budget.try_acquire_owned().ok(),
                        _ => timeout(Duration::from_millis(500), budget.acquire_owned())
                            .await
                            .ok()
                            .and_then(Result::ok),
                    };
                    let Some(permit) = permit else { return };
                    let l = &path.lease;
                    if Frame::decode(&msg.data).is_ok_and(|frame| {
                        frame.lane() == lane
                            && frame.from().client_id == l.peer
                            && frame.to().client_id == l.own
                    }) {
                        // 未进入此队列的片不会被接纳或确认；仅由逐对层重送可靠缺口。
                        let tagged = Tagged {
                            _budget: Some(permit),
                            attempt: path.clone(),
                            event: DirectEvent::Data {
                                peer: l.peer,
                                generation: path.generation,
                                bytes: msg.data.to_vec(),
                            },
                        };
                        let _ = path.commit(Stage::Established, |_| {
                            let _ = events.try_send(tagged);
                            Ok(())
                        });
                    }
                })
            }));
        }
        // ICE 提名不够：双方必须在已验证指纹的 DTLS/SCTP 上实际交换本轮通道标记。
        loop {
            if !attempt.live()
                || matches!(
                    pc.connection_state(),
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                )
            {
                return Err(());
            }
            if pc.connection_state() == RTCPeerConnectionState::Connected
                && self
                    .channels
                    .iter()
                    .all(|c| c.ready_state() == RTCDataChannelState::Open)
            {
                for channel in &self.channels {
                    channel.send(&local_hello).await.map_err(|_| ())?;
                }
                let confirmed = hello.load(Ordering::Acquire);
                if confirmed & 7 == 7 {
                    self.channels[0].send(&local_ack).await.map_err(|_| ())?;
                }
                if confirmed == 15 {
                    let remote = self.selected().await.ok_or(())?;
                    return Ok((sockets, remote));
                }
                sleep(Duration::from_millis(120)).await;
            } else {
                sleep(Duration::from_millis(35)).await;
            }
        }
    }

    async fn selected(&self) -> Option<SocketAddr> {
        let pc = self.pc.as_ref()?;
        let pair = pc
            .sctp()
            .transport()
            .ice_transport()
            .get_selected_candidate_pair()
            .await?;
        let local = pair.local.address.parse().ok()?;
        if !self.bundle.as_ref()?.has_ip(local) {
            return None;
        }
        Some(SocketAddr::new(
            pair.remote.address.parse().ok()?,
            pair.remote.port,
        ))
    }

    pub async fn run(&self, attempt: &Arc<Attempt>, queues: Queues, signals: &mut mpsc::Receiver<Vec<u8>>) {
        let monitor = async {
            let (Some(pc), Some(bundle)) = (&self.pc, &self.bundle) else {
                return;
            };
            let mut check = interval(Duration::from_millis(150));
            check.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = check.tick() => {
                        if !attempt.open() || pc.connection_state() != RTCPeerConnectionState::Connected ||
                            self.channels.iter().any(|c| c.ready_state() != RTCDataChannelState::Open) ||
                            !self.selected().await.is_some_and(|addr| bundle.still_selected(addr))
                        { return; }
                    }
                    // 协商结束后的迟到消息不能改变正在使用的通道。
                    signal = signals.recv() => if signal.is_none() { return; },
                }
            }
        };
        // 三路共享 webrtc-sctp 的 128 KiB pending 队列；总计最多 108 KiB，
        // 每路单一写者按含本帧的总量限流，给握手、分包开销和控制流留出余量。
        tokio::select! {
            _ = monitor => {}
            _ = pump(attempt, &self.channels[0], queues.control, 12 * 1024, false) => {}
            _ = pump(attempt, &self.channels[1], queues.reliable, 64 * 1024, false) => {}
            _ = pump(attempt, &self.channels[2], queues.realtime, 32 * 1024, true) => {}
        }
    }

    pub async fn close(mut self) {
        // 真实 UDP 门已经先关闭。显式关闭 Mux 的独立收包任务，不能只丢弃 PeerConnection。
        if let Some(mux) = self.mux.take() {
            let _ = mux.close().await;
        }
        if let Some(pc) = self.pc.take() {
            let _ = timeout(Duration::from_secs(1), pc.close()).await;
        }
    }
}

async fn pump(
    attempt: &Attempt,
    channel: &RTCDataChannel,
    mut input: mpsc::Receiver<Queued>,
    high_water: usize,
    realtime: bool,
) {
    'next: while let Some(Queued {
        bytes,
        submitted,
        proof,
    }) = input.recv().await
    {
        if !proof.live() {
            continue;
        }
        let start = Instant::now();
        while channel.buffered_amount().await.saturating_add(bytes.len()) > high_water {
            if !proof.live() || (realtime && submitted.elapsed() > Duration::from_millis(200)) {
                continue 'next;
            }
            if !attempt.open() || start.elapsed() > Duration::from_secs(2) {
                return;
            }
            sleep(Duration::from_millis(4)).await;
        }
        if !attempt.open() {
            return;
        }
        // 无重传流不在拥塞缓解后补发积压的旧帧。
        if realtime && submitted.elapsed() > Duration::from_millis(200) {
            continue;
        }
        let bytes = Bytes::from(bytes);
        // 游戏绑定的寿命短于同一成员的 ICE 连接。等待 SCTP 可写期间也可能换代；
        // 每次恢复发送之前复查原记录，实际完整交给通道才允许推进回执上界。
        let mut write = std::pin::pin!(channel.send(&bytes));
        let mut started = false;
        let sending = std::future::poll_fn(|cx| {
            if !proof.live() || (realtime && submitted.elapsed() > Duration::from_millis(200)) {
                // 0.17.5 可能在 append 第一次挂起前已分配 SSN 并记入缓存。
                // 首次 poll 后若不能完成，只能让 pump 退出并重建这一个关联。
                return std::task::Poll::Ready(started.then_some(false));
            }
            if !attempt.open() {
                return std::task::Poll::Ready(Some(false));
            }
            started = true;
            write
                .as_mut()
                .poll(cx)
                .map(|n| Some(matches!(n, Ok(n) if n == bytes.len())))
        });
        match timeout(Duration::from_secs(2), sending).await {
            Ok(Some(true)) => proof.written(),
            Ok(None) => continue,
            _ => return,
        }
        // 同一 SCTP association 上多个流共享拥塞窗口；每提交一块让出执行机会。
        tokio::task::yield_now().await;
    }
}
