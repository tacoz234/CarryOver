//! Starting Carryover at login, with its tray icon.
//!
//! - **macOS:** a LaunchAgent, the same one `scripts/install-mac-agent.sh`
//!   writes. Turning it off removes the file but leaves this run going.
//! - **Windows:** a value under the current user's `Run` key.
#[cfg(target_os = "macos")]
use anyhow::Context;
use anyhow::Result;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;

#[cfg(any(target_os = "macos", test))]
pub const LABEL: &str = "com.coledeterman.copyblip";

/// Starts this program at login, or stops doing so.
pub fn set_enabled(enabled: bool) -> Result<()> {
    set_enabled_for(&std::env::current_exe()?, enabled)
}

#[cfg(target_os = "macos")]
pub fn plist() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("no home folder")?;
    Ok(PathBuf::from(home).join(format!("Library/LaunchAgents/{LABEL}.plist")))
}

#[cfg(target_os = "macos")]
pub fn is_enabled() -> bool {
    plist().is_ok_and(|path| path.exists())
}

/// Starts at login with the menu bar icon. Restarts after a crash or an
/// update, but Quit keeps it stopped until the next login.
#[cfg(target_os = "macos")]
pub fn set_enabled_for(program: &Path, enabled: bool) -> Result<()> {
    let path = plist()?;
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        return Ok(());
    }
    let home = std::env::var("HOME")?;
    std::fs::create_dir_all(PathBuf::from(&home).join("Library/Logs"))?;
    let plist = agent_plist(&program.to_string_lossy(), &home);
    std::fs::create_dir_all(path.parent().context("no LaunchAgents folder")?)?;
    std::fs::write(path, plist)?;
    Ok(())
}

/// Rewrites a login item made by an earlier version for this same program,
/// so it names the app it belongs to. Without that, macOS can't tell whose
/// Local Network permission applies, may never ask, and keeps Carryover off
/// the network. launchd reads the change at the next login.
#[cfg(target_os = "macos")]
pub fn refresh() -> Result<()> {
    let path = plist()?;
    let Ok(current) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    let program = std::env::current_exe()?;
    let home = std::env::var("HOME")?;
    let wanted = agent_plist(&program.to_string_lossy(), &home);
    // Leaves a login item for another copy of Carryover alone.
    if current != wanted && current.contains(&escape(&program.to_string_lossy())) {
        std::fs::write(path, wanted)?;
        eprintln!("updated the login item so macOS knows it belongs to Carryover");
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The LaunchAgent. AssociatedBundleIdentifiers ties it to Carryover.app,
/// which is how macOS finds the app's name and Local Network permission for
/// a login item not installed with SMAppService (Apple TN3179).
#[cfg(any(target_os = "macos", test))]
fn agent_plist(program: &str, home: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>AssociatedBundleIdentifiers</key>
  <array><string>{BUNDLE_ID}</string></array>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>run</string><string>--tray</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardErrorPath</key><string>{}/Library/Logs/CopyBlip.log</string>
</dict>
</plist>
"#,
        escape(program),
        escape(home)
    )
}

/// Carryover.app's CFBundleIdentifier, from scripts/package-mac.sh.
#[cfg(any(target_os = "macos", test))]
const BUNDLE_ID: &str = "com.coledeterman.carryover";

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
pub(crate) fn reg(args: &[&str]) -> Result<bool> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = std::process::Command::new(crate::webview2::system_program(r"System32\reg.exe"))
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    Ok(status.success())
}

#[cfg(windows)]
pub fn is_enabled() -> bool {
    reg(&["query", RUN_KEY, "/v", "CopyBlip"]).unwrap_or(false)
}

#[cfg(windows)]
pub fn set_enabled_for(program: &Path, enabled: bool) -> Result<()> {
    if !enabled {
        if is_enabled() {
            anyhow::ensure!(
                reg(&["delete", RUN_KEY, "/v", "CopyBlip", "/f"])?,
                "couldn't remove the login item"
            );
        }
        return Ok(());
    }
    let command = format!("\"{}\" run --background --tray", program.display());
    anyhow::ensure!(
        reg(&[
            "add", RUN_KEY, "/v", "CopyBlip", "/t", "REG_SZ", "/d", &command, "/f"
        ])?,
        "couldn't add the login item"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn desktop_file() -> Result<std::path::PathBuf> {
    use anyhow::Context;
    Ok(crate::config::default_dir()?
        .parent()
        .context("no config folder")?
        .join("autostart/com.coledeterman.carryover.desktop"))
}

#[cfg(target_os = "linux")]
pub fn is_enabled() -> bool {
    desktop_file().is_ok_and(|path| path.exists())
}

#[cfg(target_os = "linux")]
pub fn set_enabled_for(program: &Path, enabled: bool) -> Result<()> {
    set_enabled_for_in(program, enabled, &crate::config::default_dir()?)
}

#[cfg(target_os = "linux")]
pub fn refresh_if_enabled_in(program: &Path, dir: &Path) -> Result<()> {
    let Ok(path) = desktop_file() else {
        return Ok(());
    };
    let Ok(existing) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    // Only upgrade an entry already pointing at this executable so we never
    // overwrite a custom user path or a test binary's autostart file.
    let expected_exec = format!("Exec={} ", crate::linux_install::exec_argument(program)?);
    if existing.contains(&expected_exec) && !existing.contains(" --log ") {
        set_enabled_for_in(program, true, dir)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn set_enabled_for_in(program: &Path, enabled: bool, dir: &Path) -> Result<()> {
    let path = desktop_file()?;
    if !enabled {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    let program = crate::linux_install::exec_argument(program)?;
    let dir = crate::linux_install::exec_argument(dir)?;
    std::fs::write(
        path,
        format!(
            "[Desktop Entry]\nType=Application\nName=Carryover\nExec={program} run --tray --log --config-dir {dir}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
        ),
    )?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
fn desktop_entry(program: &Path) -> Result<String> {
    Ok(format!(
        "Exec={} run --tray",
        crate::linux_install::exec_argument(program)?
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn desktop_exec_quotes_paths_and_escapes_field_codes() {
        let entry = desktop_entry(Path::new("/home/test/My Apps/100%/copyblip")).unwrap();
        assert!(entry.contains("Exec=\"/home/test/My Apps/100%%/copyblip\" run --tray"));
        let entry = desktop_entry(Path::new("/tmp/$a`b\"c\\d")).unwrap();
        assert!(entry.contains(r#"Exec="/tmp/\\$a\\`b\\"c\\\\d" run --tray"#));
        assert!(desktop_entry(Path::new("/tmp/bad\npath")).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_item_names_the_app_and_escapes_paths() {
        let plist = agent_plist("/Applications/A&B.app/Contents/MacOS/copyblip", "/Users/me");
        assert!(plist.contains(
            "<key>AssociatedBundleIdentifiers</key>\n  <array><string>com.coledeterman.carryover</string></array>"
        ));
        assert!(plist.contains("<string>/Applications/A&amp;B.app/Contents/MacOS/copyblip</string>"));
        assert!(plist.contains("<string>com.coledeterman.copyblip</string>"));
        assert!(plist.contains("/Users/me/Library/Logs/CopyBlip.log"));
    }
}
