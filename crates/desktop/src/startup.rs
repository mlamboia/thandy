use std::path::PathBuf;

use auto_launch::AutoLaunch;

fn executable_path() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
fn launcher() -> Result<AutoLaunch, String> {
    use auto_launch::LinuxLaunchMode;

    let path = executable_path()?;
    let path = path.to_string_lossy();
    Ok(AutoLaunch::new(
        "Thandy",
        &path,
        LinuxLaunchMode::XdgAutostart,
        &["--background"],
    ))
}

#[cfg(target_os = "windows")]
fn launcher() -> Result<AutoLaunch, String> {
    use auto_launch::WindowsEnableMode;

    let path = executable_path()?;
    let path = path.to_string_lossy();
    Ok(AutoLaunch::new(
        "Thandy",
        &path,
        WindowsEnableMode::CurrentUser,
        &["--background"],
    ))
}

#[cfg(target_os = "macos")]
fn launcher() -> Result<AutoLaunch, String> {
    use auto_launch::MacOSLaunchMode;

    let path = executable_path()?;
    let path = path.to_string_lossy();
    Ok(AutoLaunch::new(
        "Thandy",
        &path,
        MacOSLaunchMode::LaunchAgent,
        &["--background"],
        &["com.thandy.thandy"],
        "",
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn launcher() -> Result<AutoLaunch, String> {
    Err("Automatic startup is not supported on this platform.".to_owned())
}

pub fn is_enabled() -> Result<bool, String> {
    launcher()?.is_enabled().map_err(|error| error.to_string())
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let launcher = launcher()?;
    let result = if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    };
    result.map_err(|error| error.to_string())
}
