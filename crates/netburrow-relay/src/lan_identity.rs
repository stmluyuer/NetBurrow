use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::SocketAddr,
    path::Path,
    sync::Arc,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use quinn::crypto::rustls::QuicServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};

const CERT_FILE: &str = "lan-cert.der";
const KEY_FILE: &str = "lan-key.der";
const PUBLIC_FILE: &str = "lan-server.json";
const MAX_IDENTITY_FILE: usize = 64 * 1024;

#[derive(serde::Serialize)]
struct PublicServer<'a> {
    schema_version: u32,
    address: &'a str,
    tls_name: &'a str,
    certificate_der_base64: String,
}

/// 显式离线生成一套新的 LAN 身份。先独占创建私钥，任何现有输出都不得覆盖。
pub fn init_lan_identity(directory: &Path, address: &str, tls_name: &str) -> io::Result<()> {
    validate_public_address(address)?;
    if !matches!(ServerName::try_from(tls_name), Ok(ServerName::DnsName(_))) {
        return Err(invalid("LAN TLS name must be a DNS name"));
    }
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec![tls_name.to_owned()])
            .map_err(|_| io::Error::other("cannot generate LAN TLS identity"))?;
    let public = serde_json::to_vec_pretty(&PublicServer {
        schema_version: 1,
        address,
        tls_name,
        certificate_der_base64: STANDARD.encode(cert.der().as_ref()),
    })
    .map_err(|_| io::Error::other("cannot encode public LAN server configuration"))?;
    let private = signing_key.serialize_der();
    fs::create_dir_all(directory)?;
    let outputs = [
        (directory.join(KEY_FILE), private.as_slice(), true),
        (directory.join(CERT_FILE), cert.der().as_ref(), false),
        (directory.join(PUBLIC_FILE), public.as_slice(), false),
    ];
    let mut created = Vec::new();
    let result = (|| -> io::Result<()> {
        for (path, contents, private) in &outputs {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            if *private {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            #[cfg(not(unix))]
            let _ = private;
            let mut file = options.open(path).map_err(|error| {
                let message = if error.kind() == io::ErrorKind::AlreadyExists {
                    "LAN identity outputs already exist"
                } else {
                    "cannot create LAN identity files"
                };
                io::Error::new(error.kind(), message)
            })?;
            created.push(path);
            file.write_all(contents)?;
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

pub(crate) fn load(cert: &Path, key: &Path) -> io::Result<QuicServerConfig> {
    let cert = CertificateDer::from(read_identity(cert, "LAN certificate")?);
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(read_identity(key, "LAN private key")?));
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|_| invalid("cannot configure LAN TLS 1.3"))?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .map_err(|_| invalid("invalid or mismatched LAN certificate and private key"))?;
    tls.alpn_protocols = vec![netburrow_protocol::lan::ALPN.to_vec()];
    tls.max_early_data_size = 0;
    QuicServerConfig::try_from(tls).map_err(|_| invalid("cannot configure LAN QUIC TLS"))
}

fn read_identity(path: &Path, description: &str) -> io::Result<Vec<u8>> {
    let read = || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take((MAX_IDENTITY_FILE + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > MAX_IDENTITY_FILE {
            return Err(invalid("invalid identity size"));
        }
        Ok(bytes)
    };
    read().map_err(|error| io::Error::new(error.kind(), format!("cannot read {description} DER")))
}

fn validate_public_address(address: &str) -> io::Result<()> {
    if address.len() > 261 {
        return Err(invalid("invalid public LAN address"));
    }
    if let Ok(socket) = address.parse::<SocketAddr>() {
        if socket.port() != 0 && !socket.ip().is_unspecified() {
            return Ok(());
        }
        return Err(invalid("invalid public LAN address"));
    }
    if let Some((host, port)) = address.rsplit_once(':') {
        if matches!(ServerName::try_from(host), Ok(ServerName::DnsName(_)))
            && port.parse::<u16>().is_ok_and(|port| port != 0)
        {
            return Ok(());
        }
    }
    Err(invalid("public LAN address must be HOST:PORT"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
