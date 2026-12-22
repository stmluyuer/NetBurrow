//! The Windows app and the in-bottle observer use the same bundled executable and CLI.
use std::{
    io::{self, Write},
    os::windows::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
};

pub(super) fn start(
    directory: &Path,
    game: &super::GameProcess,
    port: u16,
    epoch: u64,
    nonce: &[u8; 16],
    stderr: Stdio,
) -> io::Result<Child> {
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let mut child = Command::new(directory.join("netburrow-injector.exe"))
        .env_remove("NETBURROW_BRIDGE_TICKET")
        .arg("--pid")
        .arg(game.pid.to_string())
        .arg("--created")
        .arg(game.created.to_string())
        .arg("--exe")
        .arg(&game.path)
        .arg("--dll")
        .arg(directory.join("netburrow_hook.dll"))
        .arg("--port")
        .arg(port.to_string())
        .arg("--epoch")
        .arg(epoch.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(stderr)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    if let Err(e) = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("helper stdin unavailable"))
        .and_then(|mut pipe| pipe.write_all(nonce))
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(child)
}
