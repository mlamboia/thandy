use std::{thread, time::Duration};

use arboard::{Clipboard, Error as ClipboardError};
use iced::futures::sink::SinkExt;
use iced::{Subscription, stream};
use image::{ImageFormat, RgbaImage};
use tokio::sync::mpsc;

/// Polling cadence for the background clipboard watcher. Kept short enough to
/// catch quick consecutive copies; the previous 450 ms interval lost values
/// copied in bursts.
pub const POLL_INTERVAL: Duration = Duration::from_millis(120);
pub const MAX_TEXT_LEN: usize = 1_000_000;
pub const MAX_IMAGE_PIXELS: u64 = 40_000_000;
pub const MAX_IMAGE_PNG_BYTES: usize = 24 * 1024 * 1024;
pub const MAX_FILES: usize = 256;
pub const MAX_HTML_LEN: usize = 1_000_000;

#[derive(Debug, Clone)]
pub enum Event {
    Text(String),
    Image {
        png: Vec<u8>,
        width: u32,
        height: u32,
    },
    Files(Vec<String>),
    Rich {
        html: String,
        text: String,
    },
    Unavailable(String),
}

/// Result of reading the current clipboard, shared by the background watcher
/// and the on-open synchronization path so both observe the same content.
#[derive(Debug, Clone)]
pub enum Snapshot {
    Text(String),
    Image {
        png: Vec<u8>,
        width: u32,
        height: u32,
    },
    Files(Vec<String>),
    Rich {
        html: String,
        text: String,
    },
    Empty,
    Busy,
    Error(String),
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

/// Encodes RGBA pixels as PNG for clipboard history and screenshot export.
pub fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, ImageFormat::Png)
        .map_err(|error| format!("could not encode PNG image: {error}"))?;
    Ok(bytes.into_inner())
}

/// Reads the clipboard in preference order: files, rich HTML (with its plain
/// text fallback), plain text, then PNG images. Every supported desktop
/// clipboard exposes these through `arboard`, so file-manager copies and
/// browser rich-text copies land in history without shelling out on every
/// 120 ms poll.
pub fn read_snapshot(clipboard: &mut Clipboard) -> Snapshot {
    match clipboard.get().file_list() {
        Ok(files) if !files.is_empty() => {
            let paths = files
                .into_iter()
                .take(MAX_FILES)
                .map(|path| path.to_string_lossy().into_owned())
                .filter(|path| !path.is_empty() && path.len() <= 4096)
                .collect::<Vec<_>>();
            if !paths.is_empty() {
                return Snapshot::Files(paths);
            }
        }
        Ok(_) => {}
        Err(ClipboardError::ClipboardOccupied) => return Snapshot::Busy,
        Err(ClipboardError::ClipboardNotSupported) => {
            return Snapshot::Error("clipboard is not supported in this session".to_owned());
        }
        Err(_) => {}
    }
    match clipboard.get().html() {
        Ok(html) => {
            let trimmed = html.trim();
            if !trimmed.is_empty() && trimmed.contains('<') {
                if html.len() > MAX_HTML_LEN {
                    return Snapshot::Empty;
                }
                let text = clipboard
                    .get_text()
                    .ok()
                    .filter(|value| value.len() <= MAX_TEXT_LEN)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_default();
                return Snapshot::Rich { html, text };
            }
        }
        Err(ClipboardError::ClipboardOccupied) => return Snapshot::Busy,
        Err(ClipboardError::ClipboardNotSupported) => {
            return Snapshot::Error(
                "clipboard rich text is not supported in this session".to_owned(),
            );
        }
        Err(_) => {}
    }
    match clipboard.get_text() {
        Ok(value) => {
            if !value.trim().is_empty() {
                if value.len() > MAX_TEXT_LEN {
                    return Snapshot::Empty;
                }
                return Snapshot::Text(value);
            }
        }
        Err(ClipboardError::ClipboardOccupied) => return Snapshot::Busy,
        Err(ClipboardError::ClipboardNotSupported) => {
            return Snapshot::Error("clipboard is not supported in this session".to_owned());
        }
        Err(_) => {}
    }
    match clipboard.get_image() {
        Ok(image) => {
            let width = u32::try_from(image.width).unwrap_or(u32::MAX);
            let height = u32::try_from(image.height).unwrap_or(u32::MAX);
            if width == 0 || height == 0 {
                return Snapshot::Empty;
            }
            let pixels = u64::from(width) * u64::from(height);
            if pixels > MAX_IMAGE_PIXELS {
                return Snapshot::Empty;
            }
            let Some(rgba) = RgbaImage::from_raw(width, height, image.bytes.into_owned()) else {
                return Snapshot::Empty;
            };
            match encode_png(&rgba) {
                Ok(png) if png.len() <= MAX_IMAGE_PNG_BYTES => {
                    Snapshot::Image { png, width, height }
                }
                Ok(_) => Snapshot::Empty,
                Err(error) => Snapshot::Error(error),
            }
        }
        Err(ClipboardError::ClipboardOccupied) => Snapshot::Busy,
        Err(ClipboardError::ContentNotAvailable) | Err(ClipboardError::ConversionFailure) => {
            Snapshot::Empty
        }
        Err(ClipboardError::ClipboardNotSupported) => {
            Snapshot::Error("clipboard images are not supported in this session".to_owned())
        }
        Err(error) => Snapshot::Error(error.to_string()),
    }
}

#[derive(Default)]
struct SeenClipboard {
    text: Option<String>,
    image_png: Option<Vec<u8>>,
    files: Option<Vec<String>>,
    html: Option<String>,
}

impl SeenClipboard {
    fn clear(&mut self) {
        self.text = None;
        self.image_png = None;
        self.files = None;
        self.html = None;
    }

    /// Returns true when the value is new and should be emitted.
    fn observe_text(&mut self, value: &str) -> bool {
        let same = self.text.as_deref() == Some(value)
            && self.image_png.is_none()
            && self.files.is_none()
            && self.html.is_none();
        if same {
            return false;
        }
        self.clear();
        self.text = Some(value.to_owned());
        true
    }

    fn observe_image(&mut self, png: &[u8]) -> bool {
        let same = self.image_png.as_deref() == Some(png)
            && self.text.is_none()
            && self.files.is_none()
            && self.html.is_none();
        if same {
            return false;
        }
        self.clear();
        self.image_png = Some(png.to_vec());
        true
    }

    fn observe_files(&mut self, paths: &[String]) -> bool {
        let same = self.files.as_deref() == Some(paths)
            && self.text.is_none()
            && self.image_png.is_none()
            && self.html.is_none();
        if same {
            return false;
        }
        self.clear();
        self.files = Some(paths.to_vec());
        true
    }

    fn observe_rich(&mut self, html: &str) -> bool {
        let same = self.html.as_deref() == Some(html)
            && self.text.is_none()
            && self.image_png.is_none()
            && self.files.is_none();
        if same {
            return false;
        }
        self.clear();
        self.html = Some(html.to_owned());
        true
    }

    fn reset(&mut self) {
        self.clear();
    }
}

pub fn subscription() -> Subscription<Event> {
    Subscription::run(event_stream)
}

fn event_stream() -> impl iced::futures::Stream<Item = Event> {
    stream::channel(32, async |mut output| {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let worker_sender = sender.clone();
        let worker = thread::Builder::new()
            .name("thandy-clipboard-watch".to_owned())
            .spawn(move || {
                let mut clipboard: Option<Clipboard> = None;
                let mut seen = SeenClipboard::default();
                let mut reported_unavailable = false;
                let mut consecutive_errors = 0_u8;
                loop {
                    if worker_sender.is_closed() {
                        break;
                    }
                    if clipboard.is_none() {
                        match Clipboard::new() {
                            Ok(instance) => {
                                clipboard = Some(instance);
                                consecutive_errors = 0;
                            }
                            Err(error) => {
                                if !reported_unavailable {
                                    let _ =
                                        worker_sender.send(Event::Unavailable(error.to_string()));
                                    reported_unavailable = true;
                                }
                                thread::sleep(POLL_INTERVAL);
                                continue;
                            }
                        }
                    }
                    let snapshot =
                        read_snapshot(clipboard.as_mut().expect("clipboard initialized"));
                    match snapshot {
                        Snapshot::Text(value) => {
                            reported_unavailable = false;
                            consecutive_errors = 0;
                            if seen.observe_text(&value)
                                && worker_sender.send(Event::Text(value)).is_err()
                            {
                                break;
                            }
                        }
                        Snapshot::Image { png, width, height } => {
                            reported_unavailable = false;
                            consecutive_errors = 0;
                            if seen.observe_image(&png)
                                && worker_sender
                                    .send(Event::Image { png, width, height })
                                    .is_err()
                            {
                                break;
                            }
                        }
                        Snapshot::Files(files) => {
                            reported_unavailable = false;
                            consecutive_errors = 0;
                            if seen.observe_files(&files)
                                && worker_sender.send(Event::Files(files)).is_err()
                            {
                                break;
                            }
                        }
                        Snapshot::Rich { html, text } => {
                            reported_unavailable = false;
                            consecutive_errors = 0;
                            if seen.observe_rich(&html)
                                && worker_sender.send(Event::Rich { html, text }).is_err()
                            {
                                break;
                            }
                        }
                        Snapshot::Empty => {
                            reported_unavailable = false;
                            consecutive_errors = 0;
                            // Remember an empty/unsupported clipboard as a change so
                            // copying the same value again later is captured.
                            seen.reset();
                        }
                        Snapshot::Busy => {
                            // The clipboard is briefly owned by another process;
                            // retry on the next tick without dropping state.
                        }
                        Snapshot::Error(error) => {
                            if !reported_unavailable {
                                let _ = worker_sender.send(Event::Unavailable(error));
                                reported_unavailable = true;
                            }
                            consecutive_errors = consecutive_errors.saturating_add(1);
                            if consecutive_errors >= 4 {
                                // Recreate the connection/handle to recover from
                                // transient compositor errors instead of dying.
                                clipboard = None;
                                consecutive_errors = 0;
                            }
                        }
                    }
                    thread::sleep(POLL_INTERVAL);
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
    use super::{SeenClipboard, encode_png, looks_sensitive};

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

    #[test]
    fn seen_clipboard_recaptures_same_text_after_an_image_or_empty_copy() {
        let mut seen = SeenClipboard::default();
        assert!(seen.observe_text("first"));
        assert!(!seen.observe_text("first"));
        assert!(seen.observe_image(&[1, 2, 3]));
        assert!(!seen.observe_image(&[1, 2, 3]));
        assert!(seen.observe_text("first"));
        seen.reset();
        assert!(seen.observe_text("first"));
        assert!(seen.observe_files(&["/tmp/a.txt".to_owned()]));
        assert!(!seen.observe_files(&["/tmp/a.txt".to_owned()]));
        assert!(seen.observe_rich("<b>bold</b>"));
        assert!(!seen.observe_rich("<b>bold</b>"));
        assert!(seen.observe_text("first"));
        assert!(seen.observe_image(&[1, 2, 3]));
    }

    #[test]
    fn encodes_rgba_pixels_as_a_valid_png() {
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        let png = encode_png(&image).expect("png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() > 20);
    }
}
