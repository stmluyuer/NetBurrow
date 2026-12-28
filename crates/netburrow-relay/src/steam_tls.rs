//! 网管显式配置后才启用的原版 TLS 入口。与 Isaac LAN 不共享证书或协议。
use crate::{Config, LanConfig, invalid};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use netburrow_protocol::online::ALPN;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

pub struct SteamTlsConfig {
    pub bind: SocketAddr,
    pub cert: PathBuf,
    /// 只放中间证书，按离叶子证书从近到远排序。
    pub chain: Vec<PathBuf>,
    pub key: PathBuf,
    pub direct: bool,
}

pub(super) struct Listener {
    pub socket: TcpListener,
    pub acceptor: TlsAcceptor,
    pub direct: bool,
}

impl SteamTlsConfig {
    pub fn validate(&self, original: &Config, lan: Option<&LanConfig>) -> io::Result<()> {
        self.acceptor(original, lan).map(drop)
    }

    pub(super) async fn listen(&self, original: &Config, lan: Option<&LanConfig>) -> io::Result<Listener> {
        let acceptor = self.acceptor(original, lan)?;
        let socket = TcpListener::bind(self.bind).await?;
        Ok(Listener { socket, acceptor, direct: self.direct })
    }

    fn acceptor(&self, original: &Config, lan: Option<&LanConfig>) -> io::Result<TlsAcceptor> {
        original.validate()?;
        crate::coordination::Transients::validate(original, self.direct)?;
        if self.bind.port() == 0
            || self.bind.port() == original.bind.port()
            || lan.is_some_and(|l| {
                self.bind.port() == l.bind.port()
                    || l.public.as_ref().is_some_and(|p| p.bind.port() == self.bind.port())
            })
        {
            return Err(invalid("Steam TLS needs a separate nonzero port"));
        }
        if self.chain.len() > 6 {
            return Err(invalid("too many Steam intermediate certificates"));
        }
        let cert = read_der(&self.cert)?;
        let key = read_der(&self.key)?;
        if let Some(lan) = lan {
            if read_der(&lan.cert)? == cert || read_der(&lan.key)? == key {
                return Err(invalid("Steam TLS and LAN must use separate identities"));
            }
        }
        let mut chain = vec![CertificateDer::from(cert)];
        for intermediate in &self.chain {
            let cert = CertificateDer::from(read_der(intermediate)?);
            // 拒绝打不开或并非 DER 证书的链文件，不等到握手再静默忽略。
            let mut check = rustls::RootCertStore::empty();
            check.add(cert.clone()).map_err(|_| invalid("invalid Steam intermediate certificate"))?;
            chain.push(cert);
        }
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key));
        let mut tls =
            rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|_| invalid("cannot configure Steam TLS 1.3"))?
                .with_no_client_auth()
                .with_single_cert(chain, key)
                .map_err(|_| invalid("invalid Steam TLS certificate or mismatched key"))?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.max_early_data_size = 0;
        Ok(TlsAcceptor::from(Arc::new(tls)))
    }
}

fn read_der(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(65537).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > 65536 {
        return Err(invalid("invalid identity size"));
    }
    Ok(bytes)
}

#[derive(serde::Serialize)]
struct PublicConfig<'a> {
    address: &'a str,
    name: &'a str,
    certificate: String,
    stun: &'a [SocketAddr],
}

/// 只由管理员显式调用。本地独占创建，公有配置与私钥分开，绝不读取运行中服务的密钥。
pub fn init_steam_identity(directory: &Path, address: &str, name: &str, stun: &[SocketAddr]) -> io::Result<()> {
    if name.len() > 253 || !matches!(ServerName::try_from(name), Ok(ServerName::DnsName(_))) {
        return Err(invalid("Steam TLS name must be a DNS name"));
    }
    let usable = |s: &SocketAddr| {
        s.port() != 0
            && !s.ip().is_unspecified()
            && !s.ip().is_multicast()
            && !matches!(s, SocketAddr::V6(s) if s.scope_id() != 0)
    };
    let valid = match address.parse::<SocketAddr>() {
        Ok(s) => usable(&s),
        Err(_) => address.rsplit_once(':').is_some_and(|(host, port)| {
            matches!(ServerName::try_from(host), Ok(ServerName::DnsName(_)))
                && port.parse::<u16>().is_ok_and(|n| n != 0)
        }),
    };
    if !valid || address.len() > 260 {
        return Err(invalid("invalid public Steam TLS address"));
    }
    let stun_ok = |addr: &SocketAddr| {
        usable(addr)
            && !addr.ip().is_loopback()
            && match addr {
                SocketAddr::V4(s) => (1..224).contains(&s.ip().octets()[0]),
                SocketAddr::V6(s) => !s.ip().is_unicast_link_local() && s.ip().to_ipv4().is_none(),
            }
    };
    if stun.len() > 8 || !stun.iter().all(stun_ok) {
        return Err(invalid("supply at most eight numeric STUN endpoints"));
    }
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec![name.to_owned()])
            .map_err(|_| io::Error::other("cannot generate Steam TLS identity"))?;
    let json = serde_json::to_vec(&PublicConfig {
        address,
        name,
        certificate: URL_SAFE_NO_PAD.encode(cert.der().as_ref()),
        stun,
    })
    .map_err(|_| invalid("cannot encode Steam public configuration"))?;
    let public = format!("nbt1:{}\n", URL_SAFE_NO_PAD.encode(&json));
    let private = signing_key.serialize_der();
    fs::create_dir_all(directory)?;
    let mut created = Vec::new();
    let result = (|| -> io::Result<()> {
        for (name, bytes) in [
            ("steam-key.der", private.as_slice()),
            ("steam-cert.der", cert.der().as_ref()),
            ("steam-server.txt", public.as_bytes()),
        ] {
            let path = directory.join(name);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(if name == "steam-key.der" { 0o600 } else { 0o644 });
            }
            let mut file = options.open(&path)?;
            created.push(path);
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        for path in created {
            let _ = fs::remove_file(path);
        }
    }
    result
}
