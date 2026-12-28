use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) struct Bundle {
    pub path: PathBuf,
    pub missing_logs: Vec<&'static str>,
    pub crash_included: bool,
    pub crash_note: Option<String>,
}

pub(super) fn export(
    settings: &netburrow_core::Settings,
    snapshot: &netburrow_core::Snapshot,
    lan: Option<&netburrow_core::lan::LanSnapshot>,
) -> Result<Bundle, String> {
    let report = match lan {
        Some(snapshot) => netburrow_core::export_lan_report(snapshot)?,
        None => netburrow_core::export_report(settings, snapshot)?,
    };
    let destination = report.parent().unwrap();
    let logs = netburrow_core::diagnostics::directory();
    let crashes = netburrow_core::config_directory().join("crashes");
    // 切到 LAN 扩展后日志仍可能包含上一次原版联机记录，普通日志始终按同一规则脱敏。
    archive_logs(destination, &logs, &report, &crashes, Some((settings, snapshot)))
        .map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied => netburrow_core::text!("无法打包日志，请检查文件访问权限或占用情况。", "Cannot create the log bundle. Check permissions and file locks."),
            io::ErrorKind::StorageFull => netburrow_core::text!("无法打包日志，请释放磁盘空间后重试。", "Cannot create the log bundle. Free up disk space and retry."),
            io::ErrorKind::InvalidInput => netburrow_core::text!("检测到链接或异常文件。请核对日志和崩溃记录目录后重试。", "A link or unexpected file was found. Check the log and crash capture folders and retry."),
            io::ErrorKind::InvalidData => netburrow_core::text!("崩溃记录无效或不完整，请重新采集后打包。", "A crash capture is invalid or incomplete. Capture it again before archiving."),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::NotFound => netburrow_core::text!("打包所需文件缺失或已变化，请在采集结束后重试。", "Files are missing or changed during export. Retry after capture finishes."),
            _ => netburrow_core::text!("无法打包日志。请检查本机存储，或先单独导出诊断文本。", "Cannot create the log bundle. Check local storage or export the diagnostic text separately."),
        }.to_owned())
}

#[cfg(test)]
fn bundle_to(
    destination: &Path, logs: &Path, report: &Path, crashes: &Path,
) -> io::Result<Bundle> {
    archive_logs(destination, logs, report, crashes, None)
}

fn archive_logs(
    destination: &Path, logs: &Path, report: &Path, crashes: &Path,
    state: Option<(&netburrow_core::Settings, &netburrow_core::Snapshot)>,
) -> io::Result<Bundle> {
    #[cfg(not(target_os = "macos"))]
    let crash = select_crash(crashes)?;
    #[cfg(target_os = "macos")]
    let _ = crashes;
    fs::create_dir_all(destination)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = destination.join(format!("NetBurrow-logs-{stamp}.zip"));
    // Reserve the output so repeated exports cannot overwrite an existing ZIP.
    let mut options = OpenOptions::new();
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let output = options.write(true).create_new(true).open(&path)?;
    let result = (|| {
        let mut archive = zip::ZipWriter::new(output);
        add_file(&mut archive, "diagnostics.txt", open_file(report, false)?)?;
        let mut missing_logs = Vec::new();
        // Mac 不读取容器内其他 Windows 会话或转储。原版普通日志两平台均按有限尾部脱敏。
        for name in [
            "client.log",
            #[cfg(not(target_os = "macos"))] "injector.log",
            #[cfg(not(target_os = "macos"))] "hook.log",
            "client.previous.log",
            #[cfg(not(target_os = "macos"))] "injector.previous.log",
            #[cfg(not(target_os = "macos"))] "hook.previous.log",
            "network.log", "network.previous.log",
        ] {
            let file = match open_file(&logs.join(name), false) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if matches!(name, "client.log" | "injector.log" | "hook.log") { missing_logs.push(name); }
                    continue;
                }
                Err(e) => return Err(e),
            };
            add_local_log(&mut archive, name, file, state)?;
        }
        if !missing_logs.is_empty() {
            add_text(
                &mut archive,
                "missing-logs.txt",
                &netburrow_core::text_format!("未生成的日志：{}\n", "Logs not yet available: {}\n",
                    missing_logs.join("、")
                ),
            )?;
        }
        #[cfg(not(target_os = "macos"))]
        let (crash_included, crash_note) = {
            let crash_included = !crash.files.is_empty();
            for (name, part) in crash.files {
                match part {
                    CapturePart::Evidence(file) => add_file(&mut archive, &name, file)?,
                    CapturePart::LocalLog(file) => add_local_log(&mut archive, &name, file, state)?,
                    CapturePart::Summary(text) => add_text(&mut archive, &name, &text)?,
                }
            }
            add_text(&mut archive, "crash-capture.txt", &crash.note)?;
            (crash_included, Some(crash.note))
        };
        #[cfg(target_os = "macos")]
        let (crash_included, crash_note) = (false, None);
        // Finalization writes the ZIP directory and must succeed before revealing the file.
        archive.finish()?.sync_all()?;
        Ok(Bundle {
            path: path.clone(),
            missing_logs,
            crash_included,
            crash_note,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&path);
    }
    result
}

// 正常日志和崩溃前后留存的 NetBurrow 日志必须走同一脱敏路径；缺少上下文不回退到原文。
fn add_local_log(
    archive: &mut zip::ZipWriter<File>, name: &str, mut file: File,
    state: Option<(&netburrow_core::Settings, &netburrow_core::Snapshot)>,
) -> io::Result<()> {
    let Some((settings, snapshot)) = state else {
        return add_text(archive, name, netburrow_core::text!("未提供脱敏上下文，已省略内容。", "No redaction context. Contents omitted."));
    };
    const LIMIT: u64 = 2 * 1024 * 1024;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(LIMIT);
    file.seek(io::SeekFrom::Start(start))?;
    let mut bytes = vec![0; (len - start) as usize];
    file.read_exact(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = if start == 0 { &text } else { text.split_once('\n').map_or("", |(_, full)| full) };
    add_text(archive, name, &snapshot.redact_diagnostic_log(text, settings))
}

fn add_file(archive: &mut zip::ZipWriter<File>, name: &str, file: File) -> io::Result<()> {
    let length = file.metadata()?.len();
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    archive.start_file(name, options)?;
    // Stream full dumps directly to ZIP64, and take a finite snapshot of active logs.
    let copied = io::copy(&mut file.take(length), archive)?;
    if copied != length {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            netburrow_core::text!("文件在打包期间被截断", "A file was truncated while archiving"),
        ));
    }
    Ok(())
}

fn add_text(archive: &mut zip::ZipWriter<File>, name: &str, text: &str) -> io::Result<()> {
    archive.start_file(name, zip::write::SimpleFileOptions::default())?;
    archive.write_all(text.as_bytes())
}

#[cfg(not(target_os = "macos"))]
enum CapturePart {
    Evidence(File),
    LocalLog(File),
    Summary(String),
}

#[cfg(not(target_os = "macos"))]
struct CrashFiles {
    files: Vec<(String, CapturePart)>,
    note: String,
}

#[cfg(not(target_os = "macos"))]
const CAPTURE_LOGS: [&str; 11] = [
    "client.log", "client.previous.log", "injector.log", "injector.previous.log",
    "hook.log", "hook.previous.log", "network.log", "network.previous.log",
    "isaac-Repentance+.log", "isaac-Repentance.log", "isaac-Rebirth.log",
];

// 旧采集元数据含游戏路径、启动命令和异常原文。只重建已知的诊断字段，
// 不复制未知字段或把任意嵌套对象当作版本号、文件摘要等文本带入 ZIP。
#[cfg(not(target_os = "macos"))]
fn capture_summary(metadata: &serde_json::Value) -> String {
    use serde_json::{Value, json};
    let mut public = json!({ "status": "exception_captured" });
    let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let code = |s: &str| s.strip_prefix("0x").is_some_and(|n| {
        (1..=16).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_hexdigit())
    });
    for key in ["started_at", "finished_at", "process_started_at", "monitoring_at",
                "game_sha256", "game_version", "procdump_version", "game_exit_code"] {
        let Some(value) = metadata[key].as_str() else { continue; };
        let valid = match key {
            "game_sha256" => hash(value),
            "game_exit_code" => code(value),
            "game_version" | "procdump_version" => value.len() <= 48
                && value.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'.' | b',' | b' ')),
            _ => value.len() <= 40 && value.contains('T')
                && value.bytes().all(|c| c.is_ascii_digit() || b"TZ:+-.".contains(&c)),
        };
        if valid { public[key] = Value::from(value); }
    }
    for key in ["pid", "procdump_exit_code"] {
        if let Some(value) = metadata[key].as_i64() { public[key] = Value::from(value); }
    }
    if let Some(files) = metadata["package_files"].as_array() {
        public["package_files"] = Value::Array(files.iter().filter_map(|file| {
            let name = file["name"].as_str()?;
            let digest = file["sha256"].as_str()?;
            (matches!(name, "NetBurrow.exe" | "netburrow-injector.exe" | "netburrow_hook.dll")
                && hash(digest)).then(|| json!({"name": name, "sha256": digest}))
        }).collect());
    }
    if let Some(dumps) = metadata["dumps"].as_array() {
        public["dumps"] = Value::Array(dumps.iter().filter_map(|dump| {
            let name = dump["file"].as_str()?;
            if !safe_name(name) || !name.to_ascii_lowercase().ends_with(".dmp") { return None; }
            Some(json!({
                "file": name, "bytes": dump["bytes"].as_u64(), "full_memory": dump["full_memory"].as_bool(),
                "flags": dump["flags"].as_str().filter(|s| code(s)),
                "exception_code": dump["exception_code"].as_str().filter(|s| code(s)),
            }))
        }).collect());
    }
    public.to_string()
}

#[cfg(not(target_os = "macos"))]
fn warning_summary(file: File) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.take(64 * 1024).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut entries = std::collections::BTreeSet::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let Some((source, _)) = line.split_once(':') else { continue; };
        let Some((phase, name)) = source.split_once(" / ") else { continue; };
        if matches!(phase, "before" | "after") && CAPTURE_LOGS.contains(&name) {
            entries.insert(format!("{phase} / {name}: copy_failed\n"));
        }
    }
    if entries.is_empty() { return Ok("collection_warning: details_omitted\n".into()); }
    Ok(entries.into_iter().collect())
}

#[cfg(not(target_os = "macos"))]
fn select_crash(root: &Path) -> io::Result<CrashFiles> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(CrashFiles {
                files: Vec::new(),
                note: netburrow_core::text!("暂无完整崩溃记录，仅包含日志。", "No completed crash capture available. Logs only.").into(),
            });
        }
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    // Keep directories open without delete sharing on Windows until every source is open.
    // This prevents a checked directory from being replaced by a junction during traversal.
    let _root_guard = open_directory(root)?;
    let mut completed = Vec::new();
    let mut unfinished = 0;
    let mut unsafe_entries = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if is_link(&metadata) {
            unsafe_entries += 1;
            continue;
        }
        if !metadata.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| safe_name(name)) else {
            unsafe_entries += 1;
            continue;
        };
        let session = entry.path();
        let _session_guard = open_directory(&session)?;
        match open_file(&session.join("capture.complete"), true) {
            Ok(marker) if marker.metadata()?.len() == 0 => {
                completed.push((marker.metadata()?.modified()?, name.to_owned(), session));
            }
            Ok(_) => unfinished += 1,
            Err(error) if error.kind() == io::ErrorKind::NotFound => unfinished += 1,
            Err(error) => return Err(error),
        }
    }
    completed.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    let total = completed.len();
    let mut files = Vec::new();
    let mut note = if let Some((_, name, session)) = completed.pop() {
        let _session_guard = open_directory(&session)?;
        // Reopen the marker under the directory guard; only sealed captures are eligible.
        let marker = open_file(&session.join("capture.complete"), true)?;
        if marker.metadata()?.len() != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, netburrow_core::text!("崩溃记录完成标记无效", "Invalid crash capture completion marker")));
        }
        let metadata_file = open_file(&session.join("capture.json"), true)?;
        if metadata_file.metadata()?.len() > 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, netburrow_core::text!("崩溃记录元数据过大，打包已取消", "Crash metadata exceeds the size limit. Archive cancelled")));
        }
        let mut contents = Vec::new();
        metadata_file.take(1024 * 1024 + 1).read_to_end(&mut contents)?;
        if contents.len() > 1024 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Windows PowerShell 5.1 writes UTF-8 with a BOM.
        let contents = contents
            .strip_prefix(&[0xef, 0xbb, 0xbf])
            .unwrap_or(&contents);
        let metadata: serde_json::Value = serde_json::from_slice(contents)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, netburrow_core::text!("崩溃记录元数据损坏", "Damaged crash metadata")))?;
        if metadata.get("status").and_then(serde_json::Value::as_str) != Some("exception_captured")
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, netburrow_core::text!("崩溃记录未完成，打包已取消", "Crash capture is incomplete. Archive cancelled")));
        }
        files.push((format!("crashes/{name}/capture.json"), CapturePart::Summary(capture_summary(&metadata))));
        let mut dumps = 0;
        for entry in fs::read_dir(&session)? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(filename) = filename.to_str().filter(|name| safe_name(name)) else {
                continue;
            };
            let is_dump = filename.to_ascii_lowercase().ends_with(".dmp");
            if is_dump
                || matches!(
                    filename,
                    "procdump.log" | "procdump-error.log" | "collection-warnings.txt"
                )
            {
                let file = open_file(&entry.path(), true)?;
                dumps += usize::from(is_dump);
                let part = if filename == "collection-warnings.txt" {
                    CapturePart::Summary(warning_summary(file)?)
                } else {
                    CapturePart::Evidence(file)
                };
                files.push((format!("crashes/{name}/{filename}"), part));
            }
        }
        if dumps == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData,
                netburrow_core::text!("崩溃记录缺少转储文件，打包已取消", "Crash dump is missing. Archive cancelled"),
            ));
        }
        for phase in ["before", "after"] {
            let directory = session.join(phase);
            let _phase_guard = match open_directory(&directory) {
                Ok(guard) => guard,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for filename in CAPTURE_LOGS {
                match open_file(&directory.join(filename), true) {
                    Ok(file) => {
                        let part = if filename.starts_with("isaac-") {
                            CapturePart::Evidence(file)
                        } else {
                            CapturePart::LocalLog(file)
                        };
                        files.push((format!("crashes/{name}/{phase}/{filename}"), part));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        let mut note = netburrow_core::text!("已包含最近的崩溃记录（完整转储和采集日志）。", "Included the latest crash capture (full dump and capture logs).").to_owned();
        if total > 1 {
            note.push_str(&netburrow_core::text_format!("另有 {} 份历史现场未加入，以控制文件大小。", "Omitted {} older captures to limit archive size.",
                total - 1
            ));
        }
        note
    } else {
        netburrow_core::text!("暂无完整崩溃记录，仅包含日志。", "No completed crash capture available. Logs only.").into()
    };
    if unfinished > 0 {
        note.push_str(&netburrow_core::text_format!("{unfinished} 个尚未确认完成的记录未加入。请等待采集完成后重试；旧版记录需重新采集。", "Omitted {unfinished} unconfirmed captures. Retry after capture finishes; legacy records need to be captured again."
        ));
    }
    if unsafe_entries > 0 {
        note.push_str(&netburrow_core::text_format!("已跳过 {unsafe_entries} 个链接或名称不安全的目录。", "Skipped {unsafe_entries} linked or unsafe capture folders."
        ));
    }
    Ok(CrashFiles { files, note })
}

#[cfg(not(target_os = "macos"))]
fn safe_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+'))
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

fn open_file(path: &Path, sealed: bool) -> io::Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) || !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, netburrow_core::text!("拒绝读取链接或非普通文件", "Cannot read a link or non-regular file")));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // OPEN_REPARSE_POINT; completed files cannot be modified or replaced while read.
        options
            .custom_flags(0x0020_0000)
            .share_mode(if sealed { 1 } else { 7 });
    }
    #[cfg(not(windows))]
    let _ = sealed;
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if is_link(&metadata) || !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, netburrow_core::text!("拒绝读取链接或非普通文件", "Cannot read a link or non-regular file")));
    }
    Ok(file)
}

#[cfg(not(target_os = "macos"))]
fn open_directory(path: &Path) -> io::Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) || !metadata.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, netburrow_core::text!("拒绝读取链接或非目录", "Cannot read a link or non-directory")));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_READ_ATTRIBUTES is sufficient to pin and inspect ancestors; requesting
        // GENERIC_READ would also require permission to list every parent directory.
        // BACKUP_SEMANTICS | OPEN_REPARSE_POINT, without FILE_SHARE_DELETE.
        options
            .access_mode(0x0080)
            .custom_flags(0x0220_0000)
            .share_mode(3);
    }
    let directory = options.open(path)?;
    let metadata = directory.metadata()?;
    if is_link(&metadata) || !metadata.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, netburrow_core::text!("拒绝读取链接或非目录", "Cannot read a link or non-directory")));
    }
    Ok(directory)
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;
    use std::{fs::FileTimes, time::Duration};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("netburrow-bundle-{}-{stamp}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn capture(&self, name: &str, completed: Option<u64>) -> PathBuf {
            let path = self.0.join("crashes").join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("capture.json"),
                b"\xef\xbb\xbf{\"status\":\"exception_captured\"}",
            )
            .unwrap();
            fs::write(path.join("isaac.dmp"), b"fixture dump contents").unwrap();
            if let Some(seconds) = completed {
                let marker = File::create(path.join("capture.complete")).unwrap();
                marker
                    .set_times(
                        FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)),
                    )
                    .unwrap();
            }
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn archive_contains_only_latest_sealed_capture_and_allowed_files() {
        let fixture = Fixture::new();
        fixture.capture("older", Some(100));
        let latest = fixture.capture("latest", Some(200));
        fixture.capture("unfinished", None);
        fs::write(latest.join("settings.json"), b"private configuration").unwrap();
        fs::create_dir(latest.join("before")).unwrap();
        fs::write(latest.join("before/client.log"), b"before log").unwrap();
        fs::write(
            latest.join("before/settings.json"),
            b"private configuration",
        )
        .unwrap();
        let logs = fixture.0.join("logs");
        fs::create_dir(&logs).unwrap();
        fs::write(logs.join("client.log"), b"current log").unwrap();
        fs::write(logs.join("client.previous.log"), b"before incident").unwrap();
        fs::write(logs.join("network.log"), b"network now").unwrap();
        fs::write(logs.join("network.previous.log"), b"network before").unwrap();
        let report = fixture.0.join("report.txt");
        fs::write(&report, b"diagnostics").unwrap();
        let result = bundle_to(&fixture.0, &logs, &report, &fixture.0.join("crashes")).unwrap();
        assert!(result.crash_included);
        assert_eq!(result.missing_logs, ["injector.log", "hook.log"]);
        let note = result.crash_note.unwrap();
        assert!(note.contains("1 份历史现场未加入"));
        assert!(note.contains("1 个尚未确认完成"));
        let mut archive = zip::ZipArchive::new(File::open(&result.path).unwrap()).unwrap();
        let mut names = archive.file_names().map(str::to_owned).collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            [
                "client.log",
                "client.previous.log",
                "crash-capture.txt",
                "crashes/latest/before/client.log",
                "crashes/latest/capture.json",
                "crashes/latest/isaac.dmp",
                "diagnostics.txt",
                "missing-logs.txt",
                "network.log",
                "network.previous.log"
            ]
        );
        let mut contents = Vec::new();
        archive
            .by_name("crashes/latest/isaac.dmp")
            .unwrap()
            .read_to_end(&mut contents)
            .unwrap();
        assert_eq!(contents, b"fixture dump contents");
    }

    #[test]
    fn unfinished_capture_is_reported_and_broken_completed_capture_fails() {
        let fixture = Fixture::new();
        let session = fixture.capture("unfinished", None);
        let selected = select_crash(&fixture.0.join("crashes")).unwrap();
        assert!(selected.files.is_empty());
        assert!(selected.note.contains("1 个尚未确认完成"));
        fs::write(session.join("capture.complete"), b"").unwrap();
        fs::remove_file(session.join("isaac.dmp")).unwrap();
        assert!(select_crash(&fixture.0.join("crashes")).is_err());
        assert!(!safe_name("../outside"));
        assert!(!safe_name("..\\outside"));
        assert!(!safe_name("file.dmp:private"));
    }

    #[cfg(windows)]
    #[test]
    fn junction_capture_cannot_include_outside_files() {
        use std::os::windows::process::CommandExt;
        let fixture = Fixture::new();
        let session = fixture.capture("capture", Some(100));
        let outside = fixture.0.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("client.log"), b"outside secret").unwrap();
        // A junction needs no symlink privilege; construct it with native PowerShell.
        let link = session.join("before");
        let script = "New-Item -ItemType Junction -Path $env:NETBURROW_TEST_LINK -Target $env:NETBURROW_TEST_TARGET -ErrorAction Stop | Out-Null";
        let status = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("NETBURROW_TEST_LINK", &link)
            .env("NETBURROW_TEST_TARGET", &outside)
            .creation_flags(0x0800_0000)
            .status()
            .unwrap();
        assert!(status.success());
        let error = select_crash(&fixture.0.join("crashes")).err().unwrap();
        assert!(error.to_string().contains("拒绝读取链接"), "{error}");
        fs::remove_dir(&link).unwrap();
    }
}
