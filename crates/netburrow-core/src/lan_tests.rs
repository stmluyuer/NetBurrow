use super::*;
use crate::{LanInvite, new_group};
use netburrow_relay::{AllowedGroups, Config, LanConfig, LanPublicConfig, init_lan_identity, serve_with_lan};
use std::{
    fs, io,
    net::{Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::{net::UdpSocket, sync::oneshot, time::{sleep, timeout}};

const TLS_NAME: &str = "netburrow-test.example";
const WAIT: Duration = Duration::from_secs(8);

struct TestIdentity(PathBuf);

impl TestIdentity {
    fn new(address: SocketAddr) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "netburrow-lan-test-{}-{:016x}",
            std::process::id(),
            netburrow_protocol::random_epoch().unwrap(),
        ));
        let identity = Self(directory);
        init_lan_identity(&identity.0, &address.to_string(), TLS_NAME).unwrap();
        identity
    }

    fn server(&self) -> LanServerConfig {
        let public = fs::read(self.0.join("lan-server.json")).unwrap();
        LanServerConfig::from_json(&public).unwrap()
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestIdentity {
    fn drop(&mut self) {
        for name in ["lan-key.der", "lan-cert.der", "lan-server.json"] {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn endpoint(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

fn reserve() -> StdUdpSocket {
    StdUdpSocket::bind(endpoint(0)).unwrap()
}

fn start_relay(
    reservation: StdUdpSocket,
    identity: &TestIdentity,
    group: &str,
    public: Option<LanPublicConfig>,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<io::Result<()>>) {
    let relay_config = Config {
        bind: endpoint(0),
        allowed_groups: AllowedGroups::parse(&new_group().unwrap()).unwrap(),
        ..Config::default()
    };
    let lan_config = LanConfig {
        bind: reservation.local_addr().unwrap(),
        allowed_groups: AllowedGroups::parse(group).unwrap(),
        cert: identity.path().join("lan-cert.der"),
        key: identity.path().join("lan-key.der"),
        public,
    };
    drop(reservation);
    let (relay_stop, relay_stopping) = oneshot::channel();
    let relay = tokio::spawn(serve_with_lan(relay_config, lan_config, async move {
        let _ = relay_stopping.await;
    }));
    (relay_stop, relay)
}

async fn wait_for(client: &LanClient, duration: Duration, predicate: impl Fn(&LanSnapshot) -> bool) -> LanSnapshot {
    timeout(duration, async {
        loop {
            let snapshot = client.snapshot();
            if predicate(&snapshot) {
                return snapshot;
            }
            assert!(
                !client.is_finished(),
                "LAN worker exited in {:?} with {:?}",
                snapshot.phase, snapshot.error,
            );
            sleep(Duration::from_millis(25)).await;
        }
    }).await.unwrap_or_else(|_| {
        let snapshot = client.snapshot();
        panic!(
            "LAN state timed out in {:?}, role {:?}, room {:?}, with {:?}",
            snapshot.phase, snapshot.role, snapshot.room, snapshot.error,
        );
    })
}

fn action(client: &LanClient, action: LanAction) {
    let snapshot = client.snapshot();
    client.command(LanCommand {
        session: snapshot.session,
        expected_room: snapshot.room.map(|room| room.id),
        action,
    }).unwrap();
}

async fn gate_proxy(
    frontend: UdpSocket,
    backend: UdpSocket,
    relay: SocketAddr,
    forwarding: Arc<AtomicBool>,
) {
    let mut outbound = [0u8; 65_536];
    let mut inbound = [0u8; 65_536];
    let mut client = None;
    loop {
        tokio::select! {
            packet = frontend.recv_from(&mut outbound) => {
                let (size, source) = match packet {
                    Ok(packet) => packet,
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                    Err(error) => panic!("test proxy receive failed: {error}"),
                };
                client = Some(source);
                if forwarding.load(Ordering::Relaxed) {
                    backend.send_to(&outbound[..size], relay).await.unwrap();
                }
            }
            packet = backend.recv_from(&mut inbound) => {
                let (size, source) = match packet {
                    Ok(packet) => packet,
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                    Err(error) => panic!("test proxy receive failed: {error}"),
                };
                if source == relay && forwarding.load(Ordering::Relaxed) && let Some(client) = client {
                    frontend.send_to(&inbound[..size], client).await.unwrap();
                }
            }
        }
    }
}

async fn echo_game_packet(
    guest_game: &UdpSocket,
    relay_address: SocketAddr,
    host_game: &UdpSocket,
    marker: u8,
) -> SocketAddr {
    let payload: Vec<u8> = (0..netburrow_protocol::lan::MAX_PACKET_SIZE)
        .map(|index| (index as u8).wrapping_add(marker)).collect();
    let mut receive = [0u8; 1201];
    timeout(WAIT, async {
        loop {
            guest_game.send_to(&payload, relay_address).await.unwrap();
            let Ok(Ok((size, source))) =
                timeout(Duration::from_millis(200), host_game.recv_from(&mut receive)).await
            else {
                continue;
            };
            if &receive[..size] != payload.as_slice() {
                continue;
            }
            host_game.send_to(&receive[..size], source).await.unwrap();
            let Ok(Ok((size, proxy))) =
                timeout(Duration::from_millis(200), guest_game.recv_from(&mut receive)).await
            else {
                continue;
            };
            if &receive[..size] == payload.as_slice() {
                assert_eq!(proxy, relay_address);
                return source;
            }
        }
    }).await.expect("the full-size game datagram must round-trip")
}

#[test]
fn lan_invitation_reports_a_rotated_certificate_at_the_same_address() {
    let address = endpoint(24_873);
    let original = TestIdentity::new(address);
    let replacement = TestIdentity::new(address);
    let invite = LanInvite { server: original.server(), group: new_group().unwrap() };
    let encoded = invite.encode().unwrap();
    let decoded = LanInvite::decode(&encoded).unwrap();
    assert!(decoded.server == invite.server);
    assert!(decoded.group == invite.group);
    assert!(decoded.server.certificate_change(&invite.server).is_none());
    let (old, new) = decoded.server.certificate_change(&replacement.server()).unwrap();
    assert_eq!(old.len(), 8);
    assert_eq!(new.len(), 8);
}

#[tokio::test]
async fn lan_tls_forwarding_keeps_game_socket_on_resume_and_role_handoff() {
    let relay_port = reserve();
    let relay_address = relay_port.local_addr().unwrap();
    let host_reservation = reserve();
    let host_port = host_reservation.local_addr().unwrap().port();
    let guest_reservation = reserve();
    let guest_port = guest_reservation.local_addr().unwrap().port();
    let proxy_front = UdpSocket::bind(endpoint(0)).await.unwrap();
    let proxy_address = proxy_front.local_addr().unwrap();
    let proxy_back = UdpSocket::bind(endpoint(0)).await.unwrap();
    let forwarding = Arc::new(AtomicBool::new(true));
    let proxy = tokio::spawn(gate_proxy(proxy_front, proxy_back, relay_address, forwarding.clone()));

    let identity = TestIdentity::new(relay_address);
    let group = new_group().unwrap();
    let (relay_stop, relay) = start_relay(relay_port, &identity, &group, None);

    let mut host_server = identity.server();
    host_server.address = proxy_address.to_string();
    let host_request = LanStartRequest::new(host_server, &group, "host", host_port).unwrap();
    let guest_request = LanStartRequest::new(identity.server(), &group, "guest", guest_port).unwrap();
    drop(host_reservation);
    let mut host = LanClient::start(host_request).unwrap();
    wait_for(&host, WAIT, |snapshot| snapshot.phase == LanPhase::Connected).await;
    assert_eq!(host.snapshot().guest_port, Some(host_port));
    assert!(host.snapshot().guest_listening);
    drop(guest_reservation);
    let mut guest = LanClient::start(guest_request).unwrap();
    wait_for(&guest, WAIT, |snapshot| snapshot.phase == LanPhase::Connected).await;

    action(&host, LanAction::OpenRoom);
    let hosting = wait_for(&host, WAIT, |snapshot| snapshot.role == LanRole::Host).await;
    assert_eq!(hosting.host_port, Some(host_port));
    assert!(!hosting.guest_listening);
    let host_game = UdpSocket::bind(endpoint(host_port)).await.unwrap();
    let guest_game = UdpSocket::bind(endpoint(0)).await.unwrap();
    let ready = wait_for(&guest, WAIT, |snapshot| snapshot.route_ready).await;
    assert_eq!(ready.guest_port, Some(guest_port));
    let game_source = echo_game_packet(&guest_game, endpoint(guest_port), &host_game, 1).await;
    assert_ne!(game_source.port(), host_port);
    wait_for(&guest, WAIT, |snapshot| snapshot.observation.sent && snapshot.observation.received).await;

    let previous_host = host.snapshot();
    forwarding.store(false, Ordering::Relaxed);
    wait_for(&host, Duration::from_secs(14), |snapshot| snapshot.phase == LanPhase::Recovering).await;
    forwarding.store(true, Ordering::Relaxed);
    let resumed_host = wait_for(&host, WAIT, |snapshot| snapshot.recovered && snapshot.route_ready).await;
    assert_eq!(resumed_host.member, previous_host.member);
    assert_ne!(resumed_host.connection, previous_host.connection);
    let resumed_guest = wait_for(&guest, WAIT, |snapshot| {
        snapshot.route_ready && snapshot.routes.first().is_some_and(|route| route.id != ready.routes[0].id)
    }).await;
    assert_eq!(resumed_guest.routes[0].flow, ready.routes[0].flow);
    assert_eq!(resumed_guest.guest_port, Some(guest_port));
    assert_eq!(echo_game_packet(&guest_game, endpoint(guest_port), &host_game, 2).await, game_source);

    action(&host, LanAction::CloseRoom);
    let waiting = wait_for(&host, WAIT, |snapshot| snapshot.role == LanRole::WaitingGuestPort).await;
    assert_eq!(waiting.guest_port, Some(host_port));
    assert!(!waiting.guest_listening);
    assert_eq!(waiting.error, Some(LanError::GuestPortHeld));
    drop(host_game);
    action(&host, LanAction::ReacquireGuestPort);
    let handed_off = wait_for(&host, WAIT, |snapshot| snapshot.guest_listening).await;
    assert_eq!(handed_off.guest_port, Some(host_port));
    assert_eq!(handed_off.role, LanRole::Pending);

    host.request_stop();
    guest.request_stop();
    timeout(WAIT, async {
        while !host.is_finished() || !guest.is_finished() {
            sleep(Duration::from_millis(25)).await;
        }
    }).await.expect("LAN workers must release resources on stop");
    host.stop();
    guest.stop();
    let _host_released = StdUdpSocket::bind(endpoint(host_port)).unwrap();
    let _guest_released = StdUdpSocket::bind(endpoint(guest_port)).unwrap();
    proxy.abort();
    let _ = proxy.await;
    relay_stop.send(()).unwrap();
    timeout(WAIT, relay).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn lan_direct_hosts_an_existing_game_for_two_raw_udp_guests() {
    let host_game = UdpSocket::bind(endpoint(0)).await.unwrap();
    let host_port = host_game.local_addr().unwrap().port();
    let relay_port = reserve();
    let public_port = reserve();
    let public_address = public_port.local_addr().unwrap();
    let identity = TestIdentity::new(relay_port.local_addr().unwrap());
    let group = new_group().unwrap();
    drop(public_port);
    let public = LanPublicConfig { bind: public_address, address: public_address };
    let (relay_stop, mut relay) = start_relay(relay_port, &identity, &group, Some(public));

    let request = LanStartRequest::new_direct(identity.server(), &group, "host", host_port).unwrap();
    let mut host = LanClient::start(request).unwrap();
    let hosting = tokio::select! {
        result = &mut relay => panic!("LAN relay exited before opening a public room: {result:?}"),
        snapshot = wait_for(&host, WAIT, |snapshot| snapshot.public_endpoint == Some(public_address)) => snapshot,
    };
    assert_eq!(hosting.host_port, Some(host_port));
    assert!(!hosting.guest_listening);

    let first_game = UdpSocket::bind(endpoint(0)).await.unwrap();
    let second_game = UdpSocket::bind(endpoint(0)).await.unwrap();
    let first_source = echo_game_packet(&first_game, public_address, &host_game, 1).await;
    let second_source = echo_game_packet(&second_game, public_address, &host_game, 2).await;
    assert_ne!(first_source, second_source);
    assert_eq!(echo_game_packet(&first_game, public_address, &host_game, 3).await, first_source);

    action(&host, LanAction::CloseRoom);
    let closed = wait_for(&host, WAIT, |snapshot| snapshot.room.is_none()).await;
    assert_eq!(closed.public_endpoint, None);
    assert!(!closed.guest_listening);

    tokio::task::spawn_blocking(move || host.stop()).await.unwrap();
    relay_stop.send(()).unwrap();
    timeout(WAIT, relay).await.unwrap().unwrap().unwrap();
}
