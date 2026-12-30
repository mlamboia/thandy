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
    /// macOS AVFoundation capture through ffmpeg.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Ffmpeg,
}

impl Backend {
    fn command(self) -> &'static str {
        match self {
            Self::PipeWire => "pw-record",
            Self::PulseAudio => "parecord",
            Self::Alsa => "arecord",
            Self::Ffmpeg => "ffmpeg",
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
            Self::Ffmpeg => vec![
                "-hide_banner".to_owned(),
                "-loglevel".to_owned(),
                "error".to_owned(),
                "-f".to_owned(),
                "avfoundation".to_owned(),
                "-i".to_owned(),
                ":0".to_owned(),
                "-ar".to_owned(),
                "16000".to_owned(),
                "-ac".to_owned(),
                "1".to_owned(),
                "-c:a".to_owned(),
                "pcm_s16le".to_owned(),
                "-y".to_owned(),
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
        let backend = detect_backend().ok_or_else(recorder_help)?;
        let path = std::env::temp_dir().join(format!("thandy-recording-{}.wav", Uuid::new_v4()));
        Self::start_with_program(
            PathBuf::from(backend.command()),
            backend.arguments(&path),
            path,
        )
    }

    /// Launches an explicit recorder executable. Production uses this with the
    /// detected desktop recorder; integration tests point it at a deterministic
    /// WAV-producing stub so the full start/stop/validate flow is covered
    /// without a microphone.
    fn start_with_program(
        program: PathBuf,
        args: Vec<String>,
        path: PathBuf,
    ) -> Result<Self, String> {
        let child = Command::new(&program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("Could not start {}: {error}", program.display()))?;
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
            crate::platform::interrupt_process(self.child.id())?;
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
    #[cfg(target_os = "linux")]
    let backends: &[Backend] = &[Backend::PipeWire, Backend::PulseAudio, Backend::Alsa];
    #[cfg(target_os = "macos")]
    let backends: &[Backend] = &[Backend::Ffmpeg];
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let backends: &[Backend] = &[];
    backends
        .iter()
        .copied()
        .find(|backend| crate::platform::command_exists(backend.command()))
}

fn recorder_help() -> String {
    #[cfg(target_os = "linux")]
    {
        "No microphone recorder found. Install pw-record, parecord, or arecord.".to_owned()
    }
    #[cfg(target_os = "macos")]
    {
        "No microphone recorder found. Install ffmpeg or choose an audio file instead.".to_owned()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        "Live microphone recording is not available on this platform; choose an audio file instead."
            .to_owned()
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("thandy-recorder-{name}-{}.wav", Uuid::new_v4()))
    }

    #[test]
    fn backend_arguments_request_16khz_mono_wav() {
        let path = Path::new("/tmp/example.wav");
        for backend in [
            Backend::PipeWire,
            Backend::PulseAudio,
            Backend::Alsa,
            Backend::Ffmpeg,
        ] {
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

    #[cfg(unix)]
    fn fake_recorder_script(body: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("thandy-recorder-bin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).expect("create stub dir");
        let program = directory.join("stub-recorder");
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).expect("write stub");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub");
        (directory, program)
    }

    #[cfg(unix)]
    #[test]
    fn recorder_start_stop_validates_a_wav_written_by_the_backend() {
        // Minimal valid 16 kHz mono 16-bit PCM WAV with two sample frames.
        let wav = "RIFF\\046\\000\\000\\000WAVEfmt \\020\\000\\000\\000\\001\\000\\001\\000\\200\\076\\000\\000\\000\\375\\000\\000\\002\\000\\020\\000data\\004\\000\\000\\000\\000\\000\\000\\000";
        let (directory, script) = fake_recorder_script(&format!(
            "out=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\nprintf '{wav}' > \"$out\"\ntrap 'exit 0' INT TERM\nwhile true; do sleep 0.05; done"
        ));
        let output = directory.join("capture.wav");
        let args = vec![
            script.to_string_lossy().into_owned(),
            output.to_string_lossy().into_owned(),
        ];
        let recorder = Recorder::start_with_program(PathBuf::from("/bin/sh"), args, output.clone())
            .expect("start stub recorder");
        thread::sleep(Duration::from_millis(80));
        let path = recorder.stop().expect("stop stub recorder");
        assert_eq!(path, output);
        assert!(is_wav_file(&path));
        assert_eq!(
            std::fs::metadata(&path).expect("wav metadata").len(),
            44 + 4
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[cfg(unix)]
    #[test]
    fn recorder_stop_rejects_missing_or_invalid_audio() {
        let (directory, script) =
            fake_recorder_script("trap 'exit 0' INT TERM\nwhile true; do sleep 0.05; done");
        let output = directory.join("silent.wav");
        let args = vec![
            script.to_string_lossy().into_owned(),
            output.to_string_lossy().into_owned(),
        ];
        let recorder = Recorder::start_with_program(PathBuf::from("/bin/sh"), args, output.clone())
            .expect("start stub recorder");
        thread::sleep(Duration::from_millis(40));
        let error = recorder.stop().expect_err("empty output must be rejected");
        assert!(error.contains("No valid audio"));
        assert!(!output.exists());
        let _ = std::fs::remove_dir_all(directory);
    }
}
