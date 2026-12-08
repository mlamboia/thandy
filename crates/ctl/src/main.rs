//! Tiny hotkey client for Thandy.
//!
//! Global shortcuts should not pay the cost of loading a full GUI toolkit,
//! SQLite, fonts and shaders just to talk to an already-running instance. This
//! binary only resolves the data directory, writes one command to the local
//! Unix socket and exits. If no instance is running, it starts the desktop
//! binary in background mode and retries until the socket accepts the command.
//!
//! The client is intentionally dependency-light: it does not link Iced, Tokio,
//! SQLite or the HTTP stack.

use std::{
    env,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
    thread,
    time::{Duration, Instant},
};

use directories::ProjectDirs;

const SPAWN_TIMEOUT: Duration = Duration::from_millis(10_000);
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

fn main() {
    match run() {
        Ok(()) => {}
        Err(error) => {
            eprintln!("thandy-ctl: {error}");
            std::process::exit(1);
        }
    }
}

fn run() -> Result<(), String> {
    let command = parse_args(env::args().skip(1))?;
    let socket = socket_path()?;
    let activation_token = env::var("XDG_ACTIVATION_TOKEN").ok();
    let mut payload = command.message();
    if let Some(token) = activation_token.filter(|token| !token.is_empty()) {
        payload.push('\n');
        payload.push_str(&token);
    }

    if send(&socket, &payload).is_ok() {
        return Ok(());
    }

    if env::var_os("THANDY_CTL_NO_SPAWN").is_some() {
        return Err(format!(
            "no running Thandy instance accepted the command on {}",
            socket.display()
        ));
    }

    spawn_desktop()?;

    let deadline = Instant::now() + SPAWN_TIMEOUT;
    let mut last_error = String::new();
    while Instant::now() < deadline {
        match send(&socket, &payload) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = error,
        }
        thread::sleep(RETRY_INTERVAL);
    }

    Err(format!(
        "Thandy did not become ready within {} ms: {last_error}",
        SPAWN_TIMEOUT.as_millis()
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    ToggleClipboardHistory,
    FavoriteClipboardHistory,
    ToggleMainWindow,
    ShowMainWindow,
    RunAction(String),
}

impl Command {
    fn message(&self) -> String {
        match self {
            Self::ToggleClipboardHistory => "toggle-clipboard-history".to_owned(),
            Self::FavoriteClipboardHistory => "favorite-clipboard-history".to_owned(),
            Self::ToggleMainWindow => "toggle-main-window".to_owned(),
            Self::ShowMainWindow => "show-main-window".to_owned(),
            Self::RunAction(id) => format!("run-action:{id}"),
        }
    }
}

fn parse_args(arguments: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut arguments = arguments.into_iter();
    let Some(argument) = arguments.next() else {
        return Err(usage());
    };
    let argument = argument.trim_start_matches("--");
    match argument {
        "toggle-clipboard-history" => Ok(Command::ToggleClipboardHistory),
        "favorite-clipboard-history" => Ok(Command::FavoriteClipboardHistory),
        "toggle-main-window" => Ok(Command::ToggleMainWindow),
        "show-main-window" => Ok(Command::ShowMainWindow),
        "run-action" => {
            let id = arguments.next().ok_or_else(usage)?;
            parse_action_id(&id)
        }
        value if value.starts_with("run-action:") => parse_action_id(value),
        _ => Err(usage()),
    }
}

fn parse_action_id(value: &str) -> Result<Command, String> {
    let id = value.trim_start_matches("run-action:");
    let id = uuid::Uuid::parse_str(id).map_err(|_| format!("invalid action id: {value}"))?;
    Ok(Command::RunAction(id.to_string()))
}

fn usage() -> String {
    "usage: thandy-ctl <toggle-clipboard-history|favorite-clipboard-history|toggle-main-window|show-main-window|run-action <uuid>>".to_owned()
}

fn socket_path() -> Result<PathBuf, String> {
    let directories = ProjectDirs::from("com", "Thandy", "Thandy")
        .ok_or_else(|| "could not determine the operating-system data directory".to_owned())?;
    Ok(directories.data_dir().join("thandy.sock"))
}

#[cfg(unix)]
fn send(path: &Path, message: &str) -> Result<(), String> {
    use std::os::unix::net::UnixStream;

    let mut socket = UnixStream::connect(path).map_err(|error| error.to_string())?;
    socket
        .set_write_timeout(Some(Duration::from_millis(500)))
        .map_err(|error| error.to_string())?;
    socket
        .set_read_timeout(Some(Duration::from_millis(2_000)))
        .map_err(|error| error.to_string())?;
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
    if response == "ok" {
        Ok(())
    } else {
        Err("the running Thandy instance rejected the command".to_owned())
    }
}

#[cfg(not(unix))]
fn send(_path: &Path, _message: &str) -> Result<(), String> {
    Err("local command forwarding is only available on Unix".to_owned())
}

fn desktop_binary() -> Result<PathBuf, String> {
    if let Ok(current) = env::current_exe() {
        let sibling = current.with_file_name("thandy-desktop");
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    Ok(PathBuf::from("thandy-desktop"))
}

fn spawn_desktop() -> Result<(), String> {
    let binary = desktop_binary()?;
    ProcessCommand::new(&binary)
        .arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("could not start {}: {error}", binary.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prefixed_and_bare_commands() {
        assert_eq!(
            parse_args(["--toggle-clipboard-history".to_owned()]).unwrap(),
            Command::ToggleClipboardHistory
        );
        assert_eq!(
            parse_args(["show-main-window".to_owned()]).unwrap(),
            Command::ShowMainWindow
        );
        assert_eq!(
            parse_args(["toggle-main-window".to_owned()]).unwrap(),
            Command::ToggleMainWindow
        );
    }

    #[test]
    fn parses_action_ids_in_both_forms() {
        let id = "a58f0ce7-44cd-4b2e-9c67-829b3926b1f7";
        let expected = Command::RunAction(id.to_owned());
        assert_eq!(
            parse_args(["run-action".to_owned(), id.to_owned()]).unwrap(),
            expected
        );
        assert_eq!(parse_args([format!("run-action:{id}")]).unwrap(), expected);
        assert!(parse_args(["--run-action".to_owned(), "not-a-uuid".to_owned()]).is_err());
    }

    #[test]
    fn rejects_an_empty_command_line() {
        assert!(parse_args(std::iter::empty()).is_err());
    }
}
