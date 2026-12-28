//! 唯一的可信 TCP 开口。白名单检查、首次加入、交接、续接和重新入组均先验证 TLS。
use super::{Fault, Frame, Result, Session};
use crate::TrustedServer;
use netburrow_protocol::{Group, MAX_FRAME, Message, decode, encode, online::ALPN};
use rustls::pki_types::{CertificateDer, ServerName};
use sha2::{Digest, Sha256};
use std::{io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;

#[path = "../../../netburrow-protocol/transport/steam_io.rs"]
mod steam_io;

pub(super) type Stream = steam_io::Stream;
const IO_TIMEOUT: Duration = Duration::from_secs(6);

impl From<io::Error> for Fault {
    fn from(_: io::Error) -> Self {
        Self::Network
    }
}

async fn secure(server: &TrustedServer) -> Result<Stream> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(server.certificate.clone())).map_err(|_| Fault::Identity)?;
    let mut tls =
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| Fault::Identity)?
            .with_root_certificates(roots)
            .with_no_client_auth();
    tls.enable_early_data = false;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let name = ServerName::try_from(server.name.clone()).map_err(|_| Fault::Identity)?;
    let tcp = timeout(IO_TIMEOUT, TcpStream::connect(&server.address)).await.map_err(|_| Fault::Network)??;
    tcp.set_nodelay(true)?;
    let wire = steam_io::Wire::handshake(tcp);
    let socket = timeout(IO_TIMEOUT, TlsConnector::from(Arc::new(tls)).connect(name, wire))
        .await
        .map_err(|_| Fault::Network)?
        .map_err(|e| if e.kind() == io::ErrorKind::InvalidData { Fault::Identity } else { Fault::Network })?;
    if socket.get_ref().1.alpn_protocol() != Some(ALPN) {
        return Err(Fault::Protocol);
    }
    // 在标准链、名称与有效期校验之后再固定叶子。证书轮换必须重新导入并重新确认许可。
    let leaf =
        socket.get_ref().1.peer_certificates().and_then(|chain| chain.first()).ok_or(Fault::Identity)?.as_ref();
    let pinned = match &server.leaf {
        None => leaf == server.certificate.as_slice(),
        Some(pin) => Sha256::digest(leaf).iter().map(|b| format!("{b:02x}")).collect::<String>() == *pin,
    };
    if !pinned {
        return Err(Fault::Identity);
    }
    Ok(Stream::authenticated(socket))
}

pub(super) async fn read(socket: &mut (impl AsyncRead + Unpin)) -> Result<Message> {
    let n = socket.read_u32().await? as usize;
    if !(5..=MAX_FRAME - 4).contains(&n) {
        return Err(Fault::Protocol);
    }
    let mut body = vec![0; n];
    socket.read_exact(&mut body).await?;
    decode(&body).map_err(|_| Fault::Protocol)
}

pub(super) async fn write(socket: &mut (impl AsyncWrite + Unpin), message: &Message) -> Result<usize> {
    let bytes = encode(message).map_err(|_| Fault::Protocol)?;
    timeout(IO_TIMEOUT, async {
        socket.write_all(&bytes).await?;
        socket.flush().await?;
        Ok(bytes.len())
    })
    .await
    .map_err(|_| Fault::Network)?
}

async fn reply(socket: &mut Stream) -> Result<Message> {
    match timeout(IO_TIMEOUT, read(socket)).await.map_err(|_| Fault::Network)?? {
        Message::Error(reason) => Err(Fault::response(&reason)),
        message => Ok(message),
    }
}

pub(super) async fn check(server: &TrustedServer, group: Group) -> Result<()> {
    let mut stream = secure(server).await?;
    write(&mut stream, &Message::Online(Frame::Check(group))).await?;
    match reply(&mut stream).await? {
        Message::Online(Frame::Verified { .. }) => Ok(()),
        _ => Err(Fault::Protocol),
    }
}

pub(super) async fn join(server: &TrustedServer, group: Group) -> Result<(Stream, Session)> {
    let mut stream = secure(server).await?;
    write(&mut stream, &Message::Join { group }).await?;
    let Message::Online(Frame::Accepted { own, key, direct }) = reply(&mut stream).await? else {
        return Err(Fault::Protocol);
    };
    let Message::Online(Frame::Current(roster)) = reply(&mut stream).await? else {
        return Err(Fault::Protocol);
    };
    let session = Session::new(own, key, direct, roster)?;
    Ok((stream, session))
}

pub(super) async fn resume(
    server: &TrustedServer,
    session: &Session,
    received: u64,
) -> Result<(Stream, Session, u64)> {
    let mut stream = secure(server).await?;
    let client_id = session.own;
    write(&mut stream, &Message::Resume { client_id, key: session.key, received }).await?;
    let mut response = reply(&mut stream).await?;
    if let Message::Ping(challenge) = response {
        write(&mut stream, &Message::Pong(challenge)).await?;
        response = reply(&mut stream).await?;
    }
    let Message::Resumed { client_id, received } = response else { return Err(Fault::Protocol) };
    let Message::Online(Frame::Current(roster)) = reply(&mut stream).await? else {
        return Err(Fault::Protocol);
    };
    if client_id != session.own || roster.serial < session.roster.serial {
        return Err(Fault::Protocol);
    }
    let restored = Session::new(client_id, session.key, session.direct, roster)?;
    if restored.me().connection <= session.me().connection {
        return Err(Fault::Protocol);
    }
    Ok((stream, restored, received))
}
