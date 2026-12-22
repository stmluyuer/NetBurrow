use base64::{Engine, engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}};
use rustls::{RootCertStore, pki_types::{CertificateDer, ServerName}};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io, net::IpAddr, path::Path};

const SERVER_SCHEMA_VERSION: u32 = 1;
const SETTINGS_SCHEMA_VERSION: u32 = 1;
const FILE_LIMIT: usize = 24 * 1024;
const DER_LIMIT: usize = 12 * 1024;
const INVITE_PREFIX: &str = "nbl1:";
pub const DEFAULT_GAME_PORT: u16 = 29506;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionMode {
    #[default]
    Steam,
    Lan,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanServerConfig {
    pub schema_version: u32,
    pub address: String,
    pub tls_name: String,
    pub certificate_der_base64: String,
}

impl LanServerConfig {
    pub fn from_json(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > FILE_LIMIT {
            return Err(invalid_server());
        }
        let config: Self = serde_json::from_slice(bytes).map_err(|_| invalid_server())?;
        config.roots()?;
        Ok(config)
    }

    pub fn host(&self) -> &str {
        self.address.rsplit_once(':').map_or(self.address.as_str(), |(host, _)| host)
    }

    pub fn fingerprint(&self) -> String {
        let Ok(der) = self.certificate_der() else { return String::new(); };
        Sha256::digest(der)[..4].iter().map(|byte| format!("{byte:02x}")).collect()
    }

    pub fn certificate_change(&self, incoming: &Self) -> Option<(String, String)> {
        let same_address = match (self.endpoint(), incoming.endpoint()) {
            (Some((old_host, old_port)), Some((new_host, new_port))) => {
                old_port == new_port && match (old_host.parse::<IpAddr>(), new_host.parse::<IpAddr>()) {
                    (Ok(old_ip), Ok(new_ip)) => old_ip == new_ip,
                    _ => old_host.trim_end_matches('.').eq_ignore_ascii_case(new_host.trim_end_matches('.')),
                }
            }
            _ => false,
        };
        if same_address && self.certificate_der().ok()? != incoming.certificate_der().ok()? {
            Some((self.fingerprint(), incoming.fingerprint()))
        } else {
            None
        }
    }

    pub(crate) fn endpoint(&self) -> Option<(&str, u16)> {
        let (host, port) = self.address.rsplit_once(':')?;
        let port = port.parse::<u16>().ok().filter(|port| *port != 0)?;
        let host = if let Some(ip) = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')) {
            ip.parse::<std::net::Ipv6Addr>().ok()?;
            ip
        } else {
            let name = ServerName::try_from(host).ok()?;
            if matches!(name, ServerName::IpAddress(_)) && host.contains(':') {
                return None;
            }
            host
        };
        Some((host, port))
    }

    pub(crate) fn certificate_der(&self) -> Result<Vec<u8>, String> {
        if self.certificate_der_base64.len() > FILE_LIMIT {
            return Err(invalid_server());
        }
        let der = STANDARD.decode(&self.certificate_der_base64).map_err(|_| invalid_server())?;
        if der.is_empty() || der.len() > DER_LIMIT {
            return Err(invalid_server());
        }
        Ok(der)
    }

    pub(crate) fn roots(&self) -> Result<RootCertStore, String> {
        if self.schema_version != SERVER_SCHEMA_VERSION
            || self.endpoint().is_none()
            || !matches!(ServerName::try_from(self.tls_name.as_str()), Ok(ServerName::DnsName(_)))
        {
            return Err(invalid_server());
        }
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(self.certificate_der()?)).map_err(|_| invalid_server())?;
        Ok(roots)
    }
}

fn invalid_server() -> String {
    crate::text!("LAN 服务器公开配置无效或版本不支持", "The LAN server configuration is invalid or unsupported").into()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanInvite {
    pub server: LanServerConfig,
    pub group: String,
}

impl LanInvite {
    pub fn encode(&self) -> Result<String, String> {
        self.server.roots()?;
        crate::settings::parse_group(&self.group)?;
        let bytes = serde_json::to_vec(self).map_err(|_| invalid_invite())?;
        Ok(format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
    }

    pub fn decode(text: &str) -> Result<Self, String> {
        let encoded = text.trim().strip_prefix(INVITE_PREFIX).ok_or_else(invalid_invite)?;
        if encoded.len() > FILE_LIMIT * 2 {
            return Err(invalid_invite());
        }
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid_invite())?;
        if bytes.len() > FILE_LIMIT {
            return Err(invalid_invite());
        }
        let mut invite: Self = serde_json::from_slice(&bytes).map_err(|_| invalid_invite())?;
        invite.server.roots()?;
        invite.group = invite.group.trim().to_owned();
        crate::settings::parse_group(&invite.group)?;
        Ok(invite)
    }
}

fn invalid_invite() -> String {
    crate::text!("LAN 邀请无效或版本不支持", "The LAN invitation is invalid or unsupported").into()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanSettings {
    pub schema_version: u32,
    pub mode: ConnectionMode,
    pub server: Option<LanServerConfig>,
    pub group: String,
    pub display_name: String,
    pub preferred_port: u16,
    pub last_guest_port: Option<u16>,
}

impl Default for LanSettings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            mode: ConnectionMode::Steam,
            server: None,
            group: String::new(),
            display_name: String::new(),
            preferred_port: DEFAULT_GAME_PORT,
            last_guest_port: None,
        }
    }
}

fn invalid_settings() -> String {
    crate::text!("LAN 设置文件损坏或版本不支持，已保留原文件", "The LAN settings file is damaged or unsupported. The original file has been kept").into()
}

fn validate_settings(settings: &LanSettings) -> Result<(), String> {
    if settings.schema_version != SETTINGS_SCHEMA_VERSION
        || settings.preferred_port == 0
        || settings.last_guest_port == Some(0)
        || settings.group.len() > 128
        || !valid_name(&settings.display_name)
    {
        return Err(invalid_settings());
    }
    if let Some(server) = &settings.server {
        server.roots().map_err(|_| invalid_settings())?;
    }
    Ok(())
}

pub(crate) fn valid_name(name: &str) -> bool {
    name.chars().count() <= 24 && !name.chars().any(char::is_control)
}

fn read_settings(path: &Path) -> Result<LanSettings, String> {
    use io::Read;
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LanSettings::default()),
        Err(_) => return Err(invalid_settings()),
    };
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT as u64 + 1).read_to_end(&mut bytes).map_err(|_| invalid_settings())?;
    if bytes.len() > FILE_LIMIT {
        return Err(invalid_settings());
    }
    let settings = serde_json::from_slice(&bytes).map_err(|_| invalid_settings())?;
    validate_settings(&settings)?;
    Ok(settings)
}

pub fn load_lan_settings() -> Result<LanSettings, String> {
    read_settings(&crate::config_directory().join("lan-settings.json"))
}

#[cfg(target_os = "macos")]
pub fn read_lan_import(path: &Path) -> Result<LanSettings, String> {
    // 导入源与首次启动不同：文件消失时不能把空的默认配置当作导入成功。
    if !path.is_file() {
        return Err(invalid_settings());
    }
    let settings = read_settings(path)?;
    if settings.server.is_none() {
        return Err(crate::text!("所选文件中没有可导入的 LAN 服务器配置", "The selected file has no LAN server configuration to import.").into());
    }
    if !settings.group.trim().is_empty() {
        crate::settings::parse_group(&settings.group)?;
    }
    Ok(settings)
}

pub fn save_lan_settings(settings: &LanSettings) -> Result<(), String> {
    save_settings_in(&crate::config_directory(), settings)
}

fn save_settings_in(directory: &Path, settings: &LanSettings) -> Result<(), String> {
    validate_settings(settings)?;
    read_settings(&directory.join("lan-settings.json"))?;
    write_settings(directory, settings)
}

/// 只由明确选择“备份并保存”的用户操作调用，不由启动或模式切换触发。
#[cfg(target_os = "macos")]
pub fn repair_lan_settings(settings: &LanSettings) -> Result<(), String> {
    validate_settings(settings)?;
    let directory = crate::config_directory();
    let path = directory.join("lan-settings.json");
    if read_settings(&path).is_ok() {
        return Err(crate::text!("原文件已变化，请重启后再试", "The settings file changed. Restart the app and try again.").into());
    }
    crate::settings::preserve_invalid(&path)?;
    write_settings(&directory, settings)
}

fn write_settings(directory: &Path, settings: &LanSettings) -> Result<(), String> {
    let path = directory.join("lan-settings.json");
    let error = |_| crate::text!("无法保存 LAN 设置", "Cannot save LAN settings").to_owned();
    let bytes = serde_json::to_vec_pretty(settings)
        .map_err(|_| crate::text!("无法保存 LAN 设置", "Cannot save LAN settings").to_owned())?;
    fs::create_dir_all(directory).map_err(error)?;
    #[cfg(target_os = "macos")]
    {
        crate::settings::write_private(&path, &bytes)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let staging = directory.join("lan-settings.new");
        fs::write(&staging, bytes).map_err(error)?;
        fs::rename(staging, path).map_err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_settings_preserve_corrupt_and_unsupported_files() {
        // Windows AppContainer 的 Temp 可以写文件，但拒绝同目录重命名；测试沿用可写的构建目录。
        let executable = std::env::current_exe().unwrap();
        let directory = executable.parent().unwrap().join(format!(
            "netburrow-lan-settings-{}-{:016x}",
            std::process::id(),
            netburrow_protocol::random_epoch().unwrap(),
        ));
        let path = directory.join("lan-settings.json");
        let mut settings = LanSettings { mode: ConnectionMode::Lan, ..LanSettings::default() };
        assert_eq!(read_settings(&path).unwrap().mode, ConnectionMode::Steam);
        save_settings_in(&directory, &settings).unwrap();
        assert_eq!(read_settings(&path).unwrap().mode, ConnectionMode::Lan);
        settings.last_guest_port = Some(29507);
        save_settings_in(&directory, &settings).unwrap();
        assert_eq!(read_settings(&path).unwrap().last_guest_port, Some(29507));
        let unsupported = serde_json::to_vec(&LanSettings { schema_version: 99, ..settings.clone() }).unwrap();
        for invalid in [b"{invalid json".as_slice(), unsupported.as_slice()] {
            fs::write(&path, invalid).unwrap();
            assert!(read_settings(&path).is_err());
            assert!(save_settings_in(&directory, &settings).is_err());
            assert_eq!(fs::read(&path).unwrap(), invalid);
        }
        fs::remove_file(path).unwrap();
        fs::remove_dir(directory).unwrap();
    }
}
