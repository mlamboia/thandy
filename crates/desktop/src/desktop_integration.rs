/// Path to the small hotkey client that ships next to the GUI binary.
///
/// Launching the GUI process just to forward one socket command is wasteful;
/// `thandy-ctl` links neither Iced nor SQLite and exits in a few milliseconds.
pub fn control_executable() -> Option<std::path::PathBuf> {
    let current = std::env::current_exe().ok()?;
    let control = current.with_file_name("thandy-ctl");
    control.is_file().then_some(control)
}

#[cfg(target_os = "linux")]
fn launcher_commands() -> (String, String, String, String) {
    let executable = std::env::current_exe().unwrap_or_default();
    let ctl = control_executable();
    let command = |ctl_args: &str, desktop_args: &str| match &ctl {
        Some(ctl) => format!("{} {ctl_args}", desktop_quote(ctl)),
        None => format!("{} {desktop_args}", desktop_quote(&executable)),
    };
    (
        command("show-main-window", "--show-main-window"),
        command("toggle-main-window", "--toggle-main-window"),
        command("favorite-clipboard-history", "--favorite-clipboard-history"),
        command("toggle-clipboard-history", "--toggle-clipboard-history"),
    )
}

#[cfg(target_os = "linux")]
pub fn install() -> Result<(), String> {
    use directories::BaseDirs;
    use std::{fs, io::Cursor};

    let data_dir = BaseDirs::new()
        .ok_or_else(|| "Could not locate the user data directory.".to_owned())?
        .data_local_dir()
        .to_path_buf();
    let mark = image::load_from_memory(include_bytes!(
        "../../../Ícone de Chat Roxo em Gradiente.png"
    ))
    .map_err(|error| format!("Could not read the Thandy mark: {error}"))?;
    for size in [16, 24, 32, 48, 64, 128, 256, 512] {
        let path = data_dir
            .join("icons/hicolor")
            .join(format!("{size}x{size}/apps"));
        fs::create_dir_all(&path).map_err(|error| error.to_string())?;
        let resized = mark.resize_exact(size, size, image::imageops::FilterType::Lanczos3);
        let mut png = Cursor::new(Vec::new());
        resized
            .write_to(&mut png, image::ImageFormat::Png)
            .map_err(|error| format!("Could not resize the Thandy icon: {error}"))?;
        fs::write(path.join("thandy.png"), png.into_inner()).map_err(|error| error.to_string())?;
    }

    let icon = data_dir.join("icons/hicolor/512x512/apps/thandy.png");
    let (main_command, toggle_command, favorite_command, history_command) = launcher_commands();
    let desktop_entry = format!(
        "[Desktop Entry]\nVersion=1.0\nType=Application\nName=Thandy\nComment=Desktop productivity and API workspace\nExec={main_command}\nIcon={}\nTerminal=false\nStartupNotify=true\nStartupWMClass=thandy\nCategories=Development;Utility;\n",
        desktop_escape(&icon),
    );
    let toggle_entry = format!(
        "[Desktop Entry]\nVersion=1.0\nType=Application\nName=Thandy Toggle\nComment=Show or hide Thandy\nExec={toggle_command}\nIcon={}\nTerminal=false\nStartupNotify=true\nStartupWMClass=thandy\nCategories=Development;Utility;\n",
        desktop_escape(&icon),
    );
    let favorite_entry = format!(
        "[Desktop Entry]\nVersion=1.0\nType=Application\nName=Favorite Last Clipboard Item\nComment=Save the last used clipboard item as a favorite\nExec={favorite_command}\nIcon={}\nTerminal=false\nStartupNotify=true\nStartupWMClass=thandy\nCategories=Utility;\n",
        desktop_escape(&icon),
    );
    let history_entry = format!(
        "[Desktop Entry]\nVersion=1.0\nType=Application\nName=Thandy Clipboard History\nComment=Thandy clipboard history window\nExec={history_command}\nIcon={}\nTerminal=false\nStartupNotify=true\nStartupWMClass=thandy-history\nCategories=Utility;\n",
        desktop_escape(&icon),
    );
    let applications = data_dir.join("applications");
    fs::create_dir_all(&applications).map_err(|error| error.to_string())?;
    fs::write(applications.join("thandy.desktop"), desktop_entry)
        .map_err(|error| error.to_string())?;
    fs::write(applications.join("thandy-toggle.desktop"), toggle_entry)
        .map_err(|error| error.to_string())?;
    fs::write(applications.join("thandy-favorite.desktop"), favorite_entry)
        .map_err(|error| error.to_string())?;
    fs::write(applications.join("thandy-history.desktop"), history_entry)
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn install() -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install_action_launcher(id: uuid::Uuid) -> Result<(), String> {
    use directories::BaseDirs;
    use std::fs;

    let data_dir = BaseDirs::new()
        .ok_or_else(|| "Could not locate the user data directory.".to_owned())?
        .data_local_dir()
        .to_path_buf();
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let command = match control_executable() {
        Some(control) => format!("{} run-action {id}", desktop_quote(&control)),
        None => format!("{} --run-action {id}", desktop_quote(&executable)),
    };
    let icon = data_dir.join("icons/hicolor/512x512/apps/thandy.png");
    let desktop_entry = format!(
        "[Desktop Entry]\nVersion=1.0\nType=Application\nName=Thandy Action {id}\nComment=Run a saved Thandy shortcut\nExec={command}\nIcon={}\nTerminal=false\nStartupNotify=true\nStartupWMClass=thandy\nCategories=Utility;\n",
        desktop_escape(&icon),
    );
    let applications = data_dir.join("applications");
    fs::create_dir_all(&applications).map_err(|error| error.to_string())?;
    fs::write(
        applications.join(format!("thandy-action-{id}.desktop")),
        desktop_entry,
    )
    .map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
pub fn remove_action_launcher(id: uuid::Uuid) -> Result<(), String> {
    use directories::BaseDirs;
    use std::fs;

    let data_dir = BaseDirs::new()
        .ok_or_else(|| "Could not locate the user data directory.".to_owned())?
        .data_local_dir()
        .to_path_buf();
    let launcher = data_dir
        .join("applications")
        .join(format!("thandy-action-{id}.desktop"));
    match fs::remove_file(launcher) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn install_action_launcher(_id: uuid::Uuid) -> Result<(), String> {
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn remove_action_launcher(_id: uuid::Uuid) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn desktop_quote(path: &std::path::Path) -> String {
    let value = path.to_string_lossy();
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}

#[cfg(target_os = "linux")]
fn desktop_escape(path: &std::path::Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace(' ', "\\s")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}
