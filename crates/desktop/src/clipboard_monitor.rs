use std::{thread, time::Duration};

use arboard::Clipboard;
use iced::futures::sink::SinkExt;
use iced::{Subscription, stream};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum Event {
    Text(String),
    Unavailable(String),
}

/// Conservative detector for secrets that should not land in plain-text history
/// when the user enables privacy filtering. It intentionally targets obvious
/// token formats and high-entropy single tokens instead of ordinary passwords
/// with spaces or punctuation.
pub fn looks_sensitive(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.len() < 16 || trimmed.len() > 512 || trimmed.contains(char::is_whitespace) {
        return false;
    }
    const PREFIXES: &[&str] = &[
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "ASIA",
        "AIza",
        "eyJ",
        "-----BEGIN",
    ];
    if PREFIXES.iter().any(|prefix| trimmed.starts_with(prefix)) {
        return true;
    }
    let has_digit = trimmed.chars().any(|character| character.is_ascii_digit());
    let has_letter = trimmed
        .chars()
        .any(|character| character.is_ascii_alphabetic());
    let symbol_count = trimmed
        .chars()
        .filter(|character| !character.is_ascii_alphanumeric())
        .count();
    has_digit && has_letter && symbol_count >= 2 && trimmed.len() >= 24
}

pub fn subscription() -> Subscription<Event> {
    Subscription::run(event_stream)
}

fn event_stream() -> impl iced::futures::Stream<Item = Event> {
    stream::channel(16, async |mut output| {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let worker_sender = sender.clone();
        let worker = thread::Builder::new()
            .name("thandy-clipboard-watch".to_owned())
            .spawn(move || {
                let mut clipboard = match Clipboard::new() {
                    Ok(clipboard) => clipboard,
                    Err(error) => {
                        let _ = worker_sender.send(Event::Unavailable(error.to_string()));
                        return;
                    }
                };
                let mut previous = String::new();
                loop {
                    if let Ok(value) = clipboard.get_text()
                        && !value.trim().is_empty()
                        && value.len() <= 1_000_000
                        && value != previous
                    {
                        previous.clone_from(&value);
                        if worker_sender.send(Event::Text(value)).is_err() {
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(450));
                }
            });

        if let Err(error) = worker {
            let _ = sender.send(Event::Unavailable(error.to_string()));
        }

        while let Some(event) = receiver.recv().await {
            if output.send(event).await.is_err() {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::looks_sensitive;

    #[test]
    fn detects_common_token_formats() {
        assert!(looks_sensitive("sk-abcdefghijklmnopqrstuvwxyz123456"));
        assert!(looks_sensitive("ghp_abcdefghijklmnopqrstuvwxyz0123"));
        assert!(looks_sensitive("AKIAIOSFODNN7EXAMPLE"));
        assert!(looks_sensitive("eyJhbGciOiJIUzI1NiJ9.payload.signature"));
    }

    #[test]
    fn leaves_regular_prose_and_short_values_alone() {
        assert!(!looks_sensitive("a normal sentence with spaces"));
        assert!(!looks_sensitive("short"));
        assert!(!looks_sensitive("https://example.com/a/very/long/path"));
        assert!(!looks_sensitive("1234 5678 9012 3456"));
    }
}
