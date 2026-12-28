use std::{net::SocketAddr, path::PathBuf, process::ExitCode};

use netburrow_relay::{
    AllowedGroups, Config, LanConfig, LanPublicConfig, SteamTlsConfig,
    init_lan_identity, init_steam_identity, serve_configured,
};

const USAGE: &str = "usage: netburrow-relay [--bind ADDRESS] [--max-clients COUNT] --allowed-groups-file PATH [--check-config]\n\
        optional Steam TLS: --steam-bind ADDRESS --steam-cert DER --steam-key PKCS8-DER [--steam-chain DER]... [--steam-relay-only]\n\
        netburrow-relay init-steam-identity --directory PATH --address HOST:PORT --tls-name NAME [--stun IP:PORT]...\n\
        optional LAN: --lan-bind ADDRESS --lan-allowed-groups-file PATH --lan-cert PATH --lan-key PATH\n\
        optional public LAN: --lan-public-bind ADDRESS --lan-public-address ADDRESS\n\
        netburrow-relay init-lan-identity --directory PATH --address HOST:PORT --tls-name NAME";

enum Action {
    Serve {
        config: Config,
        lan: Option<LanConfig>,
        tls: Option<SteamTlsConfig>,
        check: bool,
    },
    InitSteamIdentity {
        directory: PathBuf,
        address: String,
        tls_name: String,
        stun: Vec<SocketAddr>,
    },
    InitLanIdentity {
        directory: PathBuf,
        address: String,
        tls_name: String,
    },
    Help,
}

#[tokio::main]
async fn main() -> ExitCode {
    let action = match parse_args() {
        Ok(action) => action,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let (result, context) = match action {
        Action::Serve { config, lan, tls, check: true } => {
            let result = match &lan {
                Some(lan) => config.validate_with_lan(lan),
                None => config.validate(),
            }.and_then(|_| match tls {
                Some(tls) => tls.validate(&config, lan.as_ref()),
                None => Ok(()),
            });
            if result.is_ok() {
                println!("configuration is valid");
            }
            (result, "invalid configuration")
        }
        Action::Serve { config, lan, tls, check: false } => {
            let result = serve_configured(config, lan, tls, shutdown_signal()).await;
            (result, "relay failed")
        }
        Action::InitSteamIdentity { directory, address, tls_name, stun } => {
            let result = init_steam_identity(&directory, &address, &tls_name, &stun);
            if result.is_ok() {
                println!("created steam-cert.der, steam-key.der and steam-server.txt; distribute steam-server.txt only");
            }
            (result, "Steam TLS identity initialization failed")
        }
        Action::InitLanIdentity { directory, address, tls_name } => {
            let result = init_lan_identity(&directory, &address, &tls_name);
            if result.is_ok() {
                println!("created lan-cert.der, lan-key.der and lan-server.json");
            }
            (result, "LAN identity initialization failed")
        }
        Action::Help => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{context}: {error}");
            ExitCode::FAILURE
        },
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    result = tokio::signal::ctrl_c() => {
                        if let Err(error) = result { eprintln!("shutdown signal failed: {error}"); }
                    }
                    _ = terminate.recv() => {}
                }
            }
            Err(error) => eprintln!("cannot install termination handler: {error}"),
        }
    }
    #[cfg(not(unix))]
    if let Err(error) = tokio::signal::ctrl_c().await {
        eprintln!("shutdown signal failed: {error}");
    }
}

fn parse_args() -> Result<Action, String> {
    let mut config = Config::default();
    let mut check = false;
    let mut allowed_groups_path = None;
    let mut steam_bind = None;
    let mut steam_cert = None;
    let mut steam_key = None;
    let mut chain = Vec::new();
    let mut direct = true;
    let mut lan_bind = None;
    let mut lan_groups_path = None;
    let mut lan_cert = None;
    let mut lan_key = None;
    let mut lan_public_bind = None;
    let mut lan_public_address = None;
    let mut args = std::env::args().skip(1).peekable();
    if matches!(args.peek().map(String::as_str), Some("init-lan-identity" | "init-steam-identity")) {
        let steam = args.next().as_deref() == Some("init-steam-identity");
        return parse_identity_args(args, steam);
    }
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--bind" => {
                config.bind = args
                    .next()
                    .ok_or("--bind needs an address")?
                    .parse::<SocketAddr>()
                    .map_err(|_| "invalid --bind address")?
            }
            "--max-clients" => {
                config.max_clients = args
                    .next()
                    .ok_or("--max-clients needs a value")?
                    .parse()
                    .map_err(|_| "invalid --max-clients value")?
            }
            "--allowed-groups-file" => {
                allowed_groups_path =
                    Some(PathBuf::from(args.next().ok_or("--allowed-groups-file needs a path")?));
            }
            "--steam-bind" if steam_bind.is_none() => {
                steam_bind = Some(args.next().ok_or("--steam-bind needs an address")?
                    .parse::<SocketAddr>().map_err(|_| "invalid Steam TLS bind address")?);
            }
            "--steam-cert" if steam_cert.is_none() => {
                steam_cert = Some(PathBuf::from(args.next().ok_or("--steam-cert needs a path")?));
            }
            "--steam-key" if steam_key.is_none() => {
                steam_key = Some(PathBuf::from(args.next().ok_or("--steam-key needs a path")?));
            }
            "--steam-chain" => chain.push(PathBuf::from(args.next().ok_or("--steam-chain needs a path")?)),
            "--steam-relay-only" => direct = false,
            "--lan-bind" => {
                lan_bind = Some(args.next()
                    .ok_or("--lan-bind needs an address")?
                    .parse::<SocketAddr>()
                    .map_err(|_| "invalid --lan-bind address")?);
            }
            "--lan-allowed-groups-file" => {
                lan_groups_path = Some(PathBuf::from(
                    args.next().ok_or("--lan-allowed-groups-file needs a path")?,
                ));
            }
            "--lan-cert" => {
                lan_cert = Some(PathBuf::from(args.next().ok_or("--lan-cert needs a path")?));
            }
            "--lan-key" => {
                lan_key = Some(PathBuf::from(args.next().ok_or("--lan-key needs a path")?));
            }
            "--lan-public-bind" => {
                lan_public_bind = Some(args.next()
                    .ok_or("--lan-public-bind needs an address")?
                    .parse::<SocketAddr>()
                    .map_err(|_| "invalid --lan-public-bind address")?);
            }
            "--lan-public-address" => {
                lan_public_address = Some(args.next()
                    .ok_or("--lan-public-address needs an address")?
                    .parse::<SocketAddr>()
                    .map_err(|_| "invalid --lan-public-address address")?);
            }
            "--check-config" => check = true,
            "--help" | "-h" => return Ok(Action::Help),
            _ => return Err("unknown argument".into()),
        }
    }
    let public = match (lan_public_bind, lan_public_address) {
        (None, None) => None,
        (Some(bind), Some(address)) => Some(LanPublicConfig { bind, address }),
        _ => return Err("public LAN requires --lan-public-bind and --lan-public-address".into()),
    };
    let lan = match (lan_bind, lan_groups_path, lan_cert, lan_key) {
        (None, None, None, None) if public.is_none() => None,
        (Some(bind), Some(groups_path), Some(cert), Some(key)) => {
            let allowed_groups = AllowedGroups::from_file(&groups_path)
                .map_err(|error| format!("invalid LAN allowed-groups file: {error}"))?;
            Some(LanConfig { bind, allowed_groups, cert, key, public })
        }
        _ => return Err("LAN requires --lan-bind, --lan-allowed-groups-file, --lan-cert and --lan-key".into()),
    };
    let path = allowed_groups_path.ok_or("--allowed-groups-file is required")?;
    config.allowed_groups =
        AllowedGroups::from_file(&path).map_err(|error| error.to_string())?;
    let tls = match (steam_bind, steam_cert, steam_key) {
        (None, None, None) if chain.is_empty() && direct => None,
        (Some(bind), Some(cert), Some(key)) => Some(SteamTlsConfig { bind, cert, chain, key, direct }),
        _ => return Err("Steam TLS requires --steam-bind, --steam-cert and --steam-key".into()),
    };
    Ok(Action::Serve { config, lan, tls, check })
}

fn parse_identity_args(mut args: impl Iterator<Item = String>, steam: bool) -> Result<Action, String> {
    let mut directory = None;
    let mut address = None;
    let mut tls_name = None;
    let mut stun = Vec::new();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--directory" => directory = Some(PathBuf::from(args.next().ok_or("--directory needs a path")?)),
            "--address" => address = Some(args.next().ok_or("--address needs HOST:PORT")?),
            "--tls-name" => tls_name = Some(args.next().ok_or("--tls-name needs a name")?),
            "--stun" if steam => stun.push(args.next().ok_or("--stun needs IP:PORT")?
                .parse::<SocketAddr>().map_err(|_| "invalid --stun IP:PORT")?),
            "--help" | "-h" => return Ok(Action::Help),
            _ => return Err("unknown identity argument".into()),
        }
    }
    let directory = directory.ok_or("--directory is required")?;
    let address = address.ok_or("--address is required")?;
    let tls_name = tls_name.ok_or("--tls-name is required")?;
    Ok(if steam {
        Action::InitSteamIdentity { directory, address, tls_name, stun }
    } else {
        Action::InitLanIdentity { directory, address, tls_name }
    })
}
