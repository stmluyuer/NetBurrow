use std::{net::SocketAddr, path::PathBuf, process::ExitCode};

use netburrow_relay::{AllowedGroups, Config, LanConfig, LanPublicConfig, init_lan_identity, serve, serve_with_lan};

const USAGE: &str = "usage: netburrow-relay [--bind ADDRESS] [--max-clients COUNT] --allowed-groups-file PATH [--check-config]\n\
        optional LAN: --lan-bind ADDRESS --lan-allowed-groups-file PATH --lan-cert PATH --lan-key PATH\n\
        optional public LAN: --lan-public-bind ADDRESS --lan-public-address ADDRESS\n\
        netburrow-relay init-lan-identity --directory PATH --address HOST:PORT --tls-name NAME";

enum Action {
    Serve {
        config: Config,
        lan: Option<LanConfig>,
        check: bool,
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
        Action::Serve { config, lan, check: true } => {
            let result = match lan {
                Some(lan) => config.validate_with_lan(&lan),
                None => config.validate(),
            };
            if result.is_ok() {
                println!("configuration is valid");
            }
            (result, "invalid configuration")
        }
        Action::Serve { config, lan, check: false } => {
            let result = match lan {
                Some(lan) => serve_with_lan(config, lan, shutdown_signal()).await,
                None => serve(config, shutdown_signal()).await,
            };
            (result, "relay failed")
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
    let mut lan_bind = None;
    let mut lan_groups_path = None;
    let mut lan_cert = None;
    let mut lan_key = None;
    let mut lan_public_bind = None;
    let mut lan_public_address = None;
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "init-lan-identity") {
        args.next();
        return parse_identity_args(args);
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
            "--help" | "-h" => return Err(String::new()),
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
    Ok(Action::Serve { config, lan, check })
}

fn parse_identity_args(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    let mut directory = None;
    let mut address = None;
    let mut tls_name = None;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--directory" => directory = Some(PathBuf::from(args.next().ok_or("--directory needs a path")?)),
            "--address" => address = Some(args.next().ok_or("--address needs HOST:PORT")?),
            "--tls-name" => tls_name = Some(args.next().ok_or("--tls-name needs a name")?),
            "--help" | "-h" => return Ok(Action::Help),
            _ => return Err("unknown LAN identity argument".into()),
        }
    }
    Ok(Action::InitLanIdentity {
        directory: directory.ok_or("--directory is required")?,
        address: address.ok_or("--address is required")?,
        tls_name: tls_name.ok_or("--tls-name is required")?,
    })
}
