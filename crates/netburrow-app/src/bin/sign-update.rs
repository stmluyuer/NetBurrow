//! Offline release signing. Key files and signatures contain raw bytes, never JSON or base64.
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use std::{
    env, fs,
    io::{self, Write},
    path::Path,
};

fn read_bytes<const N: usize>(path: &Path, description: &str) -> io::Result<[u8; N]> {
    fs::read(path)?.try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{description} must contain exactly {N} raw bytes"),
        )
    })
}

fn public_key(path: &Path) -> io::Result<VerifyingKey> {
    VerifyingKey::from_bytes(&read_bytes(path, "Public key")?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid Ed25519 public key"))
}

fn keygen(private: &Path, public: &Path) -> io::Result<()> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|error| io::Error::other(error.to_string()))?;
    let signing = SigningKey::from_bytes(&seed);
    for path in [private, public] {
        if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
    }
    let mut private_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(private)?;
    let mut public_file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(public)
    {
        Ok(file) => file,
        Err(error) => {
            drop(private_file);
            let _ = fs::remove_file(private);
            return Err(error);
        }
    };
    let result = (|| {
        private_file.write_all(&seed)?;
        private_file.sync_all()?;
        public_file.write_all(signing.verifying_key().as_bytes())?;
        public_file.sync_all()
    })();
    if result.is_err() {
        drop(private_file);
        drop(public_file);
        let _ = fs::remove_file(private);
        let _ = fs::remove_file(public);
    }
    result
}

fn sign(private: &Path, public: &Path, feed: &Path, output: &Path) -> io::Result<()> {
    let signing = SigningKey::from_bytes(&read_bytes(private, "Private key seed")?);
    if signing.verifying_key() != public_key(public)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Private key does not match the trusted public key; refusing to sign",
        ));
    }
    let signature = signing.sign(&fs::read(feed)?);
    fs::write(output, signature.to_bytes())
}

fn verify(public: &Path, feed: &Path, signature: &Path) -> io::Result<()> {
    let signature = Signature::from_bytes(&read_bytes(signature, "Signature")?);
    public_key(public)?
        .verify_strict(&fs::read(feed)?, &signature)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Update signature is invalid"))
}

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [command, private, public] if command == "keygen" => {
            keygen(Path::new(private), Path::new(public))
        }
        [command, private, public, feed, signature] if command == "sign" => sign(
            Path::new(private),
            Path::new(public),
            Path::new(feed),
            Path::new(signature),
        ),
        [command, public, feed, signature] if command == "verify" => {
            verify(Path::new(public), Path::new(feed), Path::new(signature))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Usage: sign-update keygen <private> <public> | sign <private> <public> <feed> <sig> | verify <public> <feed> <sig>",
        )),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("sign-update: {error}");
        std::process::exit(1);
    }
}
