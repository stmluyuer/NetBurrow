//! Run only by NetBurrow.app inside the selected CrossOver bottle.
#![cfg_attr(windows, windows_subsystem = "windows")]
#[cfg(windows)]
#[path = "../../netburrow-core/src/mac_bridge/component.rs"]
mod component;
#[cfg(windows)]
#[path = "../../netburrow-core/src/mac_bridge/wire.rs"]
mod wire;

#[cfg(windows)]
#[path = "../../netburrow-core/src/process.rs"]
mod process;
#[cfg(windows)]
use process::{GameProcess, ProcessMonitor, ProcessState};
#[cfg(windows)]
use std::{
    io,
    net::{Ipv4Addr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    time::Duration,
};
#[cfg(windows)]
use wire::{Failure, Identity, Observation, Request, Stage, State, Target, receive, send};

#[cfg(windows)]
fn failure_stage(child: &mut Child) -> Stage {
    use std::io::Read;
    // 只回传固定分类，绝不把 Windows 错误中的路径、用户名带出容器。
    let mut text = String::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(2048).read_to_string(&mut text);
    }
    if text.contains("target identity")
        || text.contains("validate target")
        || text.contains("OpenProcess")
    {
        Stage::GameIdentity
    } else if text.contains("NetBurrowInit") || text.contains("initialization") {
        Stage::Initialization
    } else if text.contains("loader") || text.contains("LoadLibrary") || text.contains("DLL") {
        Stage::ComponentLoad
    } else {
        Stage::Other
    }
}

#[cfg(windows)]
struct Running {
    target: Target,
    monitor: Option<ProcessMonitor>,
    child: Option<Child>,
}

#[cfg(windows)]
impl Running {
    fn start(
        path: &Path,
        directory: &Path,
        game: Identity,
        port: u16,
        epoch: u64,
        nonce: [u8; 16],
    ) -> Self {
        // 只允许此瓶中唯一、路径一致且与刚才观察完全相同的游戏。
        let mut result = Self {
            target: Target {
                id: game,
                state: State::Unknown,
                failure: Some(Failure::TargetChanged),
            },
            monitor: None,
            child: None,
        };
        let Ok(found) = process::find_bottle_games(path) else {
            return result;
        };
        let [current] = found.as_slice() else {
            return result;
        };
        if (current.pid, current.created) != game {
            return result;
        }
        let Ok(monitor) = ProcessMonitor::open(current) else {
            return result;
        };
        result.monitor = Some(monitor);
        match component::start(directory, current, port, epoch, &nonce, Stdio::piped()) {
            Ok(child) => {
                result.child = Some(child);
                result.target.failure = None;
            }
            Err(_) => result.target.failure = Some(Failure::CannotLaunch),
        }
        result
    }

    fn poll(&mut self) -> io::Result<()> {
        if let Some(process) = &self.monitor {
            self.target.state = match process.state() {
                ProcessState::Alive => State::Alive,
                ProcessState::Unknown(_) => State::Unknown,
                ProcessState::Exited => State::Exited(
                    process
                        .exit_code()?
                        .ok_or_else(|| io::Error::other("missing exit code"))?,
                ),
            };
        }
        if let Some(child) = &mut self.child {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    self.target.failure =
                        Some(Failure::HelperExit(status.code(), failure_stage(child)));
                }
                self.child = None;
            }
        }
        Ok(())
    }

    fn stop_helper(&mut self) {
        if let Some(mut child) = self.child.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
impl Drop for Running {
    fn drop(&mut self) {
        self.stop_helper();
    }
}

#[cfg(windows)]
fn run() -> io::Result<()> {
    let port = std::env::args()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::other("missing local endpoint"))?;
    let ticket = std::env::var(wire::TICKET).map_err(|_| io::Error::other("no ticket"))?;
    if ticket.len() != 64 || !ticket.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return Err(io::Error::other("invalid ticket"));
    }
    let mut link = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    link.set_read_timeout(Some(Duration::from_secs(120)))?;
    link.set_write_timeout(Some(Duration::from_secs(5)))?;
    link.set_nodelay(true)?;
    send(&mut link, &(wire::VERSION, &ticket[..32]))?;
    let (response, name): (String, String) = receive(&mut link)?;
    if response != ticket[32..] {
        return Err(io::Error::other("invalid local handshake"));
    }
    let path = PathBuf::from(name);
    if !path.is_absolute()
        || !path
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("isaac-ng.exe"))
    {
        return Err(io::Error::other("wrong game executable"));
    }
    process::validate_x86_image(&path)?;
    let exe = std::env::current_exe()?;
    let directory = exe
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    let mut running: Option<Running> = None;
    loop {
        match receive(&mut link)? {
            Request::Observe => (),
            Request::Start {
                game,
                port,
                epoch,
                nonce,
            } => {
                if running.as_ref().is_some_and(|r| {
                    r.monitor.is_some() && !matches!(r.target.state, State::Exited(_))
                }) {
                    return Err(io::Error::other("game is already monitored"));
                }
                running = Some(Running::start(&path, directory, game, port, epoch, nonce));
            }
            Request::StopHelper(game) => {
                if let Some(current) = running.as_mut().filter(|r| r.target.id == game) {
                    current.stop_helper();
                }
            }
        }
        if let Some(current) = running.as_mut() {
            current.poll()?;
        }
        let target = running.as_ref().map(|r| r.target);
        let mut report = Observation {
            games: vec![],
            target,
            selection_error: false,
        };
        match &running {
            Some(current)
                if current.monitor.is_some()
                    && !matches!(current.target.state, State::Exited(_)) =>
            {
                report.games.push(current.target.id);
            }
            _ => match process::find_bottle_games(&path) {
                Ok(found) => {
                    report.games = found.iter().take(2).map(|g| (g.pid, g.created)).collect()
                }
                Err(_) => report.selection_error = true,
            },
        }
        send(&mut link, &report)?;
    }
}

#[cfg(windows)]
fn main() {
    if let Err(e) = run() {
        if !matches!(
            e.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
        ) {
            std::process::exit(1);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The CrossOver observer must be built for i686-pc-windows-msvc.");
    std::process::exit(1);
}
