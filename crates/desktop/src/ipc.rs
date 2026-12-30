use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    thread,
};

use iced::futures::sink::SinkExt;
use iced::{Subscription, stream};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum Command {
    ToggleClipboardHistory,
    FavoriteClipboardHistory,
    ToggleMainWindow,
    ShowMainWindow,
    RunAction(uuid::Uuid),
}

#[derive(Debug, Clone)]
pub struct Invocation {
    pub command: Command,
    pub activation_token: Option<String>,
}

struct CommandBridge {
    receiver: Mutex<Option<mpsc::UnboundedReceiver<Invocation>>>,
}

static COMMANDS: OnceLock<CommandBridge> = OnceLock::new();

pub fn socket_path(data_dir: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        data_dir.join("thandy.sock")
    }
    #[cfg(not(unix))]
    {
        data_dir.join("thandy.port")
    }
}

pub fn forward_existing(
    path: &Path,
    command: Command,
    activation_token: Option<&str>,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;

        let mut socket = UnixStream::connect(path).map_err(|error| error.to_string())?;
        let mut message = command_name(command);
        if let Some(token) = activation_token.filter(|token| !token.is_empty()) {
            message.push('\n');
            message.push_str(token);
        }
        socket
            .write_all(message.as_bytes())
            .map_err(|error| error.to_string())?;
        socket
            .shutdown(std::net::Shutdown::Write)
            .map_err(|error| error.to_string())?;
        let mut response = String::new();
        socket
            .read_to_string(&mut response)
            .map_err(|error| error.to_string())?;
        if response != "ok" {
            return Err("The running Thandy instance did not accept the command.".to_owned());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tcp::forward(path, command, activation_token)
    }
}

pub fn start_server(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixListener;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let listener = match UnixListener::bind(path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                #[cfg(unix)]
                if std::os::unix::net::UnixStream::connect(path).is_ok() {
                    return Err("Another Thandy instance is already running.".to_owned());
                }
                fs::remove_file(path).map_err(|error| error.to_string())?;
                UnixListener::bind(path).map_err(|error| error.to_string())?
            }
            Err(error) => return Err(error.to_string()),
        };
        let (sender, receiver) = mpsc::unbounded_channel();
        COMMANDS
            .set(CommandBridge {
                receiver: Mutex::new(Some(receiver)),
            })
            .map_err(|_| "The local command server has already been started.".to_owned())?;
        thread::Builder::new()
            .name("thandy-local-command-server".to_owned())
            .spawn(move || {
                for mut socket in listener.incoming().flatten() {
                    let mut command = String::new();
                    if socket.read_to_string(&mut command).is_err() {
                        continue;
                    }
                    let accepted = parse_invocation(&command)
                        .is_some_and(|invocation| sender.send(invocation).is_ok());
                    let _ = socket.write_all(if accepted { b"ok" } else { b"error" });
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let listener = tcp::bind(path)?;
        let (sender, receiver) = mpsc::unbounded_channel();
        COMMANDS
            .set(CommandBridge {
                receiver: Mutex::new(Some(receiver)),
            })
            .map_err(|_| "The local command server has already been started.".to_owned())?;
        thread::Builder::new()
            .name("thandy-local-command-server".to_owned())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    tcp::dispatch(stream, &sender);
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

fn parse_invocation(message: &str) -> Option<Invocation> {
    let trimmed = message.trim_end_matches('\n');
    let (name, token) = trimmed
        .split_once('\n')
        .map_or((trimmed.trim(), None), |(name, token)| {
            (name, (!token.is_empty()).then(|| token.to_owned()))
        });
    parse_command(name.trim()).map(|command| Invocation {
        command,
        activation_token: token,
    })
}

/// Loopback TCP fallback used on Windows/macOS, where Thandy writes the chosen
/// port to `<data_dir>/thandy.port` and forwards commands over localhost.
#[cfg_attr(unix, allow(dead_code))]
mod tcp {
    use super::*;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::time::Duration;

    pub fn bind(port_file: &Path) -> Result<TcpListener, String> {
        if let Some(parent) = port_file.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        if port_file.exists() {
            if let Ok(port) = read_port(port_file)
                && TcpStream::connect_timeout(
                    &SocketAddr::from(([127, 0, 0, 1], port)),
                    Duration::from_millis(300),
                )
                .is_ok()
            {
                return Err("Another Thandy instance is already running.".to_owned());
            }
            let _ = fs::remove_file(port_file);
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|error| error.to_string())?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        fs::write(port_file, port.to_string()).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(port_file, fs::Permissions::from_mode(0o600));
        }
        Ok(listener)
    }

    pub fn read_port(port_file: &Path) -> Result<u16, String> {
        fs::read_to_string(port_file)
            .map_err(|error| error.to_string())?
            .trim()
            .parse()
            .map_err(|error| format!("Invalid local IPC port file: {error}"))
    }

    pub fn forward(
        port_file: &Path,
        command: Command,
        activation_token: Option<&str>,
    ) -> Result<(), String> {
        let mut message = command_name(command);
        if let Some(token) = activation_token.filter(|token| !token.is_empty()) {
            message.push('\n');
            message.push_str(token);
        }
        let port = read_port(port_file)?;
        let mut stream = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(2),
        )
        .map_err(|error| error.to_string())?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        stream
            .write_all(message.as_bytes())
            .map_err(|error| error.to_string())?;
        stream
            .shutdown(std::net::Shutdown::Write)
            .map_err(|error| error.to_string())?;
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .map_err(|error| error.to_string())?;
        if response != "ok" {
            return Err("The running Thandy instance did not accept the command.".to_owned());
        }
        Ok(())
    }

    pub fn dispatch(mut stream: TcpStream, sender: &mpsc::UnboundedSender<Invocation>) {
        let mut command = String::new();
        if stream.read_to_string(&mut command).is_err() {
            return;
        }
        let accepted =
            parse_invocation(&command).is_some_and(|invocation| sender.send(invocation).is_ok());
        let _ = stream.write_all(if accepted { b"ok" } else { b"error" });
    }
}

pub fn subscription() -> Subscription<Invocation> {
    Subscription::run(event_stream)
}

fn event_stream() -> impl iced::futures::Stream<Item = Invocation> {
    stream::channel(16, async |mut output| {
        let Some(commands) = COMMANDS.get() else {
            return;
        };
        let mut receiver = {
            let Ok(mut receiver) = commands.receiver.lock() else {
                return;
            };
            let Some(receiver) = receiver.take() else {
                return;
            };
            receiver
        };
        while let Some(command) = receiver.recv().await {
            if output.send(command).await.is_err() {
                break;
            }
        }
    })
}

fn command_name(command: Command) -> String {
    match command {
        Command::ToggleClipboardHistory => "toggle-clipboard-history".to_owned(),
        Command::FavoriteClipboardHistory => "favorite-clipboard-history".to_owned(),
        Command::ToggleMainWindow => "toggle-main-window".to_owned(),
        Command::ShowMainWindow => "show-main-window".to_owned(),
        Command::RunAction(id) => format!("run-action:{id}"),
    }
}

fn parse_command(value: &str) -> Option<Command> {
    match value {
        "toggle-clipboard-history" => Some(Command::ToggleClipboardHistory),
        "favorite-clipboard-history" => Some(Command::FavoriteClipboardHistory),
        "toggle-main-window" => Some(Command::ToggleMainWindow),
        "show-main-window" => Some(Command::ShowMainWindow),
        value => value
            .strip_prefix("run-action:")
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .map(Command::RunAction),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_and_optional_activation_tokens() {
        let invocation = parse_invocation("toggle-main-window\nactivation-token").unwrap();
        assert!(matches!(invocation.command, Command::ToggleMainWindow));
        assert_eq!(
            invocation.activation_token.as_deref(),
            Some("activation-token")
        );
        let id = uuid::Uuid::new_v4();
        let invocation = parse_invocation(&format!("run-action:{id}")).unwrap();
        assert!(matches!(invocation.command, Command::RunAction(value) if value == id));
        assert!(invocation.activation_token.is_none());
        assert!(parse_invocation("unknown-command").is_none());
    }

    #[test]
    fn tcp_backend_forwards_commands_and_cleans_up_stale_port_files() {
        let directory =
            std::env::temp_dir().join(format!("thandy-ipc-tcp-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let port_file = directory.join("thandy.port");
        let listener = tcp::bind(&port_file).unwrap();
        assert!(
            tcp::bind(&port_file).is_err(),
            "live instance must be detected"
        );

        let (sender, mut receiver) = mpsc::unbounded_channel();
        let worker = thread::spawn(move || {
            // The live-instance probe above opens and closes one connection;
            // the following forwarded command is the second one.
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                tcp::dispatch(stream, &sender);
            }
        });
        tcp::forward(&port_file, Command::ToggleMainWindow, Some("token-123")).unwrap();
        let invocation = receiver.blocking_recv().expect("command delivered");
        assert!(matches!(invocation.command, Command::ToggleMainWindow));
        assert_eq!(invocation.activation_token.as_deref(), Some("token-123"));
        worker.join().unwrap();

        // The listener is closed now; the leftover port file is stale and the
        // next instance must remove it and bind successfully.
        let replacement = tcp::bind(&port_file).expect("stale port file is replaced");
        assert!(port_file.exists());
        drop(replacement);
        let _ = fs::remove_dir_all(directory);
    }
}
