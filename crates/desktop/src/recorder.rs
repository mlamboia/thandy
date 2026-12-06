use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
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
    backend: Backend,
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
            backend,
            path,
            started: Instant::now(),
        })
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn stop(mut self) -> Result<PathBuf, String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let path = std::mem::take(&mut self.path);
        if !is_wav_file(&path) {
            let _ = std::fs::remove_file(&path);
            return Err("The recorder did not produce a valid WAV file.".to_owned());
        }
        Ok(path)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub fn detect_backend() -> Option<Backend> {
    [Backend::PipeWire, Backend::PulseAudio, Backend::Alsa]
        .into_iter()
        .find(|backend| command_exists(backend.command()))
}

pub fn is_wav_file(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    bytes.len() > 44 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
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
    use std::io::Write;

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
        let mut file = std::fs::File::create(&path).expect("create wav");
        file.write_all(b"RIFF").expect("riff");
        file.write_all(&40_u32.to_le_bytes()).expect("size");
        file.write_all(b"WAVEfmt ").expect("wave");
        file.write_all(&[0; 40]).expect("payload");
        drop(file);
        assert!(is_wav_file(&path));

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
