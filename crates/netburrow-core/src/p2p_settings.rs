//! 原版入口的可公开信任、一次性本地邀请和用户授权互不替代。
//! 邀请仅在内存中使用；直连偏好文件不再保存一份组码或网卡地址。
use crate::{Interface, Settings, settings::parse_group, text as tr};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, ServerName},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt, fs,
    io::{self, Read},
    net::SocketAddr,
    time::{SystemTime, UNIX_EPOCH},
};

pub const LOCAL_PREFIX: &str = "nbp1:";
pub const TRUST_PREFIX: &str = "nbt1:";
pub const CONFIG_LIMIT: usize = 32 * 1024;
const INVITATION_LIMIT: usize = 6144;
const SETTINGS_LIMIT: usize = 64 * 1024;
const PREFS: &str = "steam-routes-v1.json";

pub fn misplaced(input: &str) -> Option<&'static str> {
    let text = input.trim().trim_start_matches('\u{feff}').trim_start().to_ascii_lowercase();
    misplaced_lower(&text)
}

fn misplaced_lower(input: &str) -> Option<&'static str> {
    if input.starts_with(LOCAL_PREFIX) {
        Some(tr!(
            "这是本地邀请。请选择「原版联机 → 仅局域网 → 加入」。",
            "This is a local invitation. Choose Original → Local only → Join."
        ))
    } else if input.starts_with("nbl1:") {
        Some(tr!(
            "这是 Isaac LAN 房主授权。请到「LAN 扩展 → 设置」导入。",
            "Import this Isaac LAN host invitation under LAN extension → Settings."
        ))
    } else if input.starts_with(TRUST_PREFIX) {
        Some(tr!(
            "这是可信入口配置，不是组码。请到「在线组队」导入。",
            "Import this trusted configuration under Online. It is not a group code."
        ))
    } else if ["nbp", "nbl", "nbt"].iter().any(|prefix| {
        input.strip_prefix(*prefix).is_some_and(|rest| {
            let version = rest.bytes().take_while(u8::is_ascii_digit).count();
            version > 0 && rest[version..].starts_with(':')
        })
    }) {
        Some(tr!(
            "此邀请或配置的版本不兼容，请核对 NetBurrow 版本及入口。",
            "Unsupported invitation or configuration. Check the NetBurrow version and entry."
        ))
    } else {
        None
    }
}

/// 显示名会被发送给同组成员，地址还可能参与 DNS。不能把误粘凭据
/// （包括被旧界面截到 24 字符的前缀）当成普通名字或主机名。
pub fn profile_code(input: &str) -> Option<&'static str> {
    let lower = input.to_ascii_lowercase();
    if lower.contains("nb1-") {
        return Some(tr!("这是组码，请填写在「在线组队」的联机组栏。", "This is a group code. Enter it under Online → Group."));
    }
    for (index, _) in lower.match_indices("nb") {
        if let Some(hint) = misplaced_lower(&lower[index..]) {
            return Some(hint);
        }
    }
    None
}

mod der {
    use super::*;
    pub(super) fn serialize<S: serde::Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }
    pub(super) fn deserialize<'a, D: serde::Deserializer<'a>>(d: D) -> Result<Vec<u8>, D::Error> {
        URL_SAFE_NO_PAD.decode(String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

fn unicast(addr: &SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr {
        SocketAddr::V4(a) => {
            let ip = a.ip();
            !ip.is_loopback() && (1..224).contains(&ip.octets()[0])
        }
        SocketAddr::V6(a) => {
            let ip = a.ip();
            a.scope_id() == 0
                && a.flowinfo() == 0
                && !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_unicast_link_local()
                && ip.to_ipv4().is_none()
        }
    }
}

fn valid_root(bytes: &[u8], limit: usize) -> bool {
    !bytes.is_empty() && bytes.len() <= limit && RootCertStore::empty().add(CertificateDer::from(bytes)).is_ok()
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalInvitation {
    pub room: [u8; 16],
    pub member: u64,
    pub endpoint: SocketAddr,
    pub expires: u64,
    #[serde(with = "der")]
    pub certificate: Vec<u8>,
    pub ticket: [u8; 32],
}

impl fmt::Debug for LocalInvitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LocalInvitation(<private>)")
    }
}

fn invalid_invite() -> String {
    tr!(
        "本地邀请不完整或已损坏。请向房内成员索取完整的 nbp1: 邀请。",
        "Invalid local invitation. Ask a room member for the complete nbp1: invitation."
    )
    .into()
}

impl LocalInvitation {
    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        let Some(encoded) = input.strip_prefix(LOCAL_PREFIX) else {
            if input.starts_with("NB1-") {
                return Err(tr!(
                    "NB1- 组码请在「在线组队」填写。本地房间只接受 nbp1: 邀请。",
                    "Enter NB1- codes under Online. Local rooms accept only nbp1: invitations."
                )
                .into());
            }
            return Err(misplaced(input).map(str::to_owned).unwrap_or_else(invalid_invite));
        };
        if encoded.len() > INVITATION_LIMIT {
            return Err(invalid_invite());
        }
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid_invite())?;
        let invite: Self = serde_json::from_slice(&bytes).map_err(|_| invalid_invite())?;
        invite.validate()?;
        Ok(invite)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.member == 0
            || self.room == [0; 16]
            || self.ticket == [0; 32]
            || !unicast(&self.endpoint)
            || !valid_root(&self.certificate, 2048)
        {
            return Err(invalid_invite());
        }
        if !crate::direct::local_address(self.endpoint.ip()) {
            return Err(tr!("本地邀请只能使用物理局域网或 VPN 的合规私网地址。",
                "Local invitations require an eligible private LAN or VPN address.").into());
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| invalid_invite())?.as_secs();
        if self.expires <= now {
            return Err(tr!(
                "邀请已过期，请向在线成员索取新邀请。",
                "Invitation expired. Ask a connected member for a new one."
            )
            .into());
        }
        if self.expires > now.saturating_add(3900) {
            return Err(invalid_invite());
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<String, String> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| invalid_invite())?;
        Ok(format!("{LOCAL_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedServer {
    pub address: String,
    pub name: String,
    #[serde(with = "der")]
    pub certificate: Vec<u8>,
    /// 使用 CA 时额外固定服务证书。未提供时，入口须出示上面的证书本身。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
    #[serde(default)]
    pub stun: Vec<SocketAddr>,
}

impl fmt::Debug for TrustedServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TrustedServer(<private>)")
    }
}

fn invalid_server() -> String {
    tr!("无法读取可信入口，请向管理员核对地址、服务名、公开证书和 STUN 配置。", "Invalid trusted configuration. Ask the administrator to check the address, service name, certificate and STUN settings.").into()
}

impl TrustedServer {
    pub fn parse(input: &str) -> Result<Self, String> {
        if input.len() > CONFIG_LIMIT {
            return Err(invalid_server());
        }
        let input = input.trim().trim_start_matches('\u{feff}').trim_start();
        let bytes = if let Some(data) = input.strip_prefix(TRUST_PREFIX) {
            URL_SAFE_NO_PAD.decode(data).map_err(|_| invalid_server())?
        } else if input.starts_with('{') {
            input.as_bytes().to_vec()
        } else if input.starts_with("NB1-") {
            return Err(tr!(
                "请把组码粘贴到联机组栏，此处只导入管理员提供的可信入口。",
                "Paste the group code in Group. This field accepts only the administrator's trusted configuration."
            )
            .into());
        } else {
            return Err(misplaced(input).map(str::to_owned).unwrap_or_else(invalid_server));
        };
        let server: Self = serde_json::from_slice(&bytes).map_err(|_| invalid_server())?;
        server.validate()?;
        Ok(server)
    }

    pub fn validate(&self) -> Result<(), String> {
        let (host, port) = self.address.rsplit_once(':').ok_or_else(invalid_server)?;
        let valid_host = if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            ip.parse::<std::net::Ipv6Addr>().is_ok()
        } else {
            !host.contains(':') && ServerName::try_from(host).is_ok()
        };
        if !valid_host
            || self.address.len() > 260
            || profile_code(host).is_some() || profile_code(&self.name).is_some()
            || !port.bytes().all(|c| c.is_ascii_digit())
            || !port.parse::<u16>().is_ok_and(|n| n > 0)
            || ServerName::try_from(self.name.as_str()).is_err()
            || self.leaf.as_deref().is_some_and(|hash| {
                hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            || self.stun.len() > 8
            || !self.stun.iter().all(unicast)
            || !valid_root(&self.certificate, 12 * 1024)
        {
            return Err(invalid_server());
        }
        Ok(())
    }

    pub fn fingerprint(&self) -> String {
        hex(Sha256::digest(&self.certificate).as_slice())
    }

    // 更换预期名称、证书或 STUN 都必须重新确认。序列化的是已解析结构而不是输入的文本排版。
    fn identity(&self) -> Result<[u8; 32], String> {
        Ok(Sha256::digest(serde_json::to_vec(self).map_err(|_| invalid_server())?).into())
    }

    /// 旧客户端会拒绝含 '/' 的服务器地址，不能把同名安全记录误用在明文连接上。
    pub fn history_key(&self) -> Result<String, String> {
        Ok(format!("tls://{}#{}", self.address, hex(&self.identity()?)))
    }

    pub fn remember_join(&self, settings: &mut Settings) -> Result<(), String> {
        let mut next = settings.clone();
        next.server = self.history_key()?;
        next.remember_connection();
        crate::settings::save_secure_history(&next)?;
        settings.recent_connections = next.recent_connections;
        Ok(())
    }

    fn scope(&self, group: &str) -> Result<String, String> {
        let mut digest = Sha256::new();
        digest.update(b"NetBurrow/steam-route/1");
        digest.update(self.identity()?);
        digest.update(parse_group(group)?);
        Ok(hex(digest.finalize().as_slice()))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn adapter_key(interface: &Interface) -> String {
    let mut digest = Sha256::new();
    digest.update(interface.id.to_le_bytes());
    digest.update(interface.index.to_le_bytes());
    digest.update(interface.ip.to_string().as_bytes());
    hex(digest.finalize().as_slice())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    scope: String,
    // “全部可用网卡”也要明确编码；缺失或损坏的限制不能退回到默认范围。
    adapter: String,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    #[default]
    Choose,
    Legacy,
    Trusted,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preferences {
    version: u8,
    pub entry: Entry,
    pub server: Option<TrustedServer>,
    grants: Vec<Grant>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self { version: 1, entry: Entry::Choose, server: None, grants: Vec::new() }
    }
}

impl Preferences {
    pub fn replace_server(&mut self, server: TrustedServer) {
        if self.server.as_ref() != Some(&server) {
            // 更换信任再换回来，也不应无提示恢复换证前的许可。
            self.grants.clear();
        }
        self.server = Some(server);
    }

    pub fn load() -> Result<Self, String> {
        let invalid = tr!("无法读取直连偏好，未允许公开地址。请重新选择入口并核对配置。", "Could not load direct preferences. Address sharing is off. Select an entry and review its configuration.").to_owned();
        let file = match fs::File::open(crate::config_directory().join(PREFS)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(invalid),
        };
        let mut bytes = Vec::new();
        file.take(SETTINGS_LIMIT as u64 + 1).read_to_end(&mut bytes).map_err(|_| invalid.clone())?;
        if bytes.len() > SETTINGS_LIMIT {
            return Err(invalid);
        }
        let prefs: Self = serde_json::from_slice(&bytes).map_err(|_| invalid.clone())?;
        let invalid_key = |s: &str| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit());
        if prefs.version != 1
            || prefs.grants.len() > 32
            || prefs.grants.iter().enumerate().any(|(i, grant)| {
                invalid_key(&grant.scope)
                    || (grant.adapter != "all" && invalid_key(&grant.adapter))
                    || prefs.grants[..i].iter().any(|other| other.scope == grant.scope)
            })
            || prefs.server.as_ref().is_some_and(|s| s.validate().is_err())
            || (prefs.entry == Entry::Trusted && prefs.server.is_none())
        {
            return Err(invalid);
        }
        Ok(prefs)
    }

    pub fn save(&self) -> Result<(), String> {
        let directory = crate::config_directory();
        let failed = tr!(
            "未能保存联机入口或直连偏好。下次启动仍以原文件为准。",
            "Could not save the entry or direct preferences. The old file still applies at next launch."
        );
        let bytes = serde_json::to_vec_pretty(self).map_err(|_| failed)?;
        fs::create_dir_all(&directory).map_err(|_| failed)?;
        #[cfg(target_os = "macos")]
        { crate::settings::write_private(&directory.join(PREFS), &bytes).map_err(|_| failed.into()) }
        #[cfg(windows)]
        {
            use std::io::Write;
            let staging = directory.join("steam-routes-v1.new");
            let mut file = fs::File::create(&staging).map_err(|_| failed)?;
            file.write_all(&bytes).and_then(|_| file.sync_all()).map_err(|_| failed)?;
            drop(file);
            fs::rename(staging, directory.join(PREFS)).map_err(|_| failed.into())
        }
    }

    pub fn smart(&self, group: &str, interface: Option<&Interface>) -> bool {
        self.entry == Entry::Trusted
            && self
                .server
                .as_ref()
                .and_then(|s| s.scope(group).ok())
                .and_then(|scope| self.grants.iter().find(|g| g.scope == scope))
                .is_some_and(|grant| grant.adapter == interface.map_or_else(|| "all".to_owned(), adapter_key))
    }

    pub fn set_smart(&mut self, group: &str, interface: Option<&Interface>, enabled: bool) -> Result<(), String> {
        let server = self.server.as_ref().ok_or_else(invalid_server)?;
        let scope = server.scope(group)?;
        // 每个组最多一个范围；换过网卡后撤销，旧的“全部”许可也不能在下次启动时复活。
        self.grants.retain(|old| old.scope != scope);
        if enabled {
            self.grants.insert(0, Grant { scope, adapter: interface.map_or_else(|| "all".into(), adapter_key) });
            self.grants.truncate(32);
        }
        Ok(())
    }
}
