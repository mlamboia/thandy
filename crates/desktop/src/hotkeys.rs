use std::{thread, time::Duration};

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

/// Desktop session families that need different global-shortcut plumbing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopSession {
    GnomeWayland,
    KdeWayland,
    WlrootsWayland,
    OtherWayland,
    Native,
}

impl DesktopSession {
    pub const fn label(self) -> &'static str {
        match self {
            Self::GnomeWayland => "GNOME on Wayland",
            Self::KdeWayland => "KDE Plasma on Wayland",
            Self::WlrootsWayland => "wlroots Wayland",
            Self::OtherWayland => "Wayland",
            Self::Native => "native desktop",
        }
    }
}

/// Classifies a session from `WAYLAND_DISPLAY` and `XDG_CURRENT_DESKTOP`.
pub fn classify_session(wayland: Option<&str>, desktop: &str) -> DesktopSession {
    let Some(wayland) = wayland.filter(|value| !value.trim().is_empty()) else {
        return DesktopSession::Native;
    };
    let _ = wayland;
    let desktop = desktop.to_ascii_lowercase();
    if desktop.contains("gnome") || desktop.contains("unity") || desktop.contains("budgie") {
        DesktopSession::GnomeWayland
    } else if desktop.contains("kde") || desktop.contains("plasma") {
        DesktopSession::KdeWayland
    } else if [
        "sway", "hyprland", "river", "wayfire", "labwc", "wlroots", "niri", "cosmic", "lxqt",
    ]
    .iter()
    .any(|name| desktop.contains(name))
    {
        DesktopSession::WlrootsWayland
    } else {
        DesktopSession::OtherWayland
    }
}

#[cfg(target_os = "linux")]
fn current_session() -> DesktopSession {
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    classify_session(wayland.as_deref(), &desktop)
}

const MODIFIERS: [(&str, &str); 4] = [
    ("Ctrl", "<Control>"),
    ("Alt", "<Alt>"),
    ("Shift", "<Shift>"),
    ("Super", "<Super>"),
];

fn shortcut_parts(display: &str) -> Result<([bool; 4], String), String> {
    let mut modifiers = [false; 4];
    let mut key = None;
    for part in display.split('+').map(str::trim) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers[0] = true,
            "alt" | "option" => modifiers[1] = true,
            "shift" => modifiers[2] = true,
            "super" | "meta" | "command" => modifiers[3] = true,
            _ => {
                if key.is_some() {
                    return Err("Use one key with one or more modifiers.".to_owned());
                }
                if part.len() == 1 && part.as_bytes()[0].is_ascii_alphanumeric() {
                    key = Some(part.to_ascii_uppercase());
                } else if part.eq_ignore_ascii_case("space") {
                    key = Some("Space".to_owned());
                } else if let Some(number) = part
                    .strip_prefix('F')
                    .or_else(|| part.strip_prefix('f'))
                    .and_then(|number| number.parse::<u8>().ok())
                    .filter(|number| (1..=12).contains(number))
                {
                    key = Some(format!("F{number}"));
                } else {
                    return Err("Use a letter, number, Space, or F1–F12.".to_owned());
                }
            }
        }
    }
    if !modifiers.contains(&true) {
        return Err("Include at least one modifier such as Ctrl or Alt.".to_owned());
    }
    let key = key.ok_or_else(|| "Choose one key after the modifiers.".to_owned())?;
    Ok((modifiers, key))
}

pub fn normalize_shortcut(display: &str) -> Result<String, String> {
    let (modifiers, key) = shortcut_parts(display)?;
    let mut parts: Vec<_> = MODIFIERS
        .iter()
        .zip(modifiers)
        .filter_map(|(&(label, _), enabled)| enabled.then_some(label))
        .collect();
    parts.push(&key);
    Ok(parts.join("+"))
}

pub fn gnome_binding(display: &str) -> Result<String, String> {
    let (modifiers, mut key) = shortcut_parts(display)?;
    if !key.starts_with('F') || key.len() == 1 {
        key.make_ascii_lowercase();
    }
    let mut binding = String::new();
    for ((_, modifier), enabled) in MODIFIERS.into_iter().zip(modifiers) {
        if enabled {
            binding.push_str(modifier);
        }
    }
    binding.push_str(&key);
    Ok(binding)
}

#[cfg(target_os = "linux")]
const GNOME_MEDIA_KEYS: &str = "org.gnome.settings-daemon.plugins.media-keys";
#[cfg(target_os = "linux")]
const GNOME_CUSTOM_KEY: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";

/// GNOME custom shortcuts only receive key presses. While a key is held the
/// desktop repeats the shortcut command at the system auto-repeat interval,
/// which lets Thandy infer the release once the repeat stream goes quiet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardRepeat {
    pub enabled: bool,
    pub delay: Duration,
    pub interval: Duration,
}

impl Default for KeyboardRepeat {
    fn default() -> Self {
        Self {
            enabled: true,
            delay: Duration::from_millis(500),
            interval: Duration::from_millis(30),
        }
    }
}

#[cfg(target_os = "linux")]
pub fn keyboard_repeat_settings() -> KeyboardRepeat {
    let read = |key: &str| {
        std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.peripherals.keyboard", key])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let defaults = KeyboardRepeat::default();
    let mut settings = defaults;
    if let Some(value) = read("repeat") {
        settings.enabled = value == "true";
    }
    if let Some(value) = read("delay").and_then(|value| parse_gsettings_millis(&value)) {
        settings.delay = Duration::from_millis(value.clamp(100, 2_000));
    }
    if let Some(value) = read("repeat-interval").and_then(|value| parse_gsettings_millis(&value)) {
        settings.interval = Duration::from_millis(value.clamp(10, 500));
    }
    settings
}

#[cfg(not(target_os = "linux"))]
pub fn keyboard_repeat_settings() -> KeyboardRepeat {
    KeyboardRepeat::default()
}

fn parse_gsettings_millis(value: &str) -> Option<u64> {
    value.split_whitespace().last()?.parse().ok()
}

#[cfg(target_os = "linux")]
fn is_gnome_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("gnome")
}

#[cfg(any(target_os = "linux", test))]
fn same_accelerator(mut accelerator: &str, target: &str) -> bool {
    let mut parts = Vec::new();
    while let Some((modifier, rest)) = accelerator
        .strip_prefix('<')
        .and_then(|part| part.split_once('>'))
    {
        parts.push(if modifier.eq_ignore_ascii_case("primary") {
            "Ctrl"
        } else {
            modifier
        });
        accelerator = rest;
    }
    parts.push(accelerator);
    gnome_binding(&parts.join("+")).is_ok_and(|binding| binding == target)
}

#[cfg(test)]
#[test]
fn gsettings_millisecond_values_parse_uint32_output() {
    assert_eq!(parse_gsettings_millis("uint32 500"), Some(500));
    assert_eq!(parse_gsettings_millis("30"), Some(30));
    assert_eq!(parse_gsettings_millis("invalid"), None);
}

#[cfg(test)]
#[test]
fn gnome_accelerators_compare_aliases_and_modifier_order() {
    let target = gnome_binding("Ctrl+Alt+T").unwrap();
    assert!(same_accelerator("<Primary><Alt>t", &target));
    assert!(same_accelerator("<Alt><Control>T", &target));
    assert!(!same_accelerator("<Shift><Alt><Control>t", &target));
    assert!(!same_accelerator("<Alt>t", &target));
}

#[cfg(target_os = "linux")]
pub fn gnome_shortcut_conflict(editing_id: Option<Uuid>, display: &str) -> Option<String> {
    if !is_gnome_wayland() {
        return None;
    }
    let target = gnome_binding(display).ok()?;
    let read = |args: &[&str]| {
        let output = std::process::Command::new("gsettings")
            .args(args)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    for schema in [
        "org.gnome.desktop.wm.keybindings",
        "org.gnome.mutter.keybindings",
        "org.gnome.mutter.wayland.keybindings",
        "org.gnome.shell.keybindings",
        GNOME_MEDIA_KEYS,
    ] {
        let Some(settings) = read(&["list-recursively", schema]) else {
            continue;
        };
        for line in settings.lines() {
            let mut fields = line.splitn(3, ' ');
            if fields.next() != Some(schema) {
                continue;
            }
            if let (Some(key), Some(value)) = (fields.next(), fields.next())
                && value
                    .split('\'')
                    .skip(1)
                    .step_by(2)
                    .any(|accelerator| same_accelerator(accelerator, &target))
            {
                return Some(format!(
                    "GNOME already uses {display} ({}) in Settings → Keyboard. Choose another shortcut.",
                    key.replace('-', " ")
                ));
            }
        }
    }
    let custom = read(&["get", GNOME_MEDIA_KEYS, "custom-keybindings"])?;
    for path in custom.split('\'').skip(1).step_by(2) {
        if editing_id.is_some_and(|id| path.ends_with(&format!("/thandy-action-{id}/"))) {
            continue;
        }
        let schema = format!("{GNOME_CUSTOM_KEY}:{path}");
        if let Some(binding) = read(&["get", &schema, "binding"])
            && same_accelerator(binding.trim().trim_matches('\''), &target)
        {
            let name = read(&["get", &schema, "name"]).unwrap_or_default();
            let name = name.trim().trim_matches('\'');
            return Some(if name.is_empty() {
                format!(
                    "GNOME already uses {display} for a custom keyboard shortcut. Choose another shortcut."
                )
            } else {
                format!("GNOME already uses {display} for “{name}”. Choose another shortcut.")
            });
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
pub fn gnome_shortcut_conflict(_editing_id: Option<Uuid>, _display: &str) -> Option<String> {
    None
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

    if !is_gnome_wayland() {
        return Err("Custom global shortcuts currently require GNOME on Wayland.".to_owned());
    }
    let binding = gnome_binding(display)?;
    let path = format!(
        "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/thandy-action-{id}/"
    );
    let output = Command::new("gsettings")
        .args(["get", GNOME_MEDIA_KEYS, "custom-keybindings"])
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
    let schema = format!("{GNOME_CUSTOM_KEY}:{path}");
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
    set_gsetting(GNOME_MEDIA_KEYS, "custom-keybindings", &path_array)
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

/// Shortcuts the desktop should bind for the always-available Thandy commands.
pub const KDE_SHORTCUTS: [(&str, &str, &str); 3] = [
    (
        "toggle-clipboard-history",
        "Ctrl+Alt+H",
        "Open or close clipboard history",
    ),
    (
        "favorite-clipboard-history",
        "Ctrl+Alt+F",
        "Favorite the last clipboard item",
    ),
    ("toggle-main-window", "Ctrl+Alt+K", "Show or hide Thandy"),
];

/// KDE's `kglobalshortcutsrc` stores each shortcut as
/// `activator,default,description`.
pub fn kde_shortcut_value(accelerator: &str, description: &str) -> String {
    format!("{accelerator},none,{description}")
}

/// Re-applies the desktop bindings for the current session. Native sessions
/// (X11, Windows, macOS) register through `global-hotkey` at startup and do not
/// need a repair step.
pub fn refresh_shortcuts() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        match current_session() {
            DesktopSession::GnomeWayland => configure_gnome_shortcuts(),
            DesktopSession::KdeWayland => configure_kde_shortcuts(),
            DesktopSession::WlrootsWayland | DesktopSession::OtherWayland => Ok(()),
            DesktopSession::Native => Ok(()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub fn configure_kde_shortcuts() -> Result<(), String> {
    use std::process::Command;

    if current_session() != DesktopSession::KdeWayland {
        return Err("KDE shortcut setup requires a KDE Plasma Wayland session.".to_owned());
    }
    let writer = ["kwriteconfig6", "kwriteconfig5"]
        .into_iter()
        .find(|program| crate::platform::command_exists(program))
        .ok_or_else(|| {
            "KDE shortcut fallback requires kwriteconfig6 or kwriteconfig5.".to_owned()
        })?;
    for (key, accelerator, description) in KDE_SHORTCUTS {
        let output = Command::new(writer)
            .args([
                "--file",
                "kglobalshortcutsrc",
                "--group",
                "thandy",
                "--key",
                key,
                &kde_shortcut_value(accelerator, description),
            ])
            .output()
            .map_err(|error| format!("Could not configure KDE shortcuts: {error}"))?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
    }
    for bus in ["qdbus6", "qdbus"] {
        if crate::platform::command_exists(bus) {
            let _ = Command::new(bus)
                .args([
                    "org.kde.kglobalaccel",
                    "/kglobalaccel",
                    "org.kde.KGlobalAccel.reconfigure",
                ])
                .status();
            break;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn configure_kde_shortcuts() -> Result<(), String> {
    Err("KDE shortcut configuration is only available on Linux.".to_owned())
}

/// Dispatches per-action shortcut registration for the active session.
pub fn configure_action_shortcut(id: Uuid, name: &str, display: &str) -> Result<(), String> {
    configure_gnome_action_shortcut(id, name, display)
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
                match current_session() {
                    DesktopSession::GnomeWayland => {
                        if let Err(error) = configure_gnome_shortcuts() {
                            let _ = sender.send(Event::Unavailable(error));
                        }
                        return;
                    }
                    DesktopSession::KdeWayland => {
                        if let Err(portal_error) = run_portal(sender.clone())
                            && let Err(kde_error) = configure_kde_shortcuts()
                        {
                            let _ = sender.send(Event::Unavailable(format!(
                                "{portal_error}; KDE shortcut setup failed: {kde_error}"
                            )));
                        }
                        return;
                    }
                    DesktopSession::WlrootsWayland => {
                        if let Err(error) = run_portal(sender.clone()) {
                            let _ = sender.send(Event::Unavailable(format!(
                                "{error}; {} compositors expose global shortcuts through xdg-desktop-portal (install xdg-desktop-portal-hyprland, -wlr, or -gtk).",
                                DesktopSession::WlrootsWayland.label()
                            )));
                        }
                        return;
                    }
                    DesktopSession::OtherWayland => {
                        if let Err(error) = run_portal(sender.clone()) {
                            let _ = sender.send(Event::Unavailable(error));
                        }
                        return;
                    }
                    DesktopSession::Native => {}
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
fn run_portal(sender: mpsc::UnboundedSender<Event>) -> Result<(), String> {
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

    iced::futures::executor::block_on(listen(sender))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_classification_covers_linux_desktops_and_native_sessions() {
        assert_eq!(
            classify_session(Some("wayland-0"), "GNOME"),
            DesktopSession::GnomeWayland
        );
        assert_eq!(
            classify_session(Some("wayland-0"), "ubuntu:GNOME"),
            DesktopSession::GnomeWayland
        );
        assert_eq!(
            classify_session(Some("wayland-0"), "KDE"),
            DesktopSession::KdeWayland
        );
        assert_eq!(
            classify_session(Some("wayland-0"), "Plasma"),
            DesktopSession::KdeWayland
        );
        for desktop in ["sway", "Hyprland", "river", "Wayfire", "labwc", "niri"] {
            assert_eq!(
                classify_session(Some("wayland-0"), desktop),
                DesktopSession::WlrootsWayland,
                "{desktop}"
            );
        }
        assert_eq!(
            classify_session(Some("wayland-0"), "X-Cinnamon"),
            DesktopSession::OtherWayland
        );
        assert_eq!(classify_session(None, "GNOME"), DesktopSession::Native);
        assert_eq!(classify_session(Some(""), "KDE"), DesktopSession::Native);
    }

    #[test]
    fn kde_shortcut_entries_use_the_kglobalshortcutsrc_format() {
        assert_eq!(
            kde_shortcut_value("Ctrl+Alt+H", "Open or close clipboard history"),
            "Ctrl+Alt+H,none,Open or close clipboard history"
        );
        assert_eq!(KDE_SHORTCUTS.len(), 3);
        assert!(
            KDE_SHORTCUTS
                .iter()
                .any(|(key, accelerator, _)| *key == "toggle-main-window"
                    && *accelerator == "Ctrl+Alt+K")
        );
    }
}
