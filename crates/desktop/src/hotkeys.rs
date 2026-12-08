use std::thread;

use iced::futures::sink::SinkExt;
use iced::{Subscription, stream};
use tokio::sync::mpsc;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub enum Event {
    ToggleClipboardHistory,
    FavoriteClipboardHistory,
    ToggleMainWindow,
    Unavailable(String),
}

pub fn gnome_binding(display: &str) -> Result<String, String> {
    let mut modifiers = Vec::new();
    let mut key = None;
    for part in display.split('+').map(str::trim) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers.push("<Control>"),
            "alt" | "option" => modifiers.push("<Alt>"),
            "shift" => modifiers.push("<Shift>"),
            "super" | "meta" | "command" => modifiers.push("<Super>"),
            _ => {
                if key.is_some() {
                    return Err("Use one key with one or more modifiers.".to_owned());
                }
                if part.len() == 1 && part.as_bytes()[0].is_ascii_alphanumeric() {
                    key = Some(part.to_ascii_lowercase());
                } else if let Some(number) = part
                    .strip_prefix('F')
                    .or_else(|| part.strip_prefix('f'))
                    .and_then(|number| number.parse::<u8>().ok())
                    .filter(|number| (1..=12).contains(number))
                {
                    key = Some(format!("F{number}"));
                } else {
                    return Err("Use a letter, number, or function key (F1–F12).".to_owned());
                }
            }
        }
    }
    if modifiers.is_empty() {
        return Err("Include at least one modifier such as Ctrl or Alt.".to_owned());
    }
    let key = key.ok_or_else(|| "Choose one key after the modifiers.".to_owned())?;
    Ok(format!("{}{key}", modifiers.join("")))
}

/// Builds the command GNOME will run for a global shortcut.
///
/// Prefer the tiny `thandy-ctl` client; fall back to the GUI binary with its
/// long-form flag when the client is not installed next to it.
#[cfg(target_os = "linux")]
fn shortcut_command(control_arguments: &str, desktop_argument: &str) -> String {
    match crate::desktop_integration::control_executable() {
        Some(control) => format!(
            "{} {control_arguments}",
            crate::desktop_integration::desktop_quote(&control)
        ),
        None => {
            let executable = std::env::current_exe().unwrap_or_default();
            format!(
                "{} {desktop_argument}",
                crate::desktop_integration::desktop_quote(&executable)
            )
        }
    }
}

#[cfg(target_os = "linux")]
pub fn configure_gnome_action_shortcut(id: Uuid, name: &str, display: &str) -> Result<(), String> {
    use std::process::Command;

    if std::env::var_os("WAYLAND_DISPLAY").is_none()
        || !std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase()
            .contains("gnome")
    {
        return Err("Custom global shortcuts currently require GNOME on Wayland.".to_owned());
    }
    let binding = gnome_binding(display)?;
    const ROOT_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
    const ITEM_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
    let path = format!(
        "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/thandy-action-{id}/"
    );
    let output = Command::new("gsettings")
        .args(["get", ROOT_SCHEMA, "custom-keybindings"])
        .output()
        .map_err(|error| format!("Could not read GNOME shortcuts: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    let mut paths = String::from_utf8_lossy(&output.stdout)
        .split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if !paths.iter().any(|item| item == &path) {
        paths.push(path.clone());
    }
    let path_array = format!(
        "[{}]",
        paths
            .iter()
            .map(|item| gvariant_string(item))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let schema = format!("{ITEM_SCHEMA}:{path}");
    set_gsetting(&schema, "name", &gvariant_string(name))?;
    set_gsetting(
        &schema,
        "command",
        &gvariant_string(&shortcut_command(
            &format!("run-action {id}"),
            &format!("--run-action {id}"),
        )),
    )?;
    set_gsetting(&schema, "binding", &gvariant_string(&binding))?;
    set_gsetting(ROOT_SCHEMA, "custom-keybindings", &path_array)
}

#[cfg(not(target_os = "linux"))]
pub fn configure_gnome_action_shortcut(
    _id: Uuid,
    _name: &str,
    _display: &str,
) -> Result<(), String> {
    Err("Custom global shortcuts are not available on this platform yet.".to_owned())
}

#[cfg(target_os = "linux")]
pub fn remove_gnome_action_shortcut(id: Uuid) -> Result<(), String> {
    use std::process::Command;

    if std::env::var_os("WAYLAND_DISPLAY").is_none()
        || !std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase()
            .contains("gnome")
    {
        return Ok(());
    }
    const ROOT_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
    const ITEM_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
    let path = format!(
        "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/thandy-action-{id}/"
    );
    let output = Command::new("gsettings")
        .args(["get", ROOT_SCHEMA, "custom-keybindings"])
        .output()
        .map_err(|error| format!("Could not read GNOME shortcuts: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    let paths = String::from_utf8_lossy(&output.stdout)
        .split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .filter(|item| item != &path)
        .collect::<Vec<_>>();
    let path_array = format!(
        "[{}]",
        paths
            .iter()
            .map(|item| gvariant_string(item))
            .collect::<Vec<_>>()
            .join(", ")
    );
    set_gsetting(ROOT_SCHEMA, "custom-keybindings", &path_array)?;
    let schema = format!("{ITEM_SCHEMA}:{path}");
    set_gsetting(&schema, "binding", &gvariant_string(""))?;
    set_gsetting(&schema, "command", &gvariant_string(""))?;
    set_gsetting(&schema, "name", &gvariant_string(""))
}

#[cfg(not(target_os = "linux"))]
pub fn remove_gnome_action_shortcut(_id: Uuid) -> Result<(), String> {
    Ok(())
}

pub fn subscription() -> Subscription<Event> {
    Subscription::run(event_stream)
}

fn event_stream() -> impl iced::futures::Stream<Item = Event> {
    stream::channel(16, async |mut output| {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let worker = thread::Builder::new()
            .name("thandy-global-hotkeys".to_owned())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                    if std::env::var("XDG_CURRENT_DESKTOP")
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains("gnome")
                    {
                        if let Err(error) = configure_gnome_shortcuts() {
                            let _ = sender.send(Event::Unavailable(error));
                        }
                        return;
                    }
                    run_portal(sender);
                    return;
                }
                run_native(sender);
            });

        if let Err(error) = worker {
            let _ = output.send(Event::Unavailable(error.to_string())).await;
            return;
        }

        while let Some(event) = receiver.recv().await {
            if output.send(event).await.is_err() {
                break;
            }
        }
    })
}

#[cfg(target_os = "linux")]
fn run_portal(sender: mpsc::UnboundedSender<Event>) {
    use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
    use iced::futures::StreamExt;

    async fn listen(sender: mpsc::UnboundedSender<Event>) -> Result<(), String> {
        let portal = GlobalShortcuts::new()
            .await
            .map_err(|error| format!("Desktop shortcut portal unavailable: {error}"))?;
        let session = portal
            .create_session()
            .await
            .map_err(|error| format!("Could not create a shortcut session: {error}"))?;
        let shortcuts = [
            NewShortcut::new("clipboard-history", "Open or close clipboard history")
                .preferred_trigger("<Control><Alt>h"),
            NewShortcut::new(
                "favorite-clipboard-history",
                "Favorite the last clipboard item",
            )
            .preferred_trigger("<Control><Alt>f"),
            NewShortcut::new("main-window", "Show or hide Thandy")
                .preferred_trigger("<Control><Alt>k"),
        ];
        let request = portal
            .bind_shortcuts(&session, &shortcuts, None)
            .await
            .map_err(|error| format!("Could not register global shortcuts: {error}"))?;
        request
            .response()
            .map_err(|error| format!("Global shortcut permission was not granted: {error}"))?;

        let mut events = portal
            .receive_activated()
            .await
            .map_err(|error| format!("Could not listen for global shortcuts: {error}"))?;
        while let Some(event) = events.next().await {
            let event = match event.shortcut_id() {
                "clipboard-history" => Event::ToggleClipboardHistory,
                "favorite-clipboard-history" => Event::FavoriteClipboardHistory,
                "main-window" => Event::ToggleMainWindow,
                _ => continue,
            };
            if sender.send(event).is_err() {
                break;
            }
        }
        Ok(())
    }

    let result = iced::futures::executor::block_on(listen(sender.clone()));
    if let Err(portal_error) = result
        && let Err(gnome_error) = configure_gnome_shortcuts()
    {
        let _ = sender.send(Event::Unavailable(format!(
            "{portal_error}; GNOME shortcut setup failed: {gnome_error}"
        )));
    }
}

#[cfg(target_os = "linux")]
pub fn configure_gnome_shortcuts() -> Result<(), String> {
    use std::process::Command;

    if std::env::var_os("WAYLAND_DISPLAY").is_none()
        || !std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase()
            .contains("gnome")
    {
        return Err(
            "The GlobalShortcuts portal is unavailable and this is not a GNOME session.".to_owned(),
        );
    }

    const ROOT_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
    const ITEM_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
    const CLIPBOARD_PATH: &str =
        "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/thandy-clipboard/";
    const MAIN_PATH: &str =
        "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/thandy-main/";
    const FAVORITE_PATH: &str =
        "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/thandy-favorite/";

    let current = Command::new("gsettings")
        .args(["get", ROOT_SCHEMA, "custom-keybindings"])
        .output()
        .map_err(|error| format!("Could not read GNOME shortcuts: {error}"))?;
    if !current.status.success() {
        return Err(String::from_utf8_lossy(&current.stderr).trim().to_owned());
    }
    let output = String::from_utf8_lossy(&current.stdout);
    let mut paths = output
        .split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .filter(|path| path != CLIPBOARD_PATH && path != MAIN_PATH && path != FAVORITE_PATH)
        .collect::<Vec<_>>();
    for path in &paths {
        let schema = format!("{ITEM_SCHEMA}:{path}");
        let binding = get_gsetting(&schema, "binding")?;
        if binding == "<Control><Alt>h"
            || binding == "<Control><Alt>k"
            || binding == "<Control><Alt>f"
        {
            set_gsetting(&schema, "binding", &gvariant_string(""))?;
        }
    }
    paths.push(CLIPBOARD_PATH.to_owned());
    paths.push(MAIN_PATH.to_owned());
    paths.push(FAVORITE_PATH.to_owned());
    let path_array = format!(
        "[{}]",
        paths
            .iter()
            .map(|path| gvariant_string(path))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let shortcuts = [
        (
            CLIPBOARD_PATH,
            "Thandy · Clipboard history",
            shortcut_command("toggle-clipboard-history", "--toggle-clipboard-history"),
            "<Control><Alt>h",
        ),
        (
            MAIN_PATH,
            "Thandy · Show or hide",
            shortcut_command("toggle-main-window", "--toggle-main-window"),
            "<Control><Alt>k",
        ),
        (
            FAVORITE_PATH,
            "Thandy · Favorite last clipboard item",
            shortcut_command("favorite-clipboard-history", "--favorite-clipboard-history"),
            "<Control><Alt>f",
        ),
    ];
    for (path, name, command, binding) in shortcuts {
        let schema = format!("{ITEM_SCHEMA}:{path}");
        set_gsetting(&schema, "name", &gvariant_string(name))?;
        set_gsetting(&schema, "command", &gvariant_string(&command))?;
        set_gsetting(&schema, "binding", &gvariant_string(binding))?;
    }
    set_gsetting(ROOT_SCHEMA, "custom-keybindings", &path_array)
}

#[cfg(not(target_os = "linux"))]
pub fn configure_gnome_shortcuts() -> Result<(), String> {
    Err("Shortcut repair is only available for GNOME sessions.".to_owned())
}

#[cfg(target_os = "linux")]
fn set_gsetting(schema: &str, key: &str, value: &str) -> Result<(), String> {
    use std::process::Command;

    let output = Command::new("gsettings")
        .args(["set", schema, key, value])
        .output()
        .map_err(|error| format!("Could not configure GNOME shortcuts: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

#[cfg(target_os = "linux")]
fn get_gsetting(schema: &str, key: &str) -> Result<String, String> {
    use std::process::Command;

    let output = Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .map_err(|error| format!("Could not inspect GNOME shortcuts: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    let value = String::from_utf8_lossy(&output.stdout);
    Ok(value
        .trim()
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
        .unwrap_or(value.trim())
        .to_owned())
}

#[cfg(target_os = "linux")]
fn gvariant_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn run_native(sender: mpsc::UnboundedSender<Event>) {
    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

    let manager = match GlobalHotKeyManager::new() {
        Ok(manager) => manager,
        Err(error) => {
            let _ = sender.send(Event::Unavailable(format!(
                "Could not start global shortcut service: {error}"
            )));
            return;
        }
    };
    let history = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyH);
    let favorite = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyF);
    let main = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyK);
    if let Err(error) = manager.register(history) {
        let _ = sender.send(Event::Unavailable(format!(
            "Could not register Ctrl+Alt+H: {error}"
        )));
        return;
    }
    if let Err(error) = manager.register(main) {
        let _ = sender.send(Event::Unavailable(format!(
            "Could not register Ctrl+Alt+K: {error}"
        )));
        return;
    }
    if let Err(error) = manager.register(favorite) {
        let _ = sender.send(Event::Unavailable(format!(
            "Could not register Ctrl+Alt+F: {error}"
        )));
        return;
    }

    loop {
        let event = GlobalHotKeyEvent::receiver().recv();
        let Ok(event) = event else {
            let _ = sender.send(Event::Unavailable(
                "The global shortcut event stream ended.".to_owned(),
            ));
            return;
        };
        if event.state != HotKeyState::Pressed {
            continue;
        }
        let event = if event.id == history.id() {
            Event::ToggleClipboardHistory
        } else if event.id == favorite.id() {
            Event::FavoriteClipboardHistory
        } else if event.id == main.id() {
            Event::ToggleMainWindow
        } else {
            continue;
        };
        if sender.send(event).is_err() {
            return;
        }
    }
}
