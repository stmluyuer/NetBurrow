//! 只负责邀请、互证、成员事实与 WebRTC 信令，没有游戏转发消息。
//! 仅第一次出示票据时是单向 TLS；此后每一对都要在自己的端点上互验临时证书。
use super::{Identity, SessionId};
use crate::{
    mesh::{Authority, Awake},
    Interface, LocalInvitation,
};
use quinn::{
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, Connection, Endpoint, EndpointConfig, RecvStream, SendStream, TokioRuntime, UdpPoller,
    VarInt,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    RootCertStore,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::watch;

const SERVICE: &str = "room.netburrow.invalid";
const ALPN: &[u8] = b"netburrow-local-room/2";
const MAX_CONTROL: usize = 90 * 1024;
const MAX_HELLO: usize = 12 * 1024;
pub const LEAVE: VarInt = VarInt::from_u32(0x510);

struct RoomSocket {
    gate: Authority,
    awake: Awake,
    inner: Arc<dyn AsyncUdpSocket>,
    nic: Interface,
    stop: watch::Receiver<bool>,
}

impl std::fmt::Debug for RoomSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RoomSocket(…)")
    }
}

impl AsyncUdpSocket for RoomSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
        // 不信任对方的入口地址；连 QUIC 的初始包、应答、重试也要走同一检查。
        let stopped = self.stop.borrow();
        let _commit = self.gate.sending();
        if *stopped
            || !self.gate.open()
            || !self.awake.valid()
            || tx.src_ip.is_some_and(|ip| ip != self.nic.ip)
            || !self.nic.permits_local(tx.destination)
        {
            // 静默废弃这一对的越界包。不能以 socket 错误击穿共用的 QUIC 监听。
            return Ok(());
        }
        match self.inner.try_send(tx) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::HostUnreachable
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotConnected | io::ErrorKind::AddrNotAvailable | io::ErrorKind::BrokenPipe
                ) =>
            {
                // 单一目的地的不可达不能影响他人；明确失效的本地 socket 则交给
                // 房间线程仅在原接口和原端口重建。
                drop(_commit);
                self.gate.close();
                Err(error)
            }
            result => result,
        }
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if !self.gate.open() {
            return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
        }
        if *self.stop.borrow() || !self.awake.valid() {
            return Poll::Pending;
        }
        for _ in 0..8 {
            // 逐个交给 QUIC，避免把同批次越界包连带上交。
            let n = match std::task::ready!(self.inner.poll_recv(cx, &mut bufs[..1], &mut meta[..1])) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::NetworkUnreachable
                            | io::ErrorKind::HostUnreachable
                    ) =>
                {
                    continue
                }
                Err(error) => {
                    self.gate.close();
                    return Poll::Ready(Err(error));
                }
                Ok(n) => n,
            };
            if n == 1
                && meta[0].dst_ip.is_none_or(|ip| ip == self.nic.ip)
                && self.nic.permits_local(meta[0].addr)
                && self.awake.valid()
                && self.gate.open()
                && !*self.stop.borrow()
            {
                return Poll::Ready(Ok(1));
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }
    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    Unreachable,
    Identity,
    Invalid,
    Expired,
    Reserved,
    Full,
    Confidential,
    Version,
}
impl Fault {
    pub fn hint(self) -> String {
        match self {
            Self::Unreachable => crate::text!(
                "邀请入口不可达。请核对网卡和局域网路由，或向在线成员索取新邀请。",
                "Cannot reach the inviter. Check the adapter and local route, or ask an online member for a new invitation."
            ),
            Self::Identity => crate::text!(
                "局域网成员身份冲突或证书不符。保留已确认关系，请向在线成员索取新邀请。",
                "Local member identity conflict or certificate mismatch. Existing links were kept. Ask an online member for a fresh invitation."
            ),
            Self::Expired => crate::text!(
                "局域网邀请已过期或被替换，请向在线成员索取新邀请。",
                "Local invitation expired or replaced. Ask an online member for a new invitation."
            ),
            Self::Reserved => crate::text!(
                "成员暂时失联或离开通知未送达。原席位最多保留 120 秒，稍后可用新邀请重试。",
                "A member is unreachable or their departure was not received. Their seat is held for up to 120 seconds. Retry later with a fresh invitation."
            ),
            Self::Full => crate::text!("局域网房间已满。", "The local room is full."),
            Self::Version => crate::text!(
                "局域网房间协议不匹配，请所有成员使用支持本地邀请的兼容版本。",
                "Incompatible local room protocol. All members need a compatible version with local invitations."
            ),
            Self::Invalid | Self::Confidential => crate::text!(
                "无法建立受保护的本地入口，请检查网卡或重新创建邀请。",
                "Cannot establish a protected local endpoint. Check the adapter or create a new invitation."
            ),
        }.into()
    }
}

pub type Result<T> = std::result::Result<T, Fault>;

fn transport() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_concurrent_bidi_streams(1u32.into())
        .max_concurrent_uni_streams(0u32.into())
        .datagram_receive_buffer_size(None)
        .send_window(256 * 1024)
        .receive_window((256u32 * 1024).into())
        .stream_receive_window((192u32 * 1024).into())
        .max_idle_timeout(Some(VarInt::from_u32(8_000).into()));
    Arc::new(config)
}

pub fn roots(der: &[u8]) -> Result<RootCertStore> {
    if der.is_empty() || der.len() > 2048 {
        return Err(Fault::Identity);
    }
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(der))
        .map_err(|_| Fault::Identity)?;
    Ok(roots)
}

pub struct Keys {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl Keys {
    pub fn new() -> Result<Self> {
        let fresh =
            rcgen::generate_simple_self_signed(vec![SERVICE.into()]).map_err(|_| Fault::Confidential)?;
        Ok(Self {
            certificate: fresh.cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(fresh.signing_key.serialize_der()).into(),
        })
    }

    pub fn public(&self) -> Vec<u8> {
        self.certificate.to_vec()
    }

    pub fn endpoint(
        &self,
        nic: Interface,
        socket: std::net::UdpSocket,
        stop: watch::Receiver<bool>,
        awake: Awake,
        gate: Authority,
    ) -> Result<Endpoint> {
        #[cfg(windows)]
        let inner = quinn::Runtime::wrap_udp_socket(&TokioRuntime, socket).map_err(|_| Fault::Invalid)?;
        #[cfg(target_os = "macos")]
        let inner = nic.quic_socket(socket).map_err(|_| Fault::Invalid)?;
        Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            Some(self.server(None)?),
            Arc::new(RoomSocket {
                gate,
                inner,
                nic,
                stop,
                awake,
            }),
            Arc::new(TokioRuntime),
        )
        .map_err(|_| Fault::Unreachable)
    }

    fn client(&self, peer: &Identity, mutual: bool) -> Result<quinn::ClientConfig> {
        let builder =
            rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|_| Fault::Confidential)?
                .with_root_certificates(roots(&peer.certificate)?);
        let mut tls = if mutual {
            builder
                .with_client_auth_cert(vec![self.certificate.clone()], self.key.clone_key())
                .map_err(|_| Fault::Confidential)?
        } else {
            builder.with_no_client_auth()
        };
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.enable_early_data = false;
        let mut config = quinn::ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(tls).map_err(|_| Fault::Confidential)?,
        ));
        config.transport_config(transport());
        Ok(config)
    }

    fn server(&self, peer: Option<&Identity>) -> Result<quinn::ServerConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| Fault::Confidential)?;
        let auth = if let Some(peer) = peer {
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots(&peer.certificate)?),
                provider,
            )
            .build()
            .map_err(|_| Fault::Identity)?;
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        let mut tls = auth
            .with_single_cert(vec![self.certificate.clone()], self.key.clone_key())
            .map_err(|_| Fault::Confidential)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.max_early_data_size = 0;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(tls).map_err(|_| Fault::Confidential)?,
        ));
        config
            .transport_config(transport())
            .migration(false)
            .max_incoming(16)
            .incoming_buffer_size(32768)
            .incoming_buffer_size_total(262144);
        Ok(config)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Hello {
    Introduce {
        room: [u8; 16],
        to: u64,
        guest: Identity,
        ticket: [u8; 32],
        expires: u64,
        claim: [u8; 16],
    },
    // 只有已知证书的大编号端可以在网卡恢复后提醒对方重新拨号。
    Knock {
        room: [u8; 16],
        from: u64,
        to: u64,
    },
    Pair {
        room: [u8; 16],
        from: u64,
        to: u64,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub name: String,
    pub phase: u8,
    pub sent: u64,
    pub received: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Control {
    // 两端在已互验的 mTLS 会话内明确确认本次申请和双方保有的投递进度。
    // challenge 只作新鲜度与关联标识，认证由 QUIC/TLS 完成。
    Hail {
        room: [u8; 16],
        from: u64,
        to: u64,
        challenge: [u8; 16],
        retained: Option<SessionId>,
        claim: Option<[u8; 16]>,
    },
    Confirm {
        echo: [u8; 16],
        session: SessionId,
    },
    Admitted {
        session: SessionId,
    },
    // clues 只含经本端确认且在线的成员，不含任何入组票据。
    State {
        session: SessionId,
        steam_id: u64,
        epoch: u64,
        status: Status,
        clues: Vec<Identity>,
    },
    Ready {
        steam_id: u64,
        epoch: u64,
        target: u64,
        target_epoch: u64,
    },
    Signal(String),
}

async fn send<T: Serialize>(tx: &mut SendStream, value: &T) -> Result<()> {
    let data = serde_json::to_vec(value).map_err(|_| Fault::Invalid)?;
    if data.len() > MAX_CONTROL {
        return Err(Fault::Invalid);
    }
    tx.write_all(&(data.len() as u32).to_be_bytes())
        .await
        .map_err(|_| Fault::Unreachable)?;
    tx.write_all(&data).await.map_err(|_| Fault::Unreachable)
}

async fn recv<T: DeserializeOwned>(rx: &mut RecvStream, max: usize) -> Result<T> {
    let mut header = [0; 4];
    rx.read_exact(&mut header).await.map_err(|_| Fault::Unreachable)?;
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > max {
        return Err(Fault::Invalid);
    }
    let mut data = vec![0; size];
    rx.read_exact(&mut data).await.map_err(|_| Fault::Unreachable)?;
    serde_json::from_slice(&data).map_err(|_| Fault::Invalid)
}

pub async fn send_control(tx: &mut SendStream, value: &Control) -> Result<()> {
    send(tx, value).await
}
pub async fn recv_control(rx: &mut RecvStream) -> Result<Control> {
    recv(rx, MAX_CONTROL).await
}

pub fn verify_link(conn: &Connection, peer: &Identity) -> Result<()> {
    if conn.remote_address() != peer.endpoint {
        return Err(Fault::Identity);
    }
    let identity = conn.peer_identity().ok_or(Fault::Identity)?;
    let certs = identity
        .downcast_ref::<Vec<CertificateDer<'static>>>()
        .ok_or(Fault::Identity)?;
    if certs.len() != 1 || certs[0].as_ref() != peer.certificate {
        return Err(Fault::Identity);
    }
    Ok(())
}

pub struct Link {
    pub connection: Connection,
    pub tx: SendStream,
    pub rx: RecvStream,
}

impl Link {
    pub async fn reply(&mut self, result: Result<()>) -> Result<()> {
        send(&mut self.tx, &result).await
    }

    pub async fn finish(mut self) {
        if self.tx.finish().is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(800), self.tx.stopped()).await;
        }
    }
}

fn classify(error: quinn::ConnectionError) -> Fault {
    match error {
        quinn::ConnectionError::VersionMismatch => Fault::Version,
        quinn::ConnectionError::TransportError(e) if u64::from(e.code) == 0x178 => Fault::Version,
        quinn::ConnectionError::TransportError(e) if (0x100..=0x1ff).contains(&u64::from(e.code)) => {
            Fault::Identity
        }
        _ => Fault::Unreachable,
    }
}

pub async fn accept(
    incoming: quinn::Incoming,
    keys: Arc<Keys>,
    expected: Option<Identity>,
) -> Result<(Link, Hello)> {
    let conn = incoming
        .accept_with(Arc::new(keys.server(expected.as_ref())?))
        .map_err(classify)?
        .await
        .map_err(classify)?;
    if let Some(peer) = &expected {
        verify_link(&conn, peer)?;
    }
    let (tx, mut rx) = conn.accept_bi().await.map_err(classify)?;
    let hello = recv(&mut rx, MAX_HELLO).await?;
    match (&hello, &expected) {
        (Hello::Introduce { guest, .. }, None) if guest.endpoint == conn.remote_address() => {}
        (Hello::Pair { from, .. } | Hello::Knock { from, .. }, Some(peer)) if *from == peer.id => {}
        _ => return Err(Fault::Identity),
    }
    Ok((
        Link {
            connection: conn,
            tx,
            rx,
        },
        hello,
    ))
}

async fn dial(ep: &Endpoint, keys: &Keys, peer: &Identity, hello: Hello) -> Result<Link> {
    let mutual = !matches!(hello, Hello::Introduce { .. });
    let conn = ep
        .connect_with(keys.client(peer, mutual)?, peer.endpoint, SERVICE)
        .map_err(|_| Fault::Invalid)?
        .await
        .map_err(classify)?;
    verify_link(&conn, peer)?;
    let (mut tx, mut rx) = conn.open_bi().await.map_err(classify)?;
    send(&mut tx, &hello).await?;
    recv::<Result<()>>(&mut rx, MAX_HELLO).await??;
    Ok(Link {
        connection: conn,
        tx,
        rx,
    })
}

pub async fn introduce(
    ep: &Endpoint,
    keys: &Keys,
    guest: &Identity,
    inviter: &Identity,
    invitation: &LocalInvitation,
    claim: [u8; 16],
) -> Result<()> {
    let _ack = dial(
        ep,
        keys,
        inviter,
        Hello::Introduce {
            room: invitation.room,
            to: inviter.id,
            guest: guest.clone(),
            ticket: invitation.ticket,
            expires: invitation.expires,
            claim,
        },
    )
    .await?;
    Ok(())
}

pub async fn knock(ep: &Endpoint, keys: &Keys, own: u64, peer: &Identity, room: [u8; 16]) -> Result<()> {
    dial(
        ep,
        keys,
        peer,
        Hello::Knock {
            room,
            from: own,
            to: peer.id,
        },
    )
    .await?;
    Ok(())
}

pub async fn pair(ep: &Endpoint, keys: &Keys, own: u64, peer: &Identity, room: [u8; 16]) -> Result<Link> {
    dial(
        ep,
        keys,
        peer,
        Hello::Pair {
            room,
            from: own,
            to: peer.id,
        },
    )
    .await
}
