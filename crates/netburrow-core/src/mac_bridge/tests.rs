use super::*;
use std::{io::Read, net::SocketAddr, process::Command};

const GAME: &str = r"D:\模拟 游戏\isaac-ng.exe";
const TICKET: &str = "1234567890abcdef1234567890abcdefabcdef1234567890abcdef1234567890";

fn fixture() -> (SocketAddr, i32, thread::JoinHandle<Result<Bridge, String>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    // 用普通子进程模拟仍在运行的启动器；控制链对端仅为本测试的 TCP socket。
    let launcher = Launcher(Command::new("/bin/sleep").arg("20").spawn().unwrap());
    let pid = launcher.0.id() as i32;
    let task = thread::spawn(move || {
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        Bridge::connect(listener, launcher, TICKET, GAME.to_owned(), &stopped)
    });
    (addr, pid, task)
}

fn hello(addr: SocketAddr, version: &str, proof: &str) -> TcpStream {
    let mut link = TcpStream::connect(addr).unwrap();
    link.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    send(&mut link, &(version, proof)).unwrap();
    link
}

fn assert_reaped(pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::getpgid(pid) } != -1 {
        assert!(Instant::now() < deadline, "launcher was not reaped");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
}

#[test]
fn rejects_wrong_proof_then_observes_and_releases_on_stop() {
    let (addr, pid, task) = fixture();
    let mut stranger = hello(addr, wire::VERSION, "wrong proof");
    assert_eq!(
        stranger.read(&mut [0]).unwrap(),
        0,
        "proof or path disclosed"
    );

    let mut peer = hello(addr, wire::VERSION, &TICKET[..32]);
    let (reply, path): (String, String) = receive(&mut peer).unwrap();
    assert_eq!(reply, &TICKET[32..]);
    assert_eq!(path, GAME);
    assert!(matches!(
        receive::<Request>(&mut peer).unwrap(),
        Request::Observe
    ));
    let report = Observation {
        games: vec![(42, 101)],
        target: None,
        selection_error: false,
    };
    // 对端须先枚举进程才能应答。延迟返回，防止预先入队的字节掩盖 WouldBlock。
    thread::sleep(Duration::from_millis(50));
    send(&mut peer, &report).unwrap();
    let bridge = task.join().unwrap().unwrap();
    assert_eq!(
        bridge.games().unwrap(),
        [GameProcess {
            pid: 42,
            created: 101,
            path: PathBuf::from(GAME)
        }]
    );
    drop(bridge);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert_reaped(pid);
}

#[test]
fn mismatched_component_version_closes_before_observation() {
    let (addr, pid, task) = fixture();
    let mut peer = hello(addr, "other-version", &TICKET[..32]);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert!(task.join().unwrap().is_err());
    assert_reaped(pid);
}
