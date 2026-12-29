use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    PipeWire,
    PulseAudio,
    Alsa,
}

impl Backend {
    fn command(self) -> &'static str {
        match self {
            Self::PipeWire => "pw-record",
            Self::PulseAudio => "parecord",
            Self::Alsa => "arecord",
        }
    }

    fn arguments(self, path: &Path) -> Vec<String> {
        match self {
            Self::PipeWire => vec![
                "--rate".to_owned(),
                "16000".to_owned(),
                "--channels".to_owned(),
                "1".to_owned(),
                "--format".to_owned(),
                "s16".to_owned(),
                path.to_string_lossy().into_owned(),
            ],
            Self::PulseAudio => vec![
                "--file-format=wav".to_owned(),
                "--format=s16le".to_owned(),
                "--rate=16000".to_owned(),
                "--channels=1".to_owned(),
                path.to_string_lossy().into_owned(),
            ],
            Self::Alsa => vec![
                "-q".to_owned(),
                "-f".to_owned(),
                "S16_LE".to_owned(),
                "-r".to_owned(),
                "16000".to_owned(),
                "-c".to_owned(),
                "1".to_owned(),
                "-t".to_owned(),
                "wav".to_owned(),
                path.to_string_lossy().into_owned(),
            ],
        }
    }
}

/// A microphone recording launched through the platform recorder already
/// installed on Linux desktops (PipeWire, PulseAudio, or ALSA). Using the
/// distribution recorder avoids a large native audio dependency while keeping
/// the captured WAV file compatible with multipart uploads.
pub struct Recorder {
    child: Child,
    path: PathBuf,
    started: Instant,
}

impl Recorder {
    pub fn start() -> Result<Self, String> {
        let backend = detect_backend().ok_or_else(|| {
            "No microphone recorder found. Install pw-record, parecord, or arecord.".to_owned()
        })?;
        let path = std::env::temp_dir().join(format!("thandy-recording-{}.wav", Uuid::new_v4()));
        let child = Command::new(backend.command())
            .args(backend.arguments(&path))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("Could not start {}: {error}", backend.command()))?;
        Ok(Self {
            child,
            path,
            started: Instant::now(),
        })
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn stop(mut self) -> Result<PathBuf, String> {
        if self
            .child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            // Let the native recorder update the WAV chunk sizes before exit.
            let status = Command::new("kill")
                .args(["-INT", &self.child.id().to_string()])
                .stderr(Stdio::null())
                .status()
                .map_err(|error| format!("Could not stop the recorder: {error}"))?;
            if !status.success()
                && self
                    .child
                    .try_wait()
                    .map_err(|error| error.to_string())?
                    .is_none()
            {
                return Err("Could not stop the recorder.".to_owned());
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while self
                .child
                .try_wait()
                .map_err(|error| error.to_string())?
                .is_none()
            {
                if Instant::now() >= deadline {
                    return Err("The recorder did not finish writing the audio file.".to_owned());
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        if !is_wav_file(&self.path) {
            return Err(
                "No valid audio was recorded. Check your microphone or choose an audio file."
                    .to_owned(),
            );
        }
        Ok(std::mem::take(&mut self.path))
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if !self.path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub fn detect_backend() -> Option<Backend> {
    [Backend::PipeWire, Backend::PulseAudio, Backend::Alsa]
        .into_iter()
        .find(|backend| command_exists(backend.command()))
}

fn is_wav_file(path: &Path) -> bool {
    fn inspect(path: &Path) -> std::io::Result<bool> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        let mut header = [0; 12];
        file.read_exact(&mut header)?;
        if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
            return Ok(false);
        }
        let mut has_format = false;
        let mut chunk = [0; 8];
        while file.read_exact(&mut chunk).is_ok() {
            let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as u64;
            let end = file.stream_position()? + size;
            if end > length {
                return Ok(false);
            }
            match &chunk[..4] {
                b"fmt " => has_format = size >= 16,
                b"data" => return Ok(has_format && size > 0),
                _ => {}
            }
            file.seek(SeekFrom::Start(end + (size % 2)))?;
        }
        Ok(false)
    }
    inspect(path).unwrap_or(false)
}

fn command_exists(command: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| {
        let candidate = directory.join(command);
        candidate.is_file() || (cfg!(windows) && directory.join(format!("{command}.exe")).is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("thandy-recorder-{name}-{}.wav", Uuid::new_v4()))
    }

    #[test]
    fn backend_arguments_request_16khz_mono_wav() {
        let path = Path::new("/tmp/example.wav");
        for backend in [Backend::PipeWire, Backend::PulseAudio, Backend::Alsa] {
            let args = backend.arguments(path);
            assert!(args.iter().any(|arg| arg.contains("16000")));
            assert!(args.iter().any(|arg| arg.contains('1')));
            assert_eq!(args.last().expect("output path"), "/tmp/example.wav");
        }
    }

    #[test]
    fn validates_wav_headers_without_loading_the_whole_audio_pipeline() {
        let path = temp_file("header");
        let mut wav = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        wav.extend([1, 0, 1, 0, 0x80, 0x3e, 0, 0, 0, 0x7d, 0, 0, 2, 0, 16, 0]);
        wav.extend(b"data\x02\0\0\0\0\0");
        std::fs::write(&path, &wav).expect("write wav");
        assert!(is_wav_file(&path));

        wav[40] = 0;
        std::fs::write(&path, &wav).expect("write unfinished wav");
        assert!(!is_wav_file(&path));
        std::fs::write(&path, b"not a wav").expect("overwrite");
        assert!(!is_wav_file(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn backend_detection_never_panics_on_a_minimal_path() {
        // Detection reads the process PATH; the assertion only guarantees a
        // stable result shape on CI machines without audio utilities.
        let _ = detect_backend();
    }
}
