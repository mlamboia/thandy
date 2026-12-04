use std::{
    collections::VecDeque,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
};

use directories::BaseDirs;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub enum Event {
    PublicUrl(String),
}

pub fn find_cloudflared() -> Option<PathBuf> {
    if let Ok(path) = install_path()
        && path.is_file()
    {
        return Some(path);
    }
    if let Some(path) = std::env::var_os("THANDY_CLOUDFLARED") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let executable = if cfg!(target_os = "windows") {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|path| path.join(executable))
        .find(|path| path.is_file())
}

pub fn install_path() -> Result<PathBuf, String> {
    let data_dir = BaseDirs::new()
        .ok_or_else(|| "Could not locate the user data directory.".to_owned())?
        .data_local_dir()
        .join("thandy/bin");
    Ok(data_dir.join(if cfg!(target_os = "windows") {
        "cloudflared.exe"
    } else {
        "cloudflared"
    }))
}

pub async fn download_cloudflared() -> Result<PathBuf, String> {
    let (asset_name, executable_name) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => ("cloudflared-linux-amd64", "cloudflared"),
        ("linux", "aarch64") => ("cloudflared-linux-arm64", "cloudflared"),
        ("windows", "x86_64") => ("cloudflared-windows-amd64.exe", "cloudflared.exe"),
        _ => {
            return Err(
                "Automatic installation currently supports Linux x86_64/ARM64 and Windows x64."
                    .to_owned(),
            );
        }
    };
    let client = reqwest::Client::builder()
        .user_agent(concat!("Thandy/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| error.to_string())?;
    let release: serde_json::Value = client
        .get("https://api.github.com/repos/cloudflare/cloudflared/releases/latest")
        .send()
        .await
        .map_err(|error| format!("Could not check Cloudflare releases: {error}"))?
        .error_for_status()
        .map_err(|error| format!("Could not check Cloudflare releases: {error}"))?
        .json()
        .await
        .map_err(|error| format!("Could not read the Cloudflare release metadata: {error}"))?;
    let asset = release["assets"]
        .as_array()
        .and_then(|assets| assets.iter().find(|asset| asset["name"] == asset_name))
        .ok_or_else(|| format!("Cloudflare did not publish {asset_name} for this system."))?;
    let download_url = asset["browser_download_url"]
        .as_str()
        .ok_or_else(|| "The Cloudflare release has no download URL.".to_owned())?;
    let expected_digest = asset["digest"]
        .as_str()
        .and_then(|value| value.strip_prefix("sha256:"))
        .ok_or_else(|| "The Cloudflare release did not provide a SHA-256 checksum.".to_owned())?;
    let download = client
        .get(download_url)
        .send()
        .await
        .map_err(|error| format!("Could not download cloudflared: {error}"))?
        .error_for_status()
        .map_err(|error| format!("Could not download cloudflared: {error}"))?;
    if download
        .content_length()
        .is_some_and(|size| size > 100 * 1024 * 1024)
    {
        return Err("The cloudflared download exceeds the 100 MiB safety limit.".to_owned());
    }
    let bytes = download
        .bytes()
        .await
        .map_err(|error| format!("Could not read the cloudflared download: {error}"))?;
    if bytes.len() > 100 * 1024 * 1024 {
        return Err("The cloudflared download exceeds the 100 MiB safety limit.".to_owned());
    }
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if digest != expected_digest {
        return Err("The cloudflared checksum does not match the official release.".to_owned());
    }

    let destination = install_path()?;
    let parent = destination
        .parent()
        .ok_or_else(|| "Could not locate the Thandy binary directory.".to_owned())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = parent.join(format!("{executable_name}.download"));
    std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| error.to_string())?;
    }
    std::fs::rename(&temporary, &destination).map_err(|error| error.to_string())?;
    Ok(destination)
}

pub fn spawn_tunnel(
    executable: &std::path::Path,
    local_address: std::net::SocketAddr,
    events: Arc<Mutex<VecDeque<Event>>>,
) -> Result<Child, String> {
    let mut child = Command::new(executable)
        .args([
            "tunnel",
            "--no-autoupdate",
            "--url",
            &format!("http://{local_address}"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not start the Cloudflare tunnel: {error}"))?;

    if let Some(stdout) = child.stdout.take() {
        let events = Arc::clone(&events);
        let _ = thread::Builder::new()
            .name("thandy-tunnel-stdout".to_owned())
            .spawn(move || watch_output(BufReader::new(stdout), events));
    }
    if let Some(stderr) = child.stderr.take() {
        let _ = thread::Builder::new()
            .name("thandy-tunnel-stderr".to_owned())
            .spawn(move || watch_output(BufReader::new(stderr), events));
    }
    Ok(child)
}

fn watch_output(reader: impl BufRead, events: Arc<Mutex<VecDeque<Event>>>) {
    for line in reader.lines().map_while(Result::ok) {
        let Some(url) = line.split_whitespace().find_map(public_url_in) else {
            continue;
        };
        if let Ok(mut events) = events.lock() {
            events.clear();
            events.push_back(Event::PublicUrl(url));
        }
    }
}

fn public_url_in(value: &str) -> Option<String> {
    let start = value.find("https://")?;
    let value = value[start..].split_whitespace().next()?;
    let value = value.trim_matches(|character: char| {
        matches!(
            character,
            '\'' | '"' | ',' | '.' | ')' | ']' | '}' | '\u{1b}'
        )
    });
    let host = value.strip_prefix("https://")?;
    let host = host.split('/').next()?;
    host.ends_with(".trycloudflare.com")
        .then(|| value.to_owned())
}
