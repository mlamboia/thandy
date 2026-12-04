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
    data_dir.join("thandy.sock")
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
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        let _ = (path, command, activation_token);
        Err("Local command forwarding is not available on this platform.".to_owned())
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
                    let (name, token) = command
                        .trim_end_matches('\n')
                        .split_once('\n')
                        .map_or((command.trim(), None), |(name, token)| {
                            (name, (!token.is_empty()).then(|| token.to_owned()))
                        });
                    if let Some(command) = parse_command(name.trim()) {
                        let accepted = sender
                            .send(Invocation {
                                command,
                                activation_token: token,
                            })
                            .is_ok();
                        let _ = socket.write_all(if accepted { b"ok" } else { b"error" });
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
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
