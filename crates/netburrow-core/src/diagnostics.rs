//! 本地滚动日志。Hook、注入器直接复用这个文件；原版客户端的异步队列单独放在 client_log。
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
static COMPONENT: OnceLock<&'static str> = OnceLock::new();
static WRITE_LOCK: Mutex<()> = Mutex::new(());
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);
const LIMIT: u64 = 2 * 1024 * 1024;

#[cfg(target_os = "macos")]
pub fn directory() -> PathBuf {
    std::env::home_dir().unwrap_or_else(std::env::temp_dir).join("Library/Logs/NetBurrow")
}

#[cfg(not(target_os = "macos"))]
pub fn directory() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("NetBurrow")
        .join("logs")
}
pub fn init(component: &'static str) {
    let _ = COMPONENT.set(component);
    record(
        "INFO",
        "session",
        &format!(
            "started version={} pid={}",
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        ),
    );
}
pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().unwrap_or_else(|p| p.into_inner()).clone()
}
pub(crate) fn set_error(message: String) {
    *LAST_ERROR.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
}
pub fn record(level: &str, event: &str, message: &str) {
    record_batch(level, std::iter::once((event, message)));
}

/// Append a bounded caller-owned snapshot with one file open, retaining per-line cleaning.
pub fn record_batch<'a>(level: &str, records: impl IntoIterator<Item = (&'a str, &'a str)>) {
    record_batch_at(Stamp::now(), level, records);
}

pub(crate) fn record_batch_at<'a>(
    stamp: Stamp,
    level: &str,
    records: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Duration {
    let Some(component) = COMPONENT.get() else {
        return Duration::ZERO;
    };
    let stamp = stamp.format();
    let mut lines = String::new();
    for (event, message) in records {
        lines.push_str(&format!(
            "{stamp} [{level}] pid={} {event}: {}\n",
            std::process::id(),
            clean(message)
        ));
    }
    write_log(&format!("{component}.log"), lines.as_bytes(), LIMIT)
}
pub(crate) fn network_history_at(stamp: Stamp, lines: &[String]) -> Duration {
    // A separate bounded file keeps per-second evidence out of the verbose client log.
    let stamp = stamp.format();
    let mut text = String::new();
    for line in lines {
        text.push_str(&format!("{stamp} pid={} {}\n", std::process::id(), clean(line)));
    }
    write_log("network.log", text.as_bytes(), 8 * 1024 * 1024)
}

fn write_log(file: &str, bytes: &[u8], limit: u64) -> Duration {
    // 只串行化文件操作；此耗时包含等待其他写入、打开文件和轮转，不含排队与格式化。
    let start = Instant::now();
    let result = {
        let _lock = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        append(&directory().join(file), bytes, limit)
    };
    let elapsed = start.elapsed();
    if let Err(error) = result {
        set_error(if file == "network.log" {
            format!("Cannot write network log: {error}")
        } else {
            error.to_string()
        });
    }
    elapsed
}
fn append(path: &Path, bytes: &[u8], limit: u64) -> io::Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    if fs::metadata(path).map(|m| m.len()).unwrap_or(0) + bytes.len() as u64 > limit {
        let previous = path.with_extension("previous.log");
        if previous.exists() {
            fs::remove_file(&previous)?;
        }
        fs::rename(path, previous)?;
    }
    let mut options = OpenOptions::new();
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .create(true)
        .append(true)
        .open(path)?
        .write_all(bytes)
}
fn clean(text: &str) -> String {
    // 先在落盘前过滤，再由报告入口按本次配置过滤旧日志中的额外敏感值。
    let mut text = redact(&text.replace(['\r', '\n', '\t'], " "), &[], true);
    #[cfg(target_os = "macos")]
    let variables = ["HOME"];
    #[cfg(not(target_os = "macos"))]
    let variables = ["USERPROFILE", "LOCALAPPDATA"];
    for variable in variables {
        if let Ok(home) = std::env::var(variable) {
            if !home.is_empty() {
                text = text.replace(&home, "[local-user]");
            }
        }
    }
    text.chars().take(2048).collect()
}

// Hook 和注入器直接编入本文件，不能引用桌面端的设置、报告或语言模块。
pub(crate) fn redact(text: &str, secrets: &[String], english: bool) -> String {
    let label = |zh: &'static str, en: &'static str| if english { en } else { zh };
    text.lines()
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            if [
                "token",
                "password",
                "secret",
                "nonce",
                "authorization",
                "cookie",
                "credential",
                "nbl1:",
                "nbt1:",
                "nbp1:",
                "candidate:",
                "a=ice-",
                "a=fingerprint:",
                "stun:",
                "tls://",
                "private key",
            ]
            .iter()
            .any(|key| lower.contains(key))
            {
                return label("[疑似凭据的日志行已省略]", "[Log line with possible credentials omitted]").to_owned();
            }
            // 旧日志可能仍包含网络库的地址。只检查形似地址的字段，保留普通延迟和计数。
            if line.split(|c: char| !c.is_ascii_hexdigit() && !matches!(c, '.' | ':' | '[' | ']'))
                .filter(|part| part.matches('.').count() >= 3 || part.matches(':').count() >= 2)
                .any(|part| part.parse::<std::net::SocketAddr>().is_ok()
                    || part.trim_matches(['[', ']', '.']).parse::<std::net::IpAddr>().is_ok())
            {
                return label("[含网络地址的日志行已省略]", "[Log line with network address omitted]").to_owned();
            }
            let local_path = lower.starts_with('/') || lower.contains("/users/")
                || lower.contains("/volumes/") || lower.contains("/private/")
                || lower.contains("/applications/") || lower.contains("/library/")
                || lower.contains("/tmp/") || lower.contains("/var/")
                || lower.contains("/home/") || lower.contains("/drive_c/");
            if local_path || line.as_bytes().windows(3).any(|part| {
                part[0].is_ascii_alphabetic() && part[1] == b':' && matches!(part[2], b'\\' | b'/')
            }) || line.contains("\\\\")
            {
                return label("[包含本机路径的日志行已省略]", "[Log line containing a local path omitted]").to_owned();
            }
            let mut line = line.to_owned();
            for secret in secrets {
                line = line.replace(secret, label("[已隐藏]", "[Redacted]"));
            }
            while let Some(start) = line.to_ascii_uppercase().find("NB1-") {
                let end = line[start..]
                    .find(char::is_whitespace)
                    .map_or(line.len(), |end| start + end);
                line.replace_range(start..end, label("[组码已隐藏]", "[Group code redacted]"));
            }
            // Covers raw group keys, nonces/tokens and decimal Steam IDs even from older logs.
            let mut output = String::new();
            let mut run = String::new();
            let flush = |run: &mut String, output: &mut String| {
                if run.len() >= 32 || (run.len() >= 15 && run.bytes().all(|b| b.is_ascii_digit())) {
                    output.push_str(label("[标识符已隐藏]", "[Identifier redacted]"));
                } else {
                    output.push_str(run);
                }
                run.clear();
            };
            for character in line.chars() {
                if character.is_ascii_hexdigit() {
                    run.push(character);
                } else {
                    flush(&mut run, &mut output);
                    output.push(character);
                }
            }
            flush(&mut run, &mut output);
            output
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 事件发生时取本地时间，避免队列积压或跨时区切换改变现场时间。
pub(crate) struct Stamp {
    #[cfg(windows)]
    local: [u16; 7],
    #[cfg(not(windows))]
    unix: Duration,
}

impl Stamp {
    pub(crate) fn now() -> Self {
        #[cfg(windows)]
        {
            let mut now = unsafe { std::mem::zeroed() };
            unsafe {
                windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now);
            }
            Self {
                local: [
                    now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond,
                    now.wMilliseconds,
                ],
            }
        }
        #[cfg(not(windows))]
        Self {
            unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default(),
        }
    }

    fn format(self) -> String {
        #[cfg(windows)]
        {
            let [year, month, day, hour, minute, second, ms] = self.local;
            format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{ms:03}")
        }
        #[cfg(not(windows))]
        {
            format!("{}.{:03}", self.unix.as_secs(), self.unix.subsec_millis())
        }
    }
}
