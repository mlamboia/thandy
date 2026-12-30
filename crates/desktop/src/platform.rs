//! Cross-platform helpers shared by the desktop shell. Linux uses XDG portals,
//! StatusNotifierItem and the distribution's recorder tools; macOS and Windows
//! use the native screenshot/notification commands and a loopback TCP socket
//! for single-instance IPC.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

/// File name for a helper binary, including `.exe` on Windows.
#[allow(dead_code)]
pub fn executable_name(base: &str) -> String {
    executable_name_for(base, cfg!(windows))
}

#[allow(dead_code)]
fn executable_name_for(base: &str, windows: bool) -> String {
    if windows && !base.to_ascii_lowercase().ends_with(".exe") {
        format!("{base}.exe")
    } else {
        base.to_owned()
    }
}

fn candidate_names_for(program: &str, windows: bool, pathext: Option<&str>) -> Vec<String> {
    if !windows {
        return vec![program.to_owned()];
    }
    let extensions: Vec<String> = pathext
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(str::trim)
        .filter(|extension| !extension.is_empty())
        .map(|extension| extension.to_ascii_lowercase())
        .collect();
    let lower = program.to_ascii_lowercase();
    if extensions
        .iter()
        .any(|extension| lower.ends_with(extension))
    {
        return vec![program.to_owned()];
    }
    let mut names = vec![program.to_owned()];
    names.extend(
        extensions
            .into_iter()
            .map(|extension| format!("{program}{extension}")),
    );
    names
}

/// Finds an executable on `PATH`, honoring `PATHEXT` on Windows.
pub fn find_executable(program: &str) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let has_separator = program.contains('/') || (cfg!(windows) && program.contains('\\'));
    if has_separator {
        let path = Path::new(program);
        return path.is_file().then(|| path.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    find_in_path(program, &path_var)
}

fn find_in_path(program: &str, path_var: &OsStr) -> Option<PathBuf> {
    let pathext = std::env::var_os("PATHEXT").map(|value| value.to_string_lossy().into_owned());
    let names = candidate_names_for(program, cfg!(windows), pathext.as_deref());
    for directory in std::env::split_paths(path_var) {
        for name in &names {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn command_exists(program: &str) -> bool {
    find_executable(program).is_some()
}

#[allow(dead_code)]
fn escape_applescript(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[allow(dead_code)]
fn escape_powershell_single(value: &str) -> String {
    value.replace('\'', "''")
}

/// Shows a desktop notification. Linux uses `notify-send`, macOS uses
/// `osascript`, and Windows uses a PowerShell toast.
pub fn notify(title: &str, body: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if find_executable("notify-send").is_some() {
            let status = Command::new("notify-send")
                .arg("--app-name=Thandy")
                .arg(title)
                .arg(body)
                .status()
                .map_err(|error| format!("could not show notification: {error}"))?;
            if status.success() {
                return Ok(());
            }
            return Err("notify-send returned a failure status".to_owned());
        }
        Err("no supported notification command is available".to_owned())
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display notification \"{}\" with title \"{}\"",
            escape_applescript(body),
            escape_applescript(title)
        );
        let status = Command::new("osascript")
            .arg("-e")
            .arg(script)
            .status()
            .map_err(|error| format!("could not show notification: {error}"))?;
        if status.success() {
            return Ok(());
        }
        Err("osascript returned a failure status".to_owned())
    }
    #[cfg(target_os = "windows")]
    {
        let script = format!(
            "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
             $template = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
             $text = $template.GetElementsByTagName('text'); \
             $text.Item(0).AppendChild($template.CreateTextNode('{}')) > $null; \
             $text.Item(1).AppendChild($template.CreateTextNode('{}')) > $null; \
             $toast = [Windows.UI.Notifications.ToastNotification]::new($template); \
             [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Thandy').Show($toast)",
            escape_powershell_single(title),
            escape_powershell_single(body)
        );
        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status()
            .map_err(|error| format!("could not show notification: {error}"))?;
        if status.success() {
            return Ok(());
        }
        Err("Windows toast notification failed".to_owned())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (title, body);
        Err("no supported notification command is available".to_owned())
    }
}

/// Captures a screenshot into `path`. Linux goes through the XDG portal in
/// `screenshot_portal`; macOS uses the interactive `screencapture` selector and
/// Windows captures the whole virtual screen through PowerShell.
#[cfg(target_os = "macos")]
pub async fn capture_screenshot_interactive(path: &Path) -> Result<(), String> {
    let status = Command::new("screencapture")
        .args(["-i", "-x"])
        .arg(path)
        .status()
        .map_err(|error| format!("could not start screencapture: {error}"))?;
    if !status.success() {
        return Err("Screenshot capture was cancelled.".to_owned());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub async fn capture_screenshot_interactive(path: &Path) -> Result<(), String> {
    let escaped = escape_powershell_single(&path.to_string_lossy());
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
         $bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen; \
         $bitmap = New-Object System.Drawing.Bitmap $bounds.Width, $bounds.Height; \
         $graphics = [System.Drawing.Graphics]::FromImage($bitmap); \
         $graphics.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size); \
         $bitmap.Save('{escaped}', [System.Drawing.Imaging.ImageFormat]::Png); \
         $graphics.Dispose(); $bitmap.Dispose()"
    );
    let status = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .map_err(|error| format!("could not start the Windows screenshot capture: {error}"))?;
    if !status.success() {
        return Err("Windows screenshot capture failed.".to_owned());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub async fn capture_screenshot_interactive(_path: &Path) -> Result<(), String> {
    Err("Screenshot capture is not supported on this platform.".to_owned())
}

/// Sends a graceful interrupt so a recorder can finalize its WAV header.
#[cfg(unix)]
pub fn interrupt_process(pid: u32) -> Result<(), String> {
    let status = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("Could not stop the recorder: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("Could not stop the recorder.".to_owned())
    }
}

#[cfg(windows)]
pub fn interrupt_process(pid: u32) -> Result<(), String> {
    let status = Command::new("taskkill")
        .args(["/PID", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("Could not stop the recorder: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("Could not stop the recorder.".to_owned())
    }
}

#[cfg(not(any(unix, windows)))]
pub fn interrupt_process(_pid: u32) -> Result<(), String> {
    Err("Stopping a recorder is not supported on this platform.".to_owned())
}

/// Ordered helper commands for reading the primary selection. macOS and
/// Windows fall back to their native clipboard utilities; Linux prefers the
/// Wayland clipboard when a Wayland session is active.
pub fn primary_selection_commands(wayland: bool) -> Vec<(String, Vec<String>)> {
    #[cfg(target_os = "linux")]
    {
        let entries: &[(&str, &[&str])] = if wayland {
            &[
                ("wl-paste", &["--primary", "--no-newline"]),
                ("xclip", &["-o", "-selection", "primary"]),
                ("xsel", &["--primary", "--output"]),
            ]
        } else {
            &[
                ("xclip", &["-o", "-selection", "primary"]),
                ("xsel", &["--primary", "--output"]),
                ("wl-paste", &["--primary", "--no-newline"]),
            ]
        };
        entries
            .iter()
            .map(|(program, args)| {
                (
                    (*program).to_owned(),
                    args.iter().map(|arg| (*arg).to_owned()).collect(),
                )
            })
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        let _ = wayland;
        vec![("pbpaste".to_owned(), Vec::new())]
    }
    #[cfg(target_os = "windows")]
    {
        let _ = wayland;
        vec![(
            "powershell".to_owned(),
            vec![
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                "Get-Clipboard -Raw".to_owned(),
            ],
        )]
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = wayland;
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_names_add_the_windows_suffix_only_when_missing() {
        assert_eq!(executable_name_for("thandy-ctl", false), "thandy-ctl");
        assert_eq!(executable_name_for("thandy-ctl", true), "thandy-ctl.exe");
        assert_eq!(
            executable_name_for("thandy-ctl.exe", true),
            "thandy-ctl.exe"
        );
        assert_eq!(executable_name_for("THANDY.EXE", true), "THANDY.EXE");
    }

    #[test]
    fn pathext_candidates_are_case_insensitive_and_ordered() {
        assert_eq!(
            candidate_names_for("thandy-ctl", false, Some(".EXE")),
            vec!["thandy-ctl"]
        );
        assert_eq!(
            candidate_names_for("thandy-ctl", true, Some(".COM;.EXE;.BAT")),
            vec![
                "thandy-ctl",
                "thandy-ctl.com",
                "thandy-ctl.exe",
                "thandy-ctl.bat"
            ]
        );
        assert_eq!(
            candidate_names_for("THANDY.EXE", true, Some(".COM;.EXE")),
            vec!["THANDY.EXE"]
        );
    }

    #[test]
    fn find_in_path_locates_files_in_any_directory() {
        let directory =
            std::env::temp_dir().join(format!("thandy-platform-path-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).expect("create temp dir");
        let program = directory.join(executable_name("thandy-ctl"));
        std::fs::write(&program, b"#!/bin/sh\n").expect("write stub");
        let path_var =
            std::env::join_paths([PathBuf::from("/nonexistent-thandy"), directory.clone()])
                .expect("join PATH");
        assert_eq!(find_in_path("thandy-ctl", &path_var), Some(program.clone()));
        assert_eq!(find_in_path("missing-thandy-ctl", &path_var), None);
        assert_eq!(
            find_executable(&program.to_string_lossy()),
            Some(program.clone())
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn apples_and_powershell_values_are_escaped() {
        assert_eq!(escape_applescript("a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(escape_powershell_single("it's"), "it''s");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_primary_selection_prefers_wl_paste() {
        let wayland = primary_selection_commands(true);
        assert_eq!(wayland[0].0, "wl-paste");
        assert_eq!(wayland[0].1, vec!["--primary", "--no-newline"]);
        let x11 = primary_selection_commands(false);
        assert_eq!(x11[0].0, "xclip");
        assert!(x11.iter().any(|(program, _)| program == "xsel"));
    }
}
