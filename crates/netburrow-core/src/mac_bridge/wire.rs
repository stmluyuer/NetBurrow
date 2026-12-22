//! Private, version-matched control link. No Relay/group or Hook traffic crosses it.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub const TICKET: &str = "NETBURROW_BRIDGE_TICKET";
pub const VERSION: &str = concat!("nb1/", env!("CARGO_PKG_VERSION"));
pub type Identity = (u32, u64);

#[derive(Serialize, Deserialize)]
pub enum Request {
    Observe,
    Start {
        game: Identity,
        port: u16,
        epoch: u64,
        nonce: [u8; 16],
    },
    StopHelper(Identity),
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum State {
    Alive,
    Unknown,
    Exited(u32),
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Failure {
    TargetChanged,
    CannotLaunch,
    HelperExit(Option<i32>, Stage),
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Stage {
    GameIdentity,
    ComponentLoad,
    Initialization,
    Other,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Target {
    pub id: Identity,
    pub state: State,
    pub failure: Option<Failure>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Observation {
    pub games: Vec<Identity>,
    pub target: Option<Target>,
    pub selection_error: bool,
}

const MAX_SIZE: usize = 128 * 1024;
pub fn send(out: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(message)?;
    if bytes.len() > MAX_SIZE {
        return Err(io::Error::other("oversized bridge frame"));
    }
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(&bytes)
}

pub fn receive<T: DeserializeOwned>(input: &mut impl Read) -> io::Result<T> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size > MAX_SIZE {
        return Err(io::Error::other("oversized bridge frame"));
    }
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid bridge frame"))
}
