//! Microsoft's WebView2 Runtime, which draws Carryover's windows on Windows.
//! Windows 11 and most Windows 10 PCs have it, but it can be missing or
//! removed, and without it no window opens.
//!
//! Standard library only: the installer (installer/src/main.rs) includes
//! this file too.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Microsoft's Evergreen Bootstrapper, a small download that fetches and
/// installs the current runtime.
const BOOTSTRAPPER: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";
/// The runtime's client ID, under which it records its version.
const CLIENT: &str = r"Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";

/// Whether the runtime is installed, for this user or for the whole PC.
/// Checked the way Microsoft documents: a version under its client key.
pub fn is_installed() -> bool {
    [
        format!(r"HKLM\SOFTWARE\WOW6432Node\{CLIENT}"),
        format!(r"HKLM\SOFTWARE\{CLIENT}"),
        format!(r"HKCU\Software\{CLIENT}"),
    ]
    .iter()
    .any(|key| version(key).is_some_and(|version| version != "0.0.0.0"))
}

/// The full path of a program that comes with Windows, given below the
/// Windows folder. A bare name would be looked up beside the running program
/// first, and Carryover-Setup.exe runs from Downloads, where a web page can
/// have left a file named taskkill.exe or curl.exe.
pub fn system_program(name: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join(name)
}

fn version(key: &str) -> Option<String> {
    let output = hidden(r"System32\reg.exe")
        .args(["query", key, "/v", "pv"])
        .stdout(Stdio::piped())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // "    pv    REG_SZ    131.0.2903.70"
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.trim().strip_prefix("pv")?.trim().strip_prefix("REG_SZ"))
        .map(|version| version.trim().to_string())
        .filter(|version| !version.is_empty())
}

/// Downloads Microsoft's bootstrapper and runs it, which shows its own
/// progress. Without administrator rights it installs for this user.
pub fn install(folder: &Path) -> Result<(), String> {
    // A new folder, so nothing already in the temporary folder is beside the
    // program when it runs, where Windows would load DLLs from.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_nanos());
    let folder = folder.join(format!("carryover-webview2-{}-{unique}", std::process::id()));
    std::fs::create_dir(&folder)
        .map_err(|error| format!("Couldn't download Microsoft's WebView2 Runtime: {error}"))?;
    let ran = download_and_run(&folder.join("MicrosoftEdgeWebview2Setup.exe"));
    let _ = std::fs::remove_dir_all(&folder);
    ran?;
    if is_installed() {
        Ok(())
    } else {
        Err("Microsoft's WebView2 setup didn't finish.".into())
    }
}

fn download_and_run(setup: &Path) -> Result<(), String> {
    let downloaded = hidden(r"System32\curl.exe")
        .args(["--fail", "--silent", "--location", "--max-time", "120"])
        // What it downloads is run, so no redirect may leave HTTPS.
        .args(["--proto", "=https", "--proto-redir", "=https", "--output"])
        .arg(setup)
        .arg(BOOTSTRAPPER)
        .status()
        .map_err(|error| format!("Couldn't download Microsoft's WebView2 Runtime: {error}"))?;
    if !downloaded.success() {
        return Err("Couldn't download Microsoft's WebView2 Runtime. Check the internet connection.".into());
    }
    let ran = Command::new(setup).arg("/install").status();
    ran.map_err(|error| format!("Couldn't run Microsoft's WebView2 setup: {error}"))?;
    Ok(())
}

/// Microsoft's page for installing it by hand.
pub const DOWNLOAD_PAGE: &str = "https://developer.microsoft.com/microsoft-edge/webview2/";

fn hidden(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(system_program(program));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    command
}
