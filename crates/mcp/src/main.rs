//! Command-line entry point for the Thandy MCP server.

use std::{
    net::{SocketAddr, ToSocketAddrs},
    path::PathBuf,
    process::ExitCode,
};

use serde_json::json;
use thandy_mcp::{
    security::Scopes,
    server::ServerConfig,
    service::McpService,
    transports::{run_http, run_stdio, run_unix},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportKind {
    Stdio,
    Http,
    Unix,
}

impl TransportKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Unix => "unix",
        }
    }
}

#[derive(Debug)]
enum Mode {
    Stdio,
    Http(String),
    Unix(PathBuf),
    SessionsCreate,
    SessionsList { include_revoked: bool },
    SessionsRevoke { session_id: String },
    Help,
}

#[derive(Debug)]
struct Options {
    mode: Mode,
    data_dir: Option<PathBuf>,
    scopes: String,
    label: Option<String>,
    client: Option<String>,
    token: Option<String>,
    session_id: Option<String>,
    rate_limit: Option<u32>,
    include_revoked: bool,
    show_token: bool,
    positional: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::Stdio,
            data_dir: None,
            scopes: String::new(),
            label: None,
            client: None,
            token: None,
            session_id: None,
            rate_limit: None,
            include_revoked: false,
            show_token: false,
            positional: Vec::new(),
        }
    }
}

fn default_data_dir() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("THANDY_DATA_DIR") {
        return Ok(PathBuf::from(path));
    }
    directories::ProjectDirs::from("com", "Thandy", "Thandy")
        .map(|dirs| dirs.data_dir().to_path_buf())
        .ok_or_else(|| "could not determine the Thandy data directory".to_owned())
}

fn usage() -> &'static str {
    "thandy-mcp — Model Context Protocol server for Thandy\n\
     \n\
     USAGE:\n\
       thandy-mcp [--stdio] [OPTIONS]\n\
       thandy-mcp --http <ADDR> [OPTIONS]\n\
       thandy-mcp --unix-socket <PATH> [OPTIONS]\n\
       thandy-mcp sessions create [--label <LABEL>] [--client <NAME>] [--transport <NAME>] [--scopes <LIST>]\n\
       thandy-mcp sessions list [--include-revoked]\n\
       thandy-mcp sessions revoke <SESSION_ID>\n\
     \n\
     OPTIONS:\n\
       --stdio                 Serve newline-delimited JSON-RPC on stdin/stdout (default)\n\
       --http <ADDR>           Serve Streamable HTTP on a loopback address (use :0 for a free port)\n\
       --unix-socket <PATH>    Serve newline-delimited JSON-RPC on a Unix socket (mode 0600)\n\
       --data-dir <DIR>        Thandy data directory (default: platform data dir; or THANDY_DATA_DIR)\n\
       --scopes <LIST>         Comma-separated capabilities for a new session (default: all)\n\
       --label <LABEL>         Label for a newly created session\n\
       --client <NAME>         Client name recorded for a newly created session\n\
       --token <TOKEN>         Authenticate an existing session instead of creating one\n\
       --session-id <ID>       Expected session id when authenticating with --token\n\
       --rate-limit <N>        Requests per minute per session (0 disables; default 600)\n\
       --show-token            Print the created session token (also sent to stderr by default)\n\
       -h, --help              Show this help\n\
     \n\
     Sessions created automatically print THANDY_MCP_TOKEN and THANDY_MCP_SESSION_ID\n\
     on stderr. Never write the token to stdout because stdout carries MCP frames."
}

fn parse_args(args: Vec<String>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut iter = args.into_iter().peekable();
    let mut explicit_mode: Option<Mode> = None;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(Options {
                    mode: Mode::Help,
                    ..options
                });
            }
            "--stdio" => {
                if explicit_mode.is_some() {
                    return Err(
                        "choose only one transport (--stdio, --http or --unix-socket)".to_owned(),
                    );
                }
                explicit_mode = Some(Mode::Stdio);
            }
            "--http" => {
                if explicit_mode.is_some() {
                    return Err(
                        "choose only one transport (--stdio, --http or --unix-socket)".to_owned(),
                    );
                }
                let value = iter.next().ok_or_else(|| {
                    "--http requires an address such as 127.0.0.1:8787".to_owned()
                })?;
                explicit_mode = Some(Mode::Http(value));
            }
            "--unix-socket" => {
                if explicit_mode.is_some() {
                    return Err(
                        "choose only one transport (--stdio, --http or --unix-socket)".to_owned(),
                    );
                }
                let value = iter
                    .next()
                    .ok_or_else(|| "--unix-socket requires a path".to_owned())?;
                explicit_mode = Some(Mode::Unix(PathBuf::from(value)));
            }
            "--data-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--data-dir requires a path".to_owned())?;
                options.data_dir = Some(PathBuf::from(value));
            }
            "--scopes" => {
                options.scopes = iter
                    .next()
                    .ok_or_else(|| "--scopes requires a comma-separated list".to_owned())?;
            }
            "--label" | "--session-label" => {
                options.label = Some(
                    iter.next()
                        .ok_or_else(|| "--label requires a value".to_owned())?,
                );
            }
            "--client" | "--client-name" => {
                options.client = Some(
                    iter.next()
                        .ok_or_else(|| "--client requires a value".to_owned())?,
                );
            }
            "--token" => {
                options.token = Some(
                    iter.next()
                        .ok_or_else(|| "--token requires a value".to_owned())?,
                );
            }
            "--session-id" => {
                options.session_id = Some(
                    iter.next()
                        .ok_or_else(|| "--session-id requires a value".to_owned())?,
                );
            }
            "--rate-limit" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--rate-limit requires a number".to_owned())?;
                options.rate_limit = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --rate-limit '{value}'"))?,
                );
            }
            "--show-token" => options.show_token = true,
            "--include-revoked" => options.include_revoked = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{other}'"));
            }
            other => options.positional.push(other.to_owned()),
        }
    }
    if options.positional.first().map(String::as_str) == Some("sessions")
        || options.positional.first().map(String::as_str) == Some("session")
    {
        if explicit_mode.is_some() {
            return Err("sessions subcommands cannot be combined with a transport".to_owned());
        }
        let rest = &options.positional[1..];
        let mode = match rest.first().map(String::as_str) {
            Some("create") => Mode::SessionsCreate,
            Some("list") | Some("ls") => Mode::SessionsList {
                include_revoked: options.include_revoked,
            },
            Some("revoke") => {
                let session_id = rest
                    .get(1)
                    .cloned()
                    .ok_or_else(|| "sessions revoke requires a <SESSION_ID>".to_owned())?;
                Mode::SessionsRevoke { session_id }
            }
            other => {
                return Err(format!(
                    "unknown sessions subcommand '{}'; expected create, list or revoke",
                    other.unwrap_or_default()
                ));
            }
        };
        if rest.len() > 2 {
            return Err("too many positional arguments".to_owned());
        }
        return Ok(Options { mode, ..options });
    }
    if !options.positional.is_empty() {
        return Err(format!(
            "unexpected positional argument '{}'",
            options.positional[0]
        ));
    }
    options.mode = explicit_mode.unwrap_or(Mode::Stdio);
    Ok(options)
}

fn transport_kind(mode: &Mode) -> TransportKind {
    match mode {
        Mode::Stdio => TransportKind::Stdio,
        Mode::Http(_) => TransportKind::Http,
        Mode::Unix(_) => TransportKind::Unix,
        _ => TransportKind::Stdio,
    }
}

fn resolve_http_address(input: &str) -> Result<SocketAddr, String> {
    let addresses: Vec<SocketAddr> = input
        .to_socket_addrs()
        .map_err(|error| format!("invalid --http address '{input}': {error}"))?
        .collect();
    let address = addresses
        .into_iter()
        .find(|address| address.ip().is_loopback())
        .ok_or_else(|| format!("refusing to bind MCP HTTP to non-loopback address '{input}'"))?;
    Ok(address)
}

fn emit_session_credentials(session_id: &str, token: Option<&str>) {
    eprintln!("THANDY_MCP_SESSION_ID={session_id}");
    if let Some(token) = token {
        eprintln!("THANDY_MCP_TOKEN={token}");
    }
}

fn run_sessions(service: &std::sync::Arc<McpService>, options: &Options) -> Result<String, String> {
    match &options.mode {
        Mode::SessionsCreate => {
            let scopes = Scopes::parse(&options.scopes).map_err(|error| error.to_string())?;
            let label = options
                .label
                .clone()
                .unwrap_or_else(|| "CLI session".to_owned());
            let client = options
                .client
                .clone()
                .unwrap_or_else(|| "thandy-mcp CLI".to_owned());
            let (session, token) = service
                .create_session(&label, &client, "cli", &scopes)
                .map_err(|error| error.to_string())?;
            Ok(serde_json::to_string_pretty(&json!({
                "session": session,
                "token": token
            }))
            .unwrap_or_else(|_| "{}".to_owned()))
        }
        Mode::SessionsList { include_revoked } => {
            let sessions = service
                .with_storage(|storage| Ok(storage.list_mcp_sessions(*include_revoked)?))
                .map_err(|error| error.to_string())?;
            Ok(serde_json::to_string_pretty(&sessions).unwrap_or_else(|_| "[]".to_owned()))
        }
        Mode::SessionsRevoke { session_id } => {
            let revoked = service
                .revoke_session(session_id)
                .map_err(|error| error.to_string())?;
            Ok(serde_json::to_string_pretty(&json!({
                "session_id": session_id,
                "revoked": revoked
            }))
            .unwrap_or_else(|_| "{}".to_owned()))
        }
        _ => Err("not a sessions subcommand".to_owned()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse_args(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("thandy-mcp: {error}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };
    if matches!(options.mode, Mode::Help) {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    let data_dir = match options
        .data_dir
        .clone()
        .map(Ok)
        .unwrap_or_else(default_data_dir)
    {
        Ok(path) => path,
        Err(error) => {
            eprintln!("thandy-mcp: {error}");
            return ExitCode::from(2);
        }
    };
    let service = match McpService::open(&data_dir) {
        Ok(service) => service,
        Err(error) => {
            eprintln!("thandy-mcp: could not open {}: {error}", data_dir.display());
            return ExitCode::from(1);
        }
    };
    if matches!(
        options.mode,
        Mode::SessionsCreate | Mode::SessionsList { .. } | Mode::SessionsRevoke { .. }
    ) {
        return match run_sessions(&service, &options) {
            Ok(output) => {
                println!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("thandy-mcp: {error}");
                ExitCode::from(1)
            }
        };
    }

    let transport = transport_kind(&options.mode);
    let (session_id, created_token) = match (&options.token, &options.session_id) {
        (Some(token), session_id) => match service.authenticate(token, session_id.as_deref()) {
            Ok(session) => (session.id, None),
            Err(error) => {
                eprintln!("thandy-mcp: authentication failed: {error}");
                return ExitCode::from(1);
            }
        },
        (None, Some(_)) => {
            eprintln!("thandy-mcp: --session-id requires --token");
            return ExitCode::from(2);
        }
        (None, None) => {
            let scopes = match Scopes::parse(&options.scopes) {
                Ok(scopes) => scopes,
                Err(error) => {
                    eprintln!("thandy-mcp: {error}");
                    return ExitCode::from(2);
                }
            };
            let label = options
                .label
                .clone()
                .unwrap_or_else(|| format!("{} session", transport.as_str()));
            let client = options
                .client
                .clone()
                .unwrap_or_else(|| "thandy-mcp".to_owned());
            match service.create_session(&label, &client, transport.as_str(), &scopes) {
                Ok((session, token)) => (session.id, Some(token)),
                Err(error) => {
                    eprintln!("thandy-mcp: could not create session: {error}");
                    return ExitCode::from(1);
                }
            }
        }
    };
    if created_token.is_some() || options.show_token {
        emit_session_credentials(&session_id, created_token.as_deref());
    }

    let mut config = ServerConfig::default();
    if let Some(rate) = options.rate_limit {
        config.rate_limit_per_minute = rate;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("thandy-mcp: could not start async runtime: {error}");
            return ExitCode::from(1);
        }
    };

    let result = match &options.mode {
        Mode::Stdio => runtime.block_on(run_stdio(service, session_id, config)),
        Mode::Http(address) => match resolve_http_address(address) {
            Ok(address) => {
                let shutdown = CancellationToken::new();
                let signal_shutdown = shutdown.clone();
                runtime.spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    signal_shutdown.cancel();
                });
                runtime.block_on(run_http(service, address, config, shutdown))
            }
            Err(error) => Err(error),
        },
        Mode::Unix(path) => {
            let shutdown = CancellationToken::new();
            let signal_shutdown = shutdown.clone();
            runtime.spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                signal_shutdown.cancel();
            });
            runtime.block_on(run_unix(
                service,
                session_id,
                path.clone(),
                config,
                shutdown,
            ))
        }
        _ => unreachable!(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("thandy-mcp: {error}");
            ExitCode::from(1)
        }
    }
}
