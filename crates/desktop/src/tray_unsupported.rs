//! The StatusNotifierItem tray is a Linux/AppIndicator protocol. Other
//! platforms keep the same module API so the shell starts normally without a
//! tray icon.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowMain,
    ToggleMain,
    ToggleClipboard,
    FavoriteClipboard,
    Quit,
}

const MENU_ENTRIES: [(&str, TrayAction); 4] = [
    ("Show Thandy", TrayAction::ShowMain),
    ("Toggle clipboard history", TrayAction::ToggleClipboard),
    (
        "Favorite last clipboard item",
        TrayAction::FavoriteClipboard,
    ),
    ("Quit Thandy", TrayAction::Quit),
];

pub fn menu_entries() -> &'static [(&'static str, TrayAction)] {
    &MENU_ENTRIES
}

pub struct TrayHandle;

impl TrayHandle {
    pub fn close(self) {}

    pub fn is_registered(&self) -> bool {
        false
    }
}

pub fn spawn(_on_action: impl Fn(TrayAction) + Send + 'static) -> Result<TrayHandle, String> {
    Err(
        "The system tray is only available on Linux desktops with StatusNotifierItem support."
            .to_owned(),
    )
}
