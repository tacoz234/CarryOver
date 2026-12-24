//! Notices when macOS keeps Carryover off the local network.
//!
//! Without Local Network permission, macOS still lets other devices connect
//! in, but drops Carryover's own mDNS announcements and its connections out,
//! with nothing on screen to say so. Sending one mDNS query from each local
//! address tells: a refused send means the permission is missing. The first
//! send is also what makes macOS ask, so this runs in the long-lived menu bar
//! process, where Apple says the question reliably appears.
// Only the Mac runs the check; elsewhere this builds for its tests.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::time::Duration;

const MDNS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353);

/// Where System Settings shows the Local Network permission.
#[cfg(target_os = "macos")]
pub const SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_LocalNetwork";

/// A standard mDNS question for Carryover's own service, the same one
/// discovery asks, so the probe is ordinary traffic.
fn query() -> Vec<u8> {
    let mut packet = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in ["_copyblip", "_tcp", "local"] {
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    // End of name, type PTR, class IN.
    packet.extend_from_slice(&[0, 0, 12, 0, 1]);
    packet
}

/// The addresses a probe goes out from: private IPv4 ones, which is where
/// the other devices are.
fn local_addresses() -> Vec<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| match interface.ip() {
            std::net::IpAddr::V4(ip) if !ip.is_loopback() && ip.is_private() => Some(ip),
            _ => None,
        })
        .collect()
}

/// Whether sends to the local network are refused: `None` when there's no
/// local address to try, `Some(true)` only when every address refuses.
fn refused(addresses: &[Ipv4Addr], send: impl Fn(Ipv4Addr) -> bool) -> Option<bool> {
    if addresses.is_empty() {
        return None;
    }
    Some(!addresses.iter().any(|&ip| send(ip)))
}

fn is_local_network_refusal(error: &std::io::Error) -> bool {
    // macOS reports blocked Local Network access as EHOSTUNREACH (65) or EPERM (1).
    // Transient wake errors like ENETDOWN / ENETUNREACH should not trigger a false alarm.
    error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(1 | 65))
}

fn send_from(ip: Ipv4Addr) -> bool {
    let Ok(socket) = UdpSocket::bind((ip, 0)) else {
        // An address that went away isn't a refusal.
        return true;
    };
    let _ = socket.set_multicast_ttl_v4(255);
    match socket.send_to(&query(), MDNS) {
        Ok(_) => true,
        Err(error) => !is_local_network_refusal(&error),
    }
}

/// Checks now and every 30 seconds. The flag is set after two refusals in a
/// row, so a network that's still coming up doesn't raise it.
#[cfg(target_os = "macos")]
pub fn watch() -> Arc<AtomicBool> {
    let blocked = Arc::new(AtomicBool::new(false));
    let flag = blocked.clone();
    std::thread::spawn(move || {
        let mut strikes = 0;
        loop {
            match refused(&local_addresses(), send_from) {
                Some(true) => strikes += 1,
                _ => strikes = 0,
            }
            let now = strikes >= 2;
            if flag.swap(now, Ordering::Relaxed) != now {
                if now {
                    eprintln!(
                        "macOS is keeping Carryover off the local network; turn it on in System Settings › Privacy & Security › Local Network"
                    );
                } else {
                    eprintln!("Carryover can reach the local network again");
                }
            }
            // Quicker while it might be the network still coming up.
            let wait = if strikes == 1 { 5 } else { 30 };
            std::thread::sleep(Duration::from_secs(wait));
        }
    });
    blocked
}

/// Opens the Local Network page in System Settings.
#[cfg(target_os = "macos")]
pub fn open_settings() {
    if let Err(error) = std::process::Command::new("/usr/bin/open")
        .arg(SETTINGS_URL)
        .spawn()
    {
        eprintln!("couldn't open System Settings: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_is_a_well_formed_mdns_question() {
        let packet = query();
        // One question, no answers.
        assert_eq!(&packet[..12], &[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            &packet[12..],
            b"\x09_copyblip\x04_tcp\x05local\x00\x00\x0c\x00\x01"
        );
    }

    #[test]
    fn blocked_only_when_every_address_refuses() {
        let one = Ipv4Addr::new(192, 168, 1, 2);
        let two = Ipv4Addr::new(10, 0, 0, 2);
        assert_eq!(refused(&[], |_| false), None);
        assert_eq!(refused(&[one, two], |_| false), Some(true));
        assert_eq!(refused(&[one, two], |ip| ip == two), Some(false));
        assert_eq!(refused(&[one], |_| true), Some(false));
    }
}
