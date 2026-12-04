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
