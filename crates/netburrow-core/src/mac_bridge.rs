//! CrossOver only owns process observation and the existing Windows helper.
//! A single native worker keeps an in-bottle observer alive. The game still
//! authenticates separately to the normal Core IPC listener.
mod wire;
#[cfg(test)]
mod tests;
use crate::{
    Settings,
    client::client_log::record,
    process::{GameProcess, ProcessState},
};
use std::{
    io,
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use wire::{Failure, Identity, Observation, Request, State, receive, send};

pub(crate) fn directory(exe_dir: &Path) -> PathBuf {
    exe_dir
        .parent()
        .unwrap_or(exe_dir)
        .join("Resources/Windows")
}

/// 打包时将同一次构建的三个文件摘要嵌入应用。手动升级时只替换了部分内容，
/// 要在启动 CrossOver 之前给出明确提示，而不是启动后等游戏接入超时。
pub(crate) fn verify_bundle(folder: &Path) -> bool {
    use sha2::{Digest, Sha256};
    let Some(expected) = option_env!("NETBURROW_WINDOWS_SET") else {
        return cfg!(debug_assertions);
    };
    let mut hash = Sha256::new();
    for name in [
        "netburrow-bridge.exe",
        "netburrow-injector.exe",
        "netburrow_hook.dll",
    ] {
        let Ok(mut file) = std::fs::File::open(folder.join(name)) else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        if !meta.is_file() || meta.len() > 64 * 1024 * 1024 {
            return false;
        }
        hash.update(meta.len().to_le_bytes());
        let mut buf = [0; 64 * 1024];
        loop {
            use std::io::Read;
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => hash.update(&buf[..n]),
                Err(_) => return false,
            }
        }
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    expected == format!("NetBurrow:{}:{hex}", env!("CARGO_PKG_VERSION"))
}

pub(crate) fn game_path(settings: &Settings) -> Result<String, String> {
    let env = settings.crossover.as_ref().ok_or_else(|| {
        crate::text!(
            "请在游戏设置中选择 CrossOver 游戏环境。",
            "Choose a CrossOver environment in Game settings."
        )
        .to_owned()
    })?;
    env.validate()?;
    if env.game != Path::new(settings.game_path.trim()) {
        return Err(crate::text!(
            "游戏路径已变化，请重新选择游戏环境。",
            "The game path changed. Select the game environment again."
        )
        .into());
    }
    env.windows_game_path()
}

fn disconnected() -> &'static str {
    crate::text!(
        "与 CrossOver 的本地通信中断。请退出游戏，确认容器可用后重开 NetBurrow。",
        "Local communication with CrossOver stopped. Close the game, check the bottle and restart NetBurrow."
    )
}
fn wrong_game() -> &'static str {
    crate::text!(
        "CrossOver 无法确认正在运行的游戏。请退出游戏，检查所选的 Steam 安装位置和忏悔+ 版本。",
        "CrossOver cannot verify the running game. Quit the game and check the selected Steam installation and Repentance+ version."
    )
}

struct Launcher(Child);
impl Drop for Launcher {
    fn drop(&mut self) {
        // Wine 启动器有时比 Windows 子进程活得更久。只回收自己创建的启动器。
        for _ in 0..20 {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

type Shared = Arc<Mutex<Option<Observation>>>;
#[derive(Clone)]
pub(crate) struct Bridge {
    control: mpsc::SyncSender<Request>,
    state: Shared,
    path: PathBuf,
    _session: Arc<()>,
}

impl Bridge {
    pub(crate) fn open(
        settings: &Settings,
        directory: &Path,
        stop: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self, String> {
        if !verify_bundle(directory) {
            return Err(crate::text!(
                "游戏组件缺失或版本不一致，请重新解压完整的 Mac 应用。",
                "Missing or mismatched game components. Extract the complete Mac app again."
            )
            .into());
        }
        let name = game_path(settings)?;
        let env = settings.crossover.as_ref().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| {
            crate::text!(
                "无法打开 CrossOver 本地通信端口。请检查本地网络权限。",
                "Cannot open the local CrossOver port. Check local network permissions."
            )
        })?;
        listener.set_nonblocking(true).map_err(|_| disconnected())?;
        let port = listener.local_addr().map_err(|_| disconnected())?.port();
        let mut random = [0u8; 32];
        getrandom::fill(&mut random)
            .map_err(|_| crate::text!("系统随机数不可用。", "System randomness unavailable."))?;
        let ticket: String = random.iter().map(|v| format!("{v:02x}")).collect();
        let launcher = Launcher(
            env.command(&directory.join("netburrow-bridge.exe"))?
                .arg(port.to_string())
                .env(wire::TICKET, &ticket)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| {
                    crate::text!(
                        "无法启动 CrossOver。请确认应用位置和打开权限。",
                        "Cannot start CrossOver. Check the app location and permissions."
                    )
                })?,
        );
        Self::connect(listener, launcher, &ticket, name, stop)
    }

    fn connect(
        listener: TcpListener,
        mut launcher: Launcher,
        ticket: &str,
        name: String,
        stop: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut link = loop {
            if *stop.borrow() {
                return Err(crate::text!("已停止", "Stopped").into());
            }
            if Instant::now() >= deadline
                || launcher
                    .0
                    .try_wait()
                    .ok()
                    .flatten()
                    .is_some_and(|e| !e.success())
            {
                return Err(crate::text!(
                    "CrossOver 未能启动游戏检测。请先确认所选环境内的 Windows Steam 能正常打开，再重新启用。",
                    "CrossOver could not start game detection. Open Windows Steam in the selected bottle and try again."
                ).into());
            }
            match listener.accept() {
                Ok((mut link, _)) => {
                    // Darwin 接受的 socket 会继承监听器的非阻塞标志。只有 accept
                    // 需要轮询取消；握手与后续分帧读写必须等到数据到达或超时。
                    link.set_nonblocking(false).map_err(|_| disconnected())?;
                    link.set_read_timeout(Some(Duration::from_secs(2)))
                        .map_err(|_| disconnected())?;
                    link.set_write_timeout(Some(Duration::from_secs(2)))
                        .map_err(|_| disconnected())?;
                    link.set_nodelay(true).map_err(|_| disconnected())?;
                    // 双方各证明一次性票据的一半；游戏 IPC 凭据不经过命令行。
                    let Ok((version, proof)) = receive::<(String, String)>(&mut link) else {
                        continue;
                    };
                    if proof != ticket[..32] {
                        continue;
                    }
                    if version != wire::VERSION {
                        return Err(crate::text!(
                            "接入组件版本不符。请重新解压完整 Mac 应用。",
                            "Game component version mismatch. Extract the complete Mac app again."
                        )
                        .into());
                    }
                    send(&mut link, &(&ticket[32..], &name)).map_err(|_| disconnected())?;
                    break link;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(75))
                }
                Err(_) => return Err(disconnected().into()),
            }
        };
        let first = query(&mut link, Request::Observe).map_err(|error| {
            if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
                crate::text!(
                    "等待游戏检测超时。请确认 CrossOver 容器响应正常后重试。",
                    "Game detection timed out. Make sure the CrossOver bottle is responding and try again."
                )
            } else {
                crate::text!(
                    "未收到游戏检测结果。请检查 CrossOver 中的安装位置及磁盘权限。",
                    "No game detection result. Check the installation and disk access in CrossOver."
                )
            }
        })?;
        if first.selection_error {
            return Err(wrong_game().into());
        }
        let state = Arc::new(Mutex::new(Some(first)));
        let (control, requests) = mpsc::sync_channel(4);
        let shared = state.clone();
        let session = Arc::new(());
        let active = Arc::downgrade(&session);
        thread::Builder::new()
            .name("netburrow-crossover".into())
            .spawn(move || {
                observe(&mut link, requests, shared, active);
                let _ = link.shutdown(Shutdown::Both);
                drop(launcher);
            })
            .map_err(|_| disconnected())?;
        record(
            "INFO",
            "CrossOver",
            "same-version observer connected; game IPC still pending",
        );
        Ok(Self {
            control,
            state,
            path: PathBuf::from(name),
            _session: session,
        })
    }

    pub(crate) fn check(&self) -> Result<(), &'static str> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = guard.as_ref().ok_or_else(disconnected)?;
        if snapshot.selection_error {
            return Err(wrong_game());
        }
        Ok(())
    }

    pub(crate) fn games(&self) -> Result<Vec<GameProcess>, &'static str> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = guard.as_ref().ok_or_else(disconnected)?;
        if snapshot.selection_error {
            return Err(wrong_game());
        }
        Ok(snapshot
            .games
            .iter()
            .map(|&(pid, created)| GameProcess {
                pid,
                created,
                path: self.path.clone(),
            })
            .collect())
    }

    pub(crate) fn start(
        &self,
        game: &GameProcess,
        port: u16,
        epoch: u64,
        nonce: [u8; 16],
    ) -> io::Result<ProcessMonitor> {
        let game = (game.pid, game.created);
        self.control
            .try_send(Request::Start {
                game,
                port,
                epoch,
                nonce,
            })
            .map_err(|_| io::Error::other("CrossOver observer unavailable"))?;
        Ok(ProcessMonitor {
            game,
            control: self.control.clone(),
            state: self.state.clone(),
        })
    }
}

fn query(link: &mut TcpStream, request: Request) -> io::Result<Observation> {
    send(link, &request)?;
    receive(link)
}

fn observe(
    link: &mut TcpStream,
    requests: mpsc::Receiver<Request>,
    state: Shared,
    active: std::sync::Weak<()>,
) {
    let mut previous_exit = None;
    let mut failures = 0;
    loop {
        let request = match requests.recv_timeout(Duration::from_secs(1)) {
            Ok(value) => value,
            Err(mpsc::RecvTimeoutError::Timeout) => Request::Observe,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let Ok(next) = query(link, request) else {
            record("WARN", "CrossOver", "observer disconnected");
            *state.lock().unwrap_or_else(|e| e.into_inner()) = None;
            break;
        };
        if let Some(target) = next.target {
            if let State::Exited(code) = target.state {
                if previous_exit != Some(target.id) {
                    crate::process::record_game_exit(code);
                    previous_exit = Some(target.id);
                }
            }
        }
        // 游戏启动时进程表可能先于可执行映像就绪；短暂不可读不替换上一次有效快照。
        if next.selection_error {
            failures += 1;
            if failures < 3 {
                continue;
            }
        } else {
            failures = 0;
        }
        // 停止后仅监视仍可能带有组件的本次游戏。退出即关闭桥，不依赖窗口重绘。
        let finished = next.target.is_some_and(|t| {
            matches!(t.state, State::Exited(_))
                || matches!(
                    t.failure,
                    Some(Failure::TargetChanged | Failure::CannotLaunch)
                )
        });
        *state.lock().unwrap_or_else(|e| e.into_inner()) = Some(next);
        if finished && active.strong_count() == 0 {
            break;
        }
    }
}

pub(crate) struct ProcessMonitor {
    game: Identity,
    control: mpsc::SyncSender<Request>,
    state: Shared,
}

impl ProcessMonitor {
    fn observation(&self) -> Option<wire::Target> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()?
            .target
            .filter(|t| t.id == self.game)
    }
    pub(crate) fn state(&self) -> ProcessState {
        match self.observation() {
            Some(t)
                if matches!(
                    t.failure,
                    Some(Failure::TargetChanged | Failure::CannotLaunch)
                ) =>
            {
                ProcessState::Exited
            }
            Some(t) => match t.state {
                State::Alive => ProcessState::Alive,
                State::Exited(_) => ProcessState::Exited,
                State::Unknown => ProcessState::Unknown(None),
            },
            None => ProcessState::Unknown(None),
        }
    }
    pub(crate) fn exit_code(&self) -> io::Result<Option<u32>> {
        Ok(self.observation().and_then(|t| {
            if let State::Exited(code) = t.state {
                Some(code)
            } else {
                None
            }
        }))
    }
    pub(crate) fn helper_error(&self) -> Option<&'static str> {
        let problem = self.observation()?.failure?;
        Some(match problem {
            Failure::TargetChanged => wrong_game(),
            Failure::CannotLaunch => crate::text!(
                "CrossOver 无法启动接入组件。请完整解压 Mac 应用，再重开游戏。",
                "CrossOver could not start the game component. Extract the full Mac app and restart the game."
            ),
            Failure::HelperExit(code, stage) => {
                record(
                    "ERROR",
                    "CrossOver helper",
                    &format!("stage={stage:?} exit={code:?}"),
                );
                match stage {
                    wire::Stage::GameIdentity => wrong_game(),
                    wire::Stage::ComponentLoad => crate::text!(
                        "CrossOver 未能加载游戏组件。请完整解压应用并重开游戏；若仍失败，请导出诊断。",
                        "CrossOver could not load the game component. Extract the whole app and restart the game. Export diagnostics if it persists."
                    ),
                    wire::Stage::Initialization => crate::text!(
                        "游戏组件未能初始化。请确认是忏悔+，并从所选的 Windows Steam 重开游戏。",
                        "Game component initialization failed. Check Repentance+ and restart from the selected Windows Steam."
                    ),
                    wire::Stage::Other => crate::text!(
                        "CrossOver 中游戏接入失败。请检查忏悔+ 版本、重开游戏，仍失败请导出诊断。",
                        "Game connection failed in CrossOver. Check the Repentance+ version and restart the game. Export diagnostics if this persists."
                    ),
                }
            }
        })
    }
    pub(crate) fn stop_helper(&self) {
        let _ = self.control.try_send(Request::StopHelper(self.game));
    }
}
