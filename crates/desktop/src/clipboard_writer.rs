//! Persistent system clipboard writer.
//!
//! On X11 owned selections vanish as soon as the last `arboard::Clipboard`
//! handle drops, and on Wayland short-lived owners are frequently replaced
//! before a paste target reads the data. Centralising every write through one
//! long-lived worker thread keeps a single clipboard handle alive for the whole
//! process, so copies made from the app or from request outputs remain
//! pasteable in other applications.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Sender};
use std::thread;

use arboard::{Clipboard, ImageData};

enum Content {
    Text(String),
    Html {
        html: String,
        text: Option<String>,
    },
    Image {
        width: usize,
        height: usize,
        bytes: Vec<u8>,
    },
    Files(Vec<PathBuf>),
}

enum Request {
    Write {
        content: Content,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
}

static WRITER: OnceLock<Result<Sender<Request>, String>> = OnceLock::new();

/// Copies plain text to the system clipboard using the persistent owner.
pub fn set_text(text: impl Into<String>) -> Result<(), String> {
    write(Content::Text(text.into()))
}

/// Copies rich HTML with an optional plain-text fallback.
pub fn set_html(html: impl Into<String>, text: Option<String>) -> Result<(), String> {
    write(Content::Html {
        html: html.into(),
        text,
    })
}

/// Copies an RGBA image to the system clipboard as PNG.
pub fn set_image(image: &image::RgbaImage) -> Result<(), String> {
    let (width, height) = image.dimensions();
    write(Content::Image {
        width: width as usize,
        height: height as usize,
        bytes: image.as_raw().clone(),
    })
}

/// Copies a list of files to the system clipboard (file-manager copy).
pub fn set_files(paths: Vec<PathBuf>) -> Result<(), String> {
    write(Content::Files(paths))
}

fn write(content: Content) -> Result<(), String> {
    let sender = writer_sender()?;
    let (reply_sender, reply_receiver) = mpsc::sync_channel(1);
    sender
        .send(Request::Write {
            content,
            reply: reply_sender,
        })
        .map_err(|_| "clipboard writer is not available".to_owned())?;
    reply_receiver
        .recv()
        .map_err(|_| "clipboard writer stopped before replying".to_owned())?
}

fn writer_sender() -> Result<&'static Sender<Request>, String> {
    WRITER
        .get_or_init(start_writer)
        .as_ref()
        .map_err(Clone::clone)
}

fn start_writer() -> Result<Sender<Request>, String> {
    let (sender, receiver) = mpsc::channel::<Request>();
    thread::Builder::new()
        .name("thandy-clipboard-write".to_owned())
        .spawn(move || writer_loop(receiver))
        .map_err(|error| format!("could not start clipboard writer: {error}"))?;
    Ok(sender)
}

fn writer_loop(receiver: mpsc::Receiver<Request>) {
    let mut clipboard: Option<Clipboard> = None;
    while let Ok(Request::Write { content, reply }) = receiver.recv() {
        let result = run_with_retry(
            &mut clipboard,
            || Clipboard::new().map_err(|error| error.to_string()),
            |clipboard| apply(clipboard, &content),
        );
        let _ = reply.send(result);
    }
}

/// Creates the handle lazily and recreates it once when a write fails because
/// the compositor connection or X11 owner window went stale.
fn run_with_retry<T>(
    slot: &mut Option<T>,
    mut create: impl FnMut() -> Result<T, String>,
    mut apply: impl FnMut(&mut T) -> Result<(), String>,
) -> Result<(), String> {
    if slot.is_none() {
        *slot = Some(create()?);
    }
    let first = apply(slot.as_mut().expect("clipboard handle initialized"));
    if first.is_ok() {
        return first;
    }
    // Drop the previous handle before creating a replacement so X11 tears down
    // the stale owner window and starts a fresh clipboard server.
    *slot = None;
    *slot = Some(create()?);
    apply(slot.as_mut().expect("clipboard handle recreated"))
}

fn apply(clipboard: &mut Clipboard, content: &Content) -> Result<(), String> {
    match content {
        Content::Text(text) => clipboard
            .set_text(text.clone())
            .map_err(|error| error.to_string()),
        Content::Html { html, text } => clipboard
            .set_html(html.clone(), text.clone())
            .map_err(|error| error.to_string()),
        Content::Image {
            width,
            height,
            bytes,
        } => clipboard
            .set_image(ImageData {
                width: *width,
                height: *height,
                bytes: bytes.clone().into(),
            })
            .map_err(|error| error.to_string()),
        Content::Files(paths) => clipboard
            .set()
            .file_list(paths)
            .map_err(|error| error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::run_with_retry;

    #[test]
    fn recreates_the_handle_once_after_a_failed_write() {
        let mut slot = None;
        let mut creations = 0;
        let mut attempts = 0;
        let result = run_with_retry(
            &mut slot,
            || {
                creations += 1;
                Ok(creations)
            },
            |handle| {
                attempts += 1;
                if *handle == 1 {
                    Err("stale".to_owned())
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_ok());
        assert_eq!(creations, 2);
        assert_eq!(attempts, 2);
        assert_eq!(slot, Some(2));
    }

    #[test]
    fn propagates_creation_and_retry_failures() {
        let mut slot = None;
        let result = run_with_retry(
            &mut slot,
            || Err::<u8, _>("no compositor".to_owned()),
            |_| Ok(()),
        );
        assert!(result.is_err());

        let mut slot = Some(1_u8);
        let mut creations = 0;
        let result = run_with_retry(
            &mut slot,
            || {
                creations += 1;
                Ok(2_u8)
            },
            |_| Err("still unavailable".to_owned()),
        );
        assert!(result.is_err());
        assert_eq!(creations, 1);
    }
}
