use std::{
    path::{Path, PathBuf},
    process::Command,
};

use thandy_action_engine::OutputAction;
use uuid::Uuid;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct OutputReport {
    pub copied: usize,
    pub saved: Vec<PathBuf>,
    pub notifications: usize,
    pub chains: Vec<(Uuid, String)>,
    pub errors: Vec<String>,
}

/// Executes the side effects planned by the shared engine. `base_directory` is
/// used for relative save paths so exported files always have a predictable
/// home instead of depending on the process working directory.
pub fn execute(plan: &[OutputAction], base_directory: &Path) -> OutputReport {
    let mut report = OutputReport::default();
    for action in plan {
        match action {
            OutputAction::ShowResult => {}
            OutputAction::CopyText(text) => match copy_text(text) {
                Ok(()) => report.copied += 1,
                Err(error) => report.errors.push(error),
            },
            OutputAction::SaveFile { path, bytes } => {
                let path = resolve_path(base_directory, path);
                if let Some(parent) = path.parent()
                    && let Err(error) = std::fs::create_dir_all(parent)
                {
                    report
                        .errors
                        .push(format!("could not create {}: {error}", parent.display()));
                    continue;
                }
                match std::fs::write(&path, bytes) {
                    Ok(()) => report.saved.push(path),
                    Err(error) => report
                        .errors
                        .push(format!("could not save {}: {error}", path.display())),
                }
            }
            OutputAction::Notify { title, body } => match notify(title, body) {
                Ok(()) => report.notifications += 1,
                Err(error) => report.errors.push(error),
            },
            OutputAction::Chain { action_id, text } => {
                report.chains.push((*action_id, text.clone()));
            }
        }
    }
    report
}

fn copy_text(text: &str) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text.to_owned()))
        .map_err(|error| format!("could not copy output: {error}"))
}

fn resolve_path(base_directory: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        base_directory.join(path)
    }
}

fn notify(title: &str, body: &str) -> Result<(), String> {
    if command_exists("notify-send") {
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
    if cfg!(target_os = "macos") {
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
    }
    Err("no supported notification command is available".to_owned())
}

fn escape_applescript(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn command_exists(command: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| {
        directory.join(command).is_file()
            || (cfg!(windows) && directory.join(format!("{command}.exe")).is_file())
    })
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_directory() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("thandy-outputs-{nanos}"));
        std::fs::create_dir_all(&directory).expect("create temp directory");
        directory
    }

    #[test]
    fn saves_relative_and_absolute_files_and_collects_chains() {
        let directory = temp_directory();
        let action = Uuid::new_v4();
        let report = execute(
            &[
                OutputAction::SaveFile {
                    path: "nested/result.json".to_owned(),
                    bytes: b"{}".to_vec(),
                },
                OutputAction::SaveFile {
                    path: directory
                        .join("absolute.txt")
                        .to_string_lossy()
                        .into_owned(),
                    bytes: b"hello".to_vec(),
                },
                OutputAction::Chain {
                    action_id: action,
                    text: "next".to_owned(),
                },
                OutputAction::ShowResult,
            ],
            &directory,
        );
        assert_eq!(report.saved.len(), 2);
        assert_eq!(
            std::fs::read(directory.join("nested/result.json")).expect("relative file"),
            b"{}"
        );
        assert_eq!(
            std::fs::read(directory.join("absolute.txt")).expect("absolute file"),
            b"hello"
        );
        assert_eq!(report.chains, vec![(action, "next".to_owned())]);
        assert!(report.errors.is_empty());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn reports_unwritable_paths_without_losing_other_outputs() {
        let directory = temp_directory();
        let report = execute(
            &[OutputAction::SaveFile {
                path: "\0invalid".to_owned(),
                bytes: vec![1],
            }],
            &directory,
        );
        assert!(report.saved.is_empty());
        assert_eq!(report.errors.len(), 1);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn applescript_values_are_escaped() {
        assert_eq!(escape_applescript("a\"b\\c"), "a\\\"b\\\\c");
    }

    #[test]
    fn reports_are_aggregated_in_order() {
        let directory = temp_directory();
        let report = execute(&[], &directory);
        assert_eq!(report, OutputReport::default());
        let _ = std::fs::remove_dir_all(directory);
    }
}
