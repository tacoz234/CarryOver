//! Carryover-Setup.exe, what people download on Windows. It carries
//! carryover.exe and the WebView2 loader that carryover.exe needs beside it,
//! puts both in %LOCALAPPDATA%\CopyBlip, and opens Carryover's setup
//! wizard from there, which does the rest. That includes removing the
//! copyblip.exe of versions up to 0.4.1, once nothing points at it.
//!
//! carryover.exe can't be the download itself: Windows won't start it
//! without WebView2Loader.dll in the same folder.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(windows)]
#[path = "../../src/webview2.rs"]
#[allow(dead_code)] // The download page is for Carryover itself.
mod webview2;

const PROGRAM: &[u8] = include_bytes!(env!("CARRYOVER_EXE"));
const LOADER: &[u8] = include_bytes!(env!("CARRYOVER_LOADER"));

/// Matches `copyblip::control`: 32-byte random hex token in `%APPDATA%\CopyBlip\control`.
const CONTROL_TOKEN_LEN: usize = 64;

fn main() {
    if let Err(message) = run() {
        alert(&message);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("This PC has no LOCALAPPDATA folder.")?;
    let folder = PathBuf::from(base).join("CopyBlip");
    std::fs::create_dir_all(&folder)
        .map_err(|error| format!("Couldn't make {}: {error}", folder.display()))?;
    let program = folder.join("carryover.exe");

    stop_running();
    write(&program, PROGRAM)?;
    write(&folder.join("WebView2Loader.dll"), LOADER)?;
    // Antivirus can remove the program right after it lands.
    if !program.exists() {
        return Err(blocked(&folder));
    }
    // Carryover's windows, setup's included, need Microsoft's WebView2
    // Runtime. If this fails, setup explains and offers it again.
    #[cfg(windows)]
    if !webview2::is_installed()
        && let Err(error) = webview2::install(&std::env::temp_dir())
    {
        eprintln!("{error}");
    }
    std::process::Command::new(&program)
        .arg("setup")
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                blocked(&folder)
            } else {
                format!("Couldn't open Carryover's setup: {error}")
            }
        })?;
    Ok(())
}

/// Stops a running Carryover so its files can be replaced: politely, then,
/// for versions too old to listen, by force.
fn stop_running() {
    if ask_to_quit() {
        let deadline = Instant::now() + Duration::from_secs(8);
        while is_listening() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // copyblip.exe is the name up to 0.4.1.
    for image in ["carryover.exe", "copyblip.exe"] {
        let _ = hidden(r"System32\taskkill.exe").args(["/f", "/im", image]).status();
    }
}

fn control_endpoint() -> Option<(u16, String)> {
    let base = std::env::var_os("APPDATA")?;
    let path = PathBuf::from(base).join("CopyBlip").join("control");
    let text = std::fs::read_to_string(path).ok()?;
    let mut parts = text.split_whitespace();
    let port: u16 = parts.next()?.parse().ok()?;
    let token = parts.next()?;
    if port == 0
        || token.len() != CONTROL_TOKEN_LEN
        || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
        || parts.next().is_some()
    {
        return None;
    }
    Some((port, token.to_owned()))
}

fn send_control(command: &str) -> bool {
    let Some((port, token)) = control_endpoint() else {
        return false;
    };
    let address = (Ipv4Addr::LOCALHOST, port).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream
        .write_all(format!("{token} {command}\n").as_bytes())
        .is_err()
    {
        return false;
    }
    let mut reply = String::new();
    BufReader::new((&stream).take(64))
        .read_line(&mut reply)
        .is_ok()
        && reply.trim() == "ok"
}

fn ask_to_quit() -> bool {
    send_control("quit")
}

fn is_listening() -> bool {
    send_control("ping")
}

/// Writes a file, retrying while a copy that's still exiting holds it.
fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::write(path, bytes) {
            Ok(()) => return Ok(()),
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(300)),
            Err(error) => {
                return Err(format!(
                    "Couldn't write {}: {error}\n\nIf Carryover is open, quit it from its icon \
                     by the clock, then run setup again.",
                    path.display()
                ));
            }
        }
    }
}

fn blocked(folder: &Path) -> String {
    format!(
        "Windows Security probably removed Carryover. Open Windows Security, then \
         Virus & threat protection, then Protection history, and allow Carryover. \
         Or add an exclusion for\n{}\nThen run setup again.",
        folder.display()
    )
}

/// A program that comes with Windows, by its path below the Windows folder.
fn hidden(program: &str) -> std::process::Command {
    #[cfg(windows)]
    let program = webview2::system_program(program);
    let mut command = std::process::Command::new(program);
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(windows)]
fn alert(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::HSTRING;
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from("Carryover Setup"),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn alert(text: &str) {
    eprintln!("{text}");
}
