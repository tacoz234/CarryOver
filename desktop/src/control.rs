//! Lets a second launch talk to the copy that's already running: opening
//! Carryover from the Start menu or Finder shows the running copy's window,
//! and installing over a running copy asks it to quit first.
//!
//! Each user/config directory binds an OS-assigned localhost port and writes
//! its port and a random 32-byte hex token to a private `control` file inside
//! that directory. Every command must present that token.
use crate::config::write_private;
use anyhow::Result;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const FILE_NAME: &str = "control";
const TOKEN_BYTES: usize = 32;
const MAX_LINE: u64 = 256;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    /// Show the main window.
    Open,
    /// Quit, so the program can be replaced.
    Quit,
}

impl Command {
    fn name(self) -> &'static str {
        match self {
            Command::Open => "open",
            Command::Quit => "quit",
        }
    }
}

/// Removes the `control` file on clean exit if it still points to this listener.
pub struct Guard {
    path: PathBuf,
    contents: String,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path).ok().as_deref() == Some(self.contents.as_str()) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Accepts authenticated commands on a background thread and records the
/// bound port and token in `dir/control`.
pub fn listen(dir: &Path, handle: impl Fn(Command) + Send + 'static) -> Result<Guard> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let token = hex::encode(rand::random::<[u8; TOKEN_BYTES]>());
    let contents = format!("{port} {token}\n");
    let path = write_endpoint(dir, &contents)?;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                // Such as too many open files. Retrying right away would spin.
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let mut line = String::new();
            let read = BufReader::new((&stream).take(MAX_LINE)).read_line(&mut line);
            if !matches!(read, Ok(n) if n > 0) || !line.ends_with('\n') {
                continue;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            let Some((given, name)) = trimmed.split_once(' ') else {
                continue;
            };
            if !tokens_match(&token, given) {
                continue;
            }
            match name {
                "ping" => {
                    let _ = (&stream).write_all(b"ok\n");
                }
                "open" => {
                    let _ = (&stream).write_all(b"ok\n");
                    handle(Command::Open);
                }
                "quit" => {
                    let _ = (&stream).write_all(b"ok\n");
                    handle(Command::Quit);
                }
                _ => continue,
            }
        }
    });
    Ok(Guard { path, contents })
}

/// Sends a command to the running copy for `dir`. False if none is running.
pub fn send(dir: &Path, command: Command) -> bool {
    if read_endpoint(dir).is_none() && command == Command::Quit {
        // Versions up to 0.4.0 listen on a fixed port with no token and
        // write no control file. Installing over one of them still has to
        // stop it, or the new copy can't take over the sync port.
        return send_legacy_quit();
    }
    send_raw(dir, command.name())
}

/// The port versions up to 0.4.0 listen on.
const LEGACY_PORT: u16 = 47821;

fn send_legacy_quit() -> bool {
    let address = (Ipv4Addr::LOCALHOST, LEGACY_PORT).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream.write_all(b"quit\n").is_err() {
        return false;
    }
    let mut reply = String::new();
    let quit = BufReader::new((&stream).take(64))
        .read_line(&mut reply)
        .is_ok()
        && reply.trim() == "ok";
    if quit {
        // Waits for it to let go of the port, as stop_running does for
        // current versions through is_running.
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < deadline
            && TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok()
        {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    quit
}

/// Whether the copy for `dir` is running, without asking it to do anything.
pub fn is_running(dir: &Path) -> bool {
    send_raw(dir, "ping")
}

fn write_endpoint(dir: &Path, contents: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(FILE_NAME);
    let temp = dir.join(format!(
        ".{FILE_NAME}-{}",
        hex::encode(rand::random::<[u8; 8]>())
    ));
    write_private(&temp, contents.as_bytes())?;
    if let Err(error) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(path)
}

fn read_endpoint(dir: &Path) -> Option<(u16, String)> {
    let text = std::fs::read_to_string(dir.join(FILE_NAME)).ok()?;
    let mut parts = text.split_whitespace();
    let port: u16 = parts.next()?.parse().ok()?;
    let token = parts.next()?;
    if port == 0
        || token.len() != TOKEN_BYTES * 2
        || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
        || parts.next().is_some()
    {
        return None;
    }
    Some((port, token.to_owned()))
}

fn send_raw(dir: &Path, name: &str) -> bool {
    let Some((port, token)) = read_endpoint(dir) else {
        return false;
    };
    let address = (Ipv4Addr::LOCALHOST, port).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream
        .write_all(format!("{token} {name}\n").as_bytes())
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

fn tokens_match(expected: &str, given: &str) -> bool {
    let a = expected.as_bytes();
    let b = given.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "carryover-control-{label}-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn right_token_is_accepted_and_dispatches_commands() {
        let dir = temp_dir("accepted");
        let (tx, rx) = mpsc::channel();
        let guard = listen(&dir, move |command| {
            let _ = tx.send(command);
        })
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(FILE_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(is_running(&dir));
        assert!(rx.try_recv().is_err());

        assert!(send(&dir, Command::Open));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), Command::Open);

        assert!(send(&dir, Command::Quit));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), Command::Quit);

        drop(guard);
        assert!(!dir.join(FILE_NAME).exists());
        assert!(!is_running(&dir));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrong_or_missing_token_is_rejected() {
        let dir = temp_dir("rejected");
        let (tx, rx) = mpsc::channel();
        let _guard = listen(&dir, move |command| {
            let _ = tx.send(command);
        })
        .unwrap();

        let (port, real_token) = read_endpoint(&dir).unwrap();
        let wrong_token = hex::encode([0xaa; TOKEN_BYTES]);
        assert_ne!(real_token, wrong_token);

        // Another dir pointing at the same port with a different token must not
        // see this instance as running or be able to control it.
        let other = temp_dir("other-user");
        write_endpoint(&other, &format!("{port} {wrong_token}\n")).unwrap();
        assert!(!is_running(&other));
        assert!(!send(&other, Command::Quit));

        // Direct unauthenticated / bad-token / unknown commands are ignored.
        for payload in [
            "quit\n".to_owned(),
            "open\n".to_owned(),
            format!("{wrong_token} quit\n"),
            format!("{} quit\n", &real_token[..16]),
            format!("{real_token} bogus\n"),
        ] {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            stream.write_all(payload.as_bytes()).unwrap();
            let mut reply = String::new();
            let _ = BufReader::new(&stream).read_line(&mut reply);
            assert_ne!(reply.trim(), "ok", "payload unexpectedly accepted: {payload:?}");
        }

        // Still responsive to the real token, and none of the bad commands ran.
        assert!(send(&dir, Command::Open));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), Command::Open);
        assert!(rx.try_recv().is_err());

        std::fs::remove_dir_all(other).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_file_reports_not_running() {
        let dir = temp_dir("stale");
        assert!(!is_running(&dir));

        let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);

        let token = hex::encode(rand::random::<[u8; TOKEN_BYTES]>());
        write_endpoint(&dir, &format!("{port} {token}\n")).unwrap();

        assert!(!is_running(&dir));
        assert!(!send(&dir, Command::Open));

        std::fs::remove_dir_all(dir).unwrap();
    }
}
