//! Screenshot capture through the XDG desktop portal (with a small native
//! fallback on macOS/Windows). The portal returns a `file://` URI; desktop
//! services differ in whether they encode spaces and non-ASCII characters, so
//! URI handling and PNG validation live in testable helpers separate from the
//! live D-Bus request.

use std::path::{Path, PathBuf};

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// Converts the `file://` URI returned by a screenshot source into a local
/// path, rejecting remote or non-file URIs.
#[cfg_attr(not(test), allow(dead_code))]
pub fn path_from_uri(uri: &str) -> Result<PathBuf, String> {
    let url = url::Url::parse(uri)
        .map_err(|error| format!("The screenshot source returned an invalid URI: {error}"))?;
    path_from_url(&url)
}

pub fn path_from_url(url: &url::Url) -> Result<PathBuf, String> {
    if url.scheme() != "file" {
        return Err("The screenshot portal returned a non-file URI.".to_owned());
    }
    url.to_file_path().map_err(|_| {
        "The screenshot portal returned a file URI that cannot be opened locally.".to_owned()
    })
}

/// Checks that the captured file exists and is a PNG produced by the
/// compositor/portal before the annotation editor opens it.
pub fn validate_capture(path: PathBuf) -> Result<PathBuf, String> {
    let metadata = std::fs::metadata(&path).map_err(|error| {
        format!(
            "The screenshot was not saved to {}: {error}",
            path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err("The screenshot portal did not return a regular file.".to_owned());
    }
    if metadata.len() < PNG_SIGNATURE.len() as u64 {
        return Err("The screenshot portal produced an empty or truncated image.".to_owned());
    }
    let mut header = [0_u8; 8];
    {
        use std::io::Read;
        let mut file = std::fs::File::open(&path)
            .map_err(|error| format!("Could not open the screenshot: {error}"))?;
        file.read_exact(&mut header)
            .map_err(|error| format!("Could not read the screenshot: {error}"))?;
    }
    if header != PNG_SIGNATURE {
        return Err("The screenshot portal returned a file that is not a PNG image.".to_owned());
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
pub async fn capture_interactive() -> Result<PathBuf, String> {
    let response = ashpd::desktop::screenshot::Screenshot::request()
        .interactive(true)
        .modal(true)
        .send()
        .await
        .map_err(|error| format!("The desktop screenshot portal is unavailable: {error}"))?
        .response()
        .map_err(|error| format!("The screenshot request was cancelled or failed: {error}"))?;
    let path = path_from_url(response.uri())?;
    validate_capture(path)
}

#[cfg(not(target_os = "linux"))]
pub async fn capture_interactive() -> Result<PathBuf, String> {
    let path = std::env::temp_dir().join(format!("thandy-screenshot-{}.png", uuid::Uuid::new_v4()));
    crate::platform::capture_screenshot_interactive(&path).await?;
    validate_capture(path)
}

/// Best-effort cleanup of a screenshot that was never imported into the editor.
#[allow(dead_code)]
pub fn discard(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_directory() -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("thandy-screenshot-portal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).expect("create temp dir");
        directory
    }

    #[test]
    fn converts_file_uris_with_spaces_and_unicode() {
        let path = path_from_uri("file:///tmp/Thandy%20Captura%20%C3%A7%C3%A3o.png").unwrap();
        assert_eq!(path, PathBuf::from("/tmp/Thandy Captura ção.png"));
        let url = url::Url::parse("file:///home/user/print%20final.png").unwrap();
        assert_eq!(
            path_from_url(&url).unwrap(),
            PathBuf::from("/home/user/print final.png")
        );
    }

    #[test]
    fn rejects_non_file_uris() {
        assert!(path_from_uri("https://example.com/shot.png").is_err());
        assert!(path_from_uri("not a uri").is_err());
        assert!(path_from_uri("file://remote-host/share/shot.png").is_err());
    }

    #[test]
    fn validates_png_captures_and_rejects_other_payloads() {
        let directory = temp_directory();
        let valid = directory.join("valid.png");
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&[0; 16]);
        std::fs::write(&valid, png).unwrap();
        assert_eq!(validate_capture(valid.clone()).unwrap(), valid);

        let invalid = directory.join("fake.png");
        std::fs::write(&invalid, b"not a png file at all").unwrap();
        assert!(validate_capture(invalid).is_err());

        let empty = directory.join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        assert!(validate_capture(empty).is_err());

        assert!(validate_capture(directory.join("missing.png")).is_err());
        let _ = std::fs::remove_dir_all(directory);
    }
}
