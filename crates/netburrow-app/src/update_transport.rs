//! Bounded HTTPS transport using the system proxy and certificate validation.
use std::{ffi::c_void, ptr, sync::mpsc, time::{Duration, Instant}};
use windows_sys::Win32::{Foundation::GetLastError, Networking::WinHttp::*};

struct Handle(*mut c_void);
impl Handle {
    fn new(raw: *mut c_void) -> Result<Self, String> {
        if raw.is_null() { Err(last_error()) } else { Ok(Self(raw)) }
    }
    fn option(&self, option: u32, value: u32) -> Result<(), String> {
        succeeded(unsafe { WinHttpSetOption(self.0, option, (&value as *const u32).cast(), 4) })
    }
}
impl Drop for Handle {
    fn drop(&mut self) { unsafe { WinHttpCloseHandle(self.0); } }
}
fn last_error() -> String {
    match unsafe { GetLastError() } {
        ERROR_WINHTTP_TIMEOUT => netburrow_core::text!("更新请求超时，请重试", "Update request timed out; try again").into(),
        ERROR_WINHTTP_SECURE_FAILURE => netburrow_core::text!("无法验证安全连接，请检查系统时间和网络", "Cannot verify the secure connection; check your clock and network").into(),
        code => netburrow_core::text_format!("更新网络错误 {code}，请检查网络后重试", "Update network error {code}; check your connection and retry"),
    }
}
fn succeeded(result: i32) -> Result<(), String> { if result == 0 { Err(last_error()) } else { Ok(()) } }
fn wide(value: &str) -> Vec<u16> { value.encode_utf16().chain(Some(0)).collect() }

fn transfer(path: &str, limit: u64, budget: Duration, too_large: &str, mut consume: impl FnMut(&[u8]) -> Result<(), String>) -> Result<u64, String> {
    let started = Instant::now();
    let deadline = || {
        if started.elapsed() >= budget { Err(netburrow_core::text!("更新请求超时，请重试", "Update request timed out; try again").to_owned()) } else { Ok(()) }
    };
    let agent = wide(concat!("NetBurrow/", env!("CARGO_PKG_VERSION")));
    let host = wide("github.com");
    let verb = wide("GET");
    let path = wide(path);
    unsafe {
        let session = Handle::new(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, ptr::null(), ptr::null(), 0))?;
        succeeded(WinHttpSetTimeouts(session.0, 5000, 5000, 10000, 10000))?;
        let connection = Handle::new(WinHttpConnect(session.0, host.as_ptr(), 443, 0))?;
        let request = Handle::new(WinHttpOpenRequest(connection.0, verb.as_ptr(), path.as_ptr(), ptr::null(), ptr::null(), ptr::null(), WINHTTP_FLAG_SECURE))?;
        request.option(WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP)?;
        request.option(WINHTTP_OPTION_MAX_HTTP_AUTOMATIC_REDIRECTS, 5)?;
        request.option(WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION)?;
        deadline()?;
        succeeded(WinHttpSendRequest(request.0, ptr::null(), 0, ptr::null(), 0, 0, 0))?;
        succeeded(WinHttpReceiveResponse(request.0, ptr::null_mut()))?;
        let mut status = 0u32;
        let mut length = 4u32;
        succeeded(WinHttpQueryHeaders(request.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, ptr::null(), (&mut status as *mut u32).cast(), &mut length, ptr::null_mut()))?;
        if status == 404 {
            return Err(netburrow_core::text!("尚无可用的签名更新，请稍后重试或查看发行页", "No signed update is available yet; try later or visit releases").into());
        }
        if status != 200 { return Err(netburrow_core::text_format!("更新服务器返回 HTTP {status}", "Update server returned HTTP {status}")); }
        let mut total = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            deadline()?;
            let mut count = 0u32;
            succeeded(WinHttpReadData(request.0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut count))?;
            deadline()?;
            if count == 0 { return Ok(total); }
            total += u64::from(count);
            if total > limit || count as usize > buffer.len() {
                return Err(too_large.into());
            }
            consume(&buffer[..count as usize])?;
        }
    }
}

pub fn get(path: &str, max: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let too_large = netburrow_core::text!("更新清单或签名过大，已拒绝更新", "Update manifest or signature too large; update rejected");
    transfer(path, max as u64, Duration::from_secs(30), too_large, |chunk| { bytes.extend_from_slice(chunk); Ok(()) })?;
    Ok(bytes)
}

pub fn download(
    path: &str, size: u64, progress: mpsc::Sender<i16>,
    mut write: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut downloaded = 0u64;
    let mut previous = 0;
    let too_large = netburrow_core::text!("更新包超过清单声明的大小，已停止下载", "Update exceeds its declared size; download stopped");
    let total = transfer(path, size, Duration::from_secs(15 * 60), too_large, |chunk| {
        write(chunk)?;
        downloaded += chunk.len() as u64;
        // 缓存写完且通过哈希校验后才显示 100%。
        let percent = (downloaded * 100 / size).min(99) as i16;
        if percent != previous {
            previous = percent;
            progress.send(percent).map_err(|_| netburrow_core::text!("已取消下载", "Download cancelled").to_owned())?;
        }
        Ok(())
    })?;
    if total != size { return Err(netburrow_core::text!("下载未完成，请重试", "Download incomplete; try again").into()); }
    Ok(())
}
