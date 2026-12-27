//! Moves clips between the local clipboard and connected peers.
use crate::clipboard::{Clipboard, Content};
use crate::history::{Direction, History};
use crate::protocol::{
    GroupKey, MAX_HELLO_FRAME, MAX_IMAGE, MAX_TEXT, Message, Opener, Origin, Presence, Role,
    Sealer, handshake, is_valid_clip_id,
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How long a connection has, in total, to finish the nonce exchange and
/// both hellos.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Incoming connections that haven't yet proven they hold the group key.
/// More are dropped on accept, so strangers on the network can't tie up
/// unbounded threads and memory.
const MAX_PENDING_HANDSHAKES: usize = 32;
/// How many of those one address may hold, so a single stalling host can't
/// keep everyone else out.
const MAX_PENDING_PER_ADDRESS: usize = 8;
/// How often a rejected incoming connection is logged. Anyone on the network
/// can cause one, and mustn't be able to fill the disk with log lines.
const REJECTED_LOG_INTERVAL: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(45);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REMEMBERED_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECTED_RECHECK_INTERVAL: Duration = Duration::from_secs(2);
const REMEMBERED_SYNC_INTERVAL: Duration = Duration::from_secs(10);
const MAX_RETRY: Duration = Duration::from_secs(10);
const REMEMBERED_MAX_RETRY: Duration = Duration::from_secs(60);
const MAX_REMEMBERED_AGE_SECS: u64 = 30 * 24 * 3600;
const SEEN_LIMIT: usize = 512;
/// Matches the iPhone app's limit on device names.
const MAX_ORIGIN_NAME: usize = 256;
const MAX_FORGOTTEN: usize = 128;
const MAX_PEER_ADDRESSES: usize = 8;
const MAX_PRESENCE_ADDRESSES: usize = 4;
const MAX_INCOMING_ADDRESSES: usize = 64;
const MAX_PRESENCE_DEVICES: usize = 64;
const MAX_REMEMBERED_DIALERS: usize = 32;

type Hash = [u8; 32];

fn invalid_size(content: &Content) -> bool {
    match content {
        // Syncing an empty copy would only wipe the other clipboards.
        Content::Text(text) => !(1..=MAX_TEXT).contains(&text.len()),
        Content::Image(png) => !(1..=MAX_IMAGE).contains(&png.len()),
    }
}

fn to_message(id: String, content: Content, from: Option<Origin>) -> Message {
    match content {
        Content::Text(text) => Message::Clip { id, text, from },
        Content::Image(png) => Message::Image { id, png, from },
    }
}

fn holds(message: &Message, content: &Content) -> bool {
    match (message, content) {
        (Message::Clip { text, .. }, Content::Text(other)) => text == other,
        (Message::Image { png, .. }, Content::Image(other)) => png == other,
        _ => false,
    }
}

fn origin_of(message: &Message) -> Option<Origin> {
    match message {
        Message::Clip { from, .. } | Message::Image { from, .. } => from.clone(),
        _ => None,
    }
}

/// The origin a peer claimed for a clip, if it's well formed. Peers hold the
/// group key, so this is only a label.
fn claimed_origin(from: Option<Origin>) -> Option<Origin> {
    from.filter(|origin| {
        crate::config::is_valid_device_id(&origin.device)
            && !origin.name.trim().is_empty()
            && origin.name.len() <= MAX_ORIGIN_NAME
    })
}

fn clip_id(message: &Message) -> Option<&str> {
    match message {
        Message::Clip { id, .. } | Message::Image { id, .. } => Some(id),
        _ => None,
    }
}

/// Invite links carry the group key, so they stay on this computer.
fn is_invite_link(text: &str) -> bool {
    let text = text.trim().as_bytes();
    ["carryover://join?", "copyblip://join?"]
        .iter()
        .any(|scheme| {
            text.get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme.as_bytes()))
        })
}

fn is_phone_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("iphone") || lower.contains("ipad") || lower.contains("ipod")
}

fn is_shared_range_v4(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && second & 0xc0 == 64
}

/// Only LAN or mesh-VPN (Tailscale `100.64.0.0/10`) endpoints are remembered
/// or shared across peers. Public and loopback addresses are rejected.
fn rememberable_endpoint(addr: SocketAddr) -> Option<String> {
    if addr.port() == 0 {
        return None;
    }
    let allowed = match addr.ip() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local() || is_shared_range_v4(ip),
        IpAddr::V6(ip) => ip.is_unique_local(),
    };
    allowed.then(|| addr.to_string())
}

fn parse_rememberable_endpoint(text: &str) -> Option<String> {
    text.parse::<SocketAddr>()
        .ok()
        .and_then(rememberable_endpoint)
}

fn clipped_device_name(name: &str) -> String {
    if name.len() <= MAX_ORIGIN_NAME {
        return name.to_owned();
    }
    let mut end = 0;
    for (idx, ch) in name.char_indices() {
        let next = idx + ch.len_utf8();
        if next > MAX_ORIGIN_NAME {
            break;
        }
        end = next;
    }
    name[..end].to_owned()
}

fn endpoint_priority(addr: &SocketAddr) -> u8 {
    match addr {
        SocketAddr::V4(v4) if v4.ip().is_private() => 0,
        SocketAddr::V4(v4) if is_shared_range_v4(*v4.ip()) => 1,
        SocketAddr::V4(_) => 2,
        SocketAddr::V6(_) => 3,
    }
}

/// Derives a `<host>.local:<port>` fallback for a known desktop device name so
/// we can reconnect via the OS mDNS resolver even if its in-process mDNS
/// advertisement went silent. Every resolved IP is still strictly filtered by
/// `rememberable_endpoint`.
fn local_hostname_candidate(name: &str, port: u16) -> Option<String> {
    if is_phone_name(name) || port == 0 {
        return None;
    }
    let trimmed = name.trim();
    let label = trimmed
        .strip_suffix(".local")
        .or_else(|| trimmed.strip_suffix(".LOCAL"))
        .unwrap_or(trimmed);
    if label.is_empty()
        || label.len() > 63
        || label.starts_with('-')
        || label.ends_with('-')
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(format!("{label}.local:{port}"))
}

fn is_vpn_endpoint(text: &str) -> bool {
    matches!(
        text.parse::<SocketAddr>(),
        Ok(SocketAddr::V4(v4)) if is_shared_range_v4(*v4.ip())
    )
}

/// Keeps up to `limit` unique rememberable endpoints in their existing order,
/// reserving slots for mesh-VPN (`100.64.0.0/10`) endpoints so LAN or virtual
/// adapters never crowd out Tailscale addresses.
fn select_endpoints(addresses: &[String], limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut valid = Vec::new();
    for entry in addresses.iter().take(MAX_INCOMING_ADDRESSES) {
        if let Some(clean) = parse_rememberable_endpoint(entry)
            && seen.insert(clean.clone())
        {
            valid.push(clean);
        }
    }
    if valid.len() <= limit {
        return valid;
    }
    let non_vpn_count = valid.iter().filter(|addr| !is_vpn_endpoint(addr)).count();
    let vpn_count = valid.len() - non_vpn_count;
    let vpn_quota = vpn_count.min(limit.saturating_sub(non_vpn_count).max(limit / 2));
    let non_vpn_quota = limit.saturating_sub(vpn_quota);
    let mut vpn_taken = 0;
    let mut non_vpn_taken = 0;
    let mut chosen = Vec::with_capacity(limit);
    for addr in valid {
        if is_vpn_endpoint(&addr) {
            if vpn_taken < vpn_quota {
                vpn_taken += 1;
                chosen.push(addr);
            }
        } else if non_vpn_taken < non_vpn_quota {
            non_vpn_taken += 1;
            chosen.push(addr);
        }
    }
    chosen
}

/// Skips well-known virtual bridge/VM interfaces when advertising our own LAN
/// addresses (e.g. Docker `172.17.0.1` or Hyper-V vEthernet), while never
/// filtering Tailscale/mesh-VPN (`100.64.0.0/10`) interfaces such as `utun`.
fn is_virtual_interface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "docker",
        "br-",
        "veth",
        "virbr",
        "vmnet",
        "vboxnet",
        "vethernet",
        "wsl",
        "hyper-v",
        "bridge",
        "awdl",
        "llw",
        "anpi",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix) || lower.contains("vethernet"))
}

/// Selects this device's own dialable IPv4 LAN and mesh-VPN (`100.64.0.0/10`)
/// endpoints for the IPv4 listener on `port`.
fn select_own_endpoints(ips: impl IntoIterator<Item = IpAddr>, port: u16) -> Vec<String> {
    if port == 0 {
        return Vec::new();
    }
    let mut endpoints: Vec<SocketAddr> = ips
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) if v4.is_private() || is_shared_range_v4(v4) => {
                Some(SocketAddr::from((v4, port)))
            }
            _ => None,
        })
        .collect();
    endpoints.sort_by(|a, b| {
        endpoint_priority(a)
            .cmp(&endpoint_priority(b))
            .then_with(|| a.to_string().cmp(&b.to_string()))
    });
    endpoints.dedup();
    let raw: Vec<String> = endpoints.into_iter().map(|addr| addr.to_string()).collect();
    select_endpoints(&raw, MAX_PEER_ADDRESSES)
}

/// Orders remembered numeric endpoints so the first (most recently verified)
/// address stays first, and remaining LAN and mesh-VPN (`100.64/10`) addresses
/// are interleaved so Tailscale is never stuck behind multiple dead LAN IPs.
fn order_dial_endpoints(endpoints: Vec<SocketAddr>) -> Vec<SocketAddr> {
    if endpoints.len() <= 1 {
        return endpoints;
    }
    let mut iter = endpoints.into_iter();
    let first = iter.next().unwrap();
    let mut rest: Vec<SocketAddr> = iter.collect();
    rest.sort_by_key(endpoint_priority);
    let mut vpn = VecDeque::new();
    let mut other = VecDeque::new();
    for addr in rest {
        if matches!(addr, SocketAddr::V4(v4) if is_shared_range_v4(*v4.ip())) {
            vpn.push_back(addr);
        } else {
            other.push_back(addr);
        }
    }
    let mut ordered = Vec::with_capacity(1 + vpn.len() + other.len());
    ordered.push(first);
    // Start alternating with the opposite class from `first` so a dead LAN
    // address falls over to Tailscale immediately on the second attempt.
    let mut next_vpn = !matches!(first, SocketAddr::V4(v4) if is_shared_range_v4(*v4.ip()));
    while !vpn.is_empty() || !other.is_empty() {
        let pick = if next_vpn {
            vpn.pop_front().or_else(|| other.pop_front())
        } else {
            other.pop_front().or_else(|| vpn.pop_front())
        };
        if let Some(addr) = pick {
            ordered.push(addr);
        }
        next_vpn = !next_vpn;
    }
    ordered
}

fn push_address(addresses: &mut Vec<String>, address: String, prefer_front: bool) -> bool {
    let before = addresses.clone();
    if prefer_front {
        addresses.retain(|known| known != &address);
        addresses.insert(0, address);
    } else if !addresses.contains(&address) {
        addresses.push(address);
    }
    *addresses = select_endpoints(addresses, MAX_PEER_ADDRESSES);
    *addresses != before
}

#[derive(Default)]
struct State {
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    /// The clipboard contents we last sent or applied, so applying a clip
    /// doesn't look like a new copy to the watcher.
    clipboard_version: Option<(u64, Hash)>,
    /// Answers `Latest` requests.
    last_clip: Option<Arc<Message>>,
    peers: HashMap<u64, Peer>,
    live_sockets: HashMap<u64, (IpAddr, TcpStream)>,
    /// Devices connected to by dialing them, by device ID.
    dialed: HashSet<String>,
    last_activity: Option<Activity>,
    next_connection: u64,
}

impl State {
    /// Returns false if this clip was already handled.
    fn mark_seen(&mut self, id: &str) -> bool {
        if !self.seen.insert(id.to_owned()) {
            return false;
        }
        self.seen_order.push_back(id.to_owned());
        if self.seen_order.len() > SEEN_LIMIT
            && let Some(oldest) = self.seen_order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        true
    }

    fn broadcast(&self, message: &Arc<Message>, except: Option<u64>) -> bool {
        let mut queued = true;
        for (connection, peer) in &self.peers {
            if Some(*connection) != except {
                queued &= peer.enqueue(message.clone());
            }
        }
        queued
    }
}

struct Peer {
    device: String,
    name: String,
    sender: SyncSender<Queued>,
    binary: bool,
    pending: Arc<AtomicUsize>,
    /// The devices this peer last said it knows about.
    reported: Vec<Presence>,
}

struct Queued {
    message: Arc<Message>,
    pending: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for Queued {
    fn drop(&mut self) {
        self.pending.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl Peer {
    fn enqueue(&self, message: Arc<Message>) -> bool {
        let bytes = match message.as_ref() {
            Message::Image { png, .. }
                if !self.binary && png.len() > crate::protocol::LEGACY_IMAGE =>
            {
                return false;
            }
            Message::Image { png, .. } => png.len(),
            Message::Clip { text, .. } => text.len(),
            _ => 0,
        };
        let pending = self.pending.clone();
        if pending
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used + bytes <= 128 * 1024 * 1024).then_some(used + bytes)
            })
            .is_err()
        {
            return false;
        }
        self.sender
            .try_send(Queued {
                message,
                pending,
                bytes,
            })
            .is_ok()
    }
}

/// The last clip sent or received, for the tray menu.
#[derive(Clone, Debug)]
pub struct Activity {
    pub description: String,
    pub at: Instant,
}

/// A snapshot for the tray menu and window.
pub struct Status {
    /// Names of connected devices, without duplicates.
    pub connected: Vec<String>,
    pub paused: bool,
    pub last_activity: Option<Activity>,
    /// Every device that has connected, newest first.
    pub devices: Vec<DeviceStatus>,
}

pub struct DeviceStatus {
    pub id: String,
    pub name: String,
    /// Connected here, or to a device connected here.
    pub connected: bool,
    /// When connected only through another device, that device's name.
    pub via: Option<String>,
    /// Seconds since the Unix epoch when it was last connected.
    pub last_seen: u64,
}

/// A device that has connected before, kept so the window can list devices
/// that are away, like an iPhone between opens.
#[derive(Clone, Serialize, Deserialize)]
struct Known {
    name: String,
    last_seen: u64,
    /// Highest raw `last_seen` reported by peers, so forgetting suppresses
    /// replays even if a peer's clock is ahead of ours while display and
    /// outgoing presence stay capped to `now`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reported_last_seen: Option<u64>,
    /// Local or VPN `ip:port` endpoints where this device was reached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    addresses: Vec<String>,
}

#[derive(Default)]
struct Devices {
    known: BTreeMap<String, Known>,
    /// Devices the user removed locally, mapped to the Unix second when they
    /// were forgotten. Offline peer reports no newer than this are ignored so
    /// removed devices aren't gossiped back; connecting directly or being
    /// reported connected / seen later clears the entry.
    forgotten: BTreeMap<String, u64>,
    /// Where to save `known` (with sibling `forgotten.json`). Unset in tests and plain `run`.
    path: Option<PathBuf>,
}

fn forgotten_path(path: &Path) -> PathBuf {
    path.with_file_name("forgotten.json")
}

fn trim_forgotten(forgotten: &mut BTreeMap<String, u64>) {
    while forgotten.len() > MAX_FORGOTTEN {
        let Some(oldest) = forgotten
            .iter()
            .min_by_key(|(_, at)| **at)
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        forgotten.remove(&oldest);
    }
}

impl Devices {
    fn saw(&mut self, device: &str, name: &str) {
        self.saw_with_address(device, name, None, false);
    }

    fn saw_with_address(
        &mut self,
        device: &str,
        name: &str,
        address: Option<String>,
        prefer_front: bool,
    ) -> bool {
        self.saw_with_addresses(device, name, address.map(|a| (a, prefer_front)), &[])
    }

    fn saw_with_addresses(
        &mut self,
        device: &str,
        name: &str,
        observed: Option<(String, bool)>,
        advertised: &[String],
    ) -> bool {
        if !crate::config::is_valid_device_id(device) {
            return false;
        }
        let name = clipped_device_name(name);
        let cleared = self.forgotten.remove(device).is_some();
        let existing = self
            .known
            .get(device)
            .map(|known| known.addresses.clone())
            .unwrap_or_default();
        let mut combined = Vec::new();
        let mut fallback_observed = None;
        if let Some((addr, prefer_front)) = observed
            && let Some(clean) = parse_rememberable_endpoint(&addr)
        {
            if prefer_front {
                combined.push(clean);
            } else {
                fallback_observed = Some(clean);
            }
        }
        // Fresh self-advertised endpoints take priority over stale cached ones
        // while keeping a verified observed socket address at the front.
        combined.extend(select_endpoints(advertised, MAX_PEER_ADDRESSES));
        combined.extend(existing.iter().cloned());
        if let Some(clean) = fallback_observed {
            combined.push(clean);
        }
        let addresses = select_endpoints(&combined, MAX_PEER_ADDRESSES);
        let addr_changed = addresses != existing;
        let is_new = !self.known.contains_key(device);
        self.known.insert(
            device.to_owned(),
            Known {
                name,
                last_seen: unix_now(),
                reported_last_seen: None,
                addresses,
            },
        );
        self.save();
        if cleared {
            self.save_forgotten();
        }
        is_new || addr_changed || cleared
    }

    fn add_addresses(&mut self, device: &str, advertised: &[String]) -> bool {
        let Some(known) = self.known.get_mut(device) else {
            return false;
        };
        let mut combined = select_endpoints(advertised, MAX_PEER_ADDRESSES);
        combined.extend(known.addresses.iter().cloned());
        let updated = select_endpoints(&combined, MAX_PEER_ADDRESSES);
        if updated == known.addresses {
            return false;
        }
        known.addresses = updated;
        self.save();
        true
    }

    fn forget(&mut self, device: &str) {
        let previous = self.known.remove(device).map_or(0, |known| {
            known.last_seen.max(known.reported_last_seen.unwrap_or(0))
        });
        // Direct connections and `connected: true` reports clear this
        // tombstone unconditionally, so storing the highest raw reported
        // timestamp prevents replays under any forward clock skew without
        // ever blocking a device that genuinely reconnects.
        let at = unix_now().max(previous);
        self.forgotten.insert(device.to_owned(), at);
        trim_forgotten(&mut self.forgotten);
        self.save();
        self.save_forgotten();
    }

    /// Learns about devices from a peer's report. Doesn't overwrite what
    /// this device saw itself with older news, caps stored timestamps to `now`,
    /// and ignores stale offline reports for devices the user forgot.
    /// Returns true if a device or dialable address was added.
    fn merge(&mut self, reports: &[Presence], own: &str) -> bool {
        let now = unix_now();
        let mut changed = false;
        let mut forgotten_changed = false;
        let mut targets_changed = false;
        for report in reports
            .iter()
            .filter(|report| {
                report.device != own && crate::config::is_valid_device_id(&report.device)
            })
            .take(MAX_PRESENCE_DEVICES)
        {
            if let Some(&forgotten_at) = self.forgotten.get(&report.device) {
                if !report.connected && report.last_seen <= forgotten_at {
                    continue;
                }
                self.forgotten.remove(&report.device);
                forgotten_changed = true;
            }
            let report_name = clipped_device_name(&report.name);
            let clamped = if report.connected {
                now
            } else {
                report.last_seen.min(now)
            };
            let known = self.known.entry(report.device.clone()).or_insert_with(|| {
                changed = true;
                targets_changed = true;
                Known {
                    name: report_name.clone(),
                    last_seen: 0,
                    reported_last_seen: None,
                    addresses: Vec::new(),
                }
            });
            if clamped > known.last_seen {
                known.last_seen = clamped;
                if known.name != report_name {
                    known.name = report_name;
                    targets_changed = true;
                }
                changed = true;
            }
            if !report.connected && report.last_seen > known.reported_last_seen.unwrap_or(0) {
                known.reported_last_seen = Some(report.last_seen);
                changed = true;
            }
            for address in select_endpoints(&report.addresses, MAX_PRESENCE_ADDRESSES) {
                if push_address(&mut known.addresses, address, false) {
                    changed = true;
                    targets_changed = true;
                }
            }
        }
        if changed {
            self.save();
        }
        if forgotten_changed {
            self.save_forgotten();
        }
        targets_changed
    }

    fn save(&self) {
        if let Some(path) = &self.path {
            let result = serde_json::to_vec_pretty(&self.known)
                .map_err(anyhow::Error::from)
                .and_then(|json| crate::config::write_private_atomic(path, &json));
            if let Err(error) = result {
                eprintln!("couldn't save the device list: {error:#}");
            }
        }
    }

    fn save_forgotten(&self) {
        if let Some(path) = &self.path {
            let path = forgotten_path(path);
            let result = if self.forgotten.is_empty() {
                match std::fs::remove_file(&path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(anyhow::Error::from(error)),
                }
            } else {
                serde_json::to_vec_pretty(&self.forgotten)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| crate::config::write_private_atomic(&path, &json))
            };
            if let Err(error) = result {
                eprintln!("couldn't save forgotten devices: {error:#}");
            }
        }
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

pub struct Hub {
    key: GroupKey,
    device: String,
    name: String,
    clipboard: Arc<dyn Clipboard>,
    applying: Mutex<()>,
    state: Mutex<State>,
    paused: AtomicBool,
    listen_port: AtomicU16,
    last_own_addresses: Mutex<Vec<String>>,
    devices: Mutex<Devices>,
    peers_wakeup: (Mutex<u64>, Condvar),
    pub history: Mutex<History>,
    pending: Arc<Mutex<HashMap<IpAddr, usize>>>,
    max_pending: usize,
}

/// A place among the incoming connections still handshaking, given back
/// when dropped.
struct PendingSlot {
    pending: Arc<Mutex<HashMap<IpAddr, usize>>>,
    address: IpAddr,
}

impl PendingSlot {
    fn acquire(
        pending: &Arc<Mutex<HashMap<IpAddr, usize>>>,
        address: IpAddr,
        max: usize,
    ) -> Option<Self> {
        let address = address.to_canonical();
        let mut counts = pending.lock().unwrap();
        let held = counts.get(&address).copied().unwrap_or(0);
        if held >= MAX_PENDING_PER_ADDRESS || counts.values().sum::<usize>() >= max {
            return None;
        }
        counts.insert(address, held + 1);
        Some(Self {
            pending: pending.clone(),
            address,
        })
    }
}

impl Drop for PendingSlot {
    fn drop(&mut self) {
        let mut counts = self.pending.lock().unwrap();
        if let Some(held) = counts.get_mut(&self.address) {
            *held -= 1;
            if *held == 0 {
                counts.remove(&self.address);
            }
        }
    }
}

/// Gives every read and write the time left until `deadline`, so a peer
/// that trickles bytes can't stretch the handshake past it.
struct Deadline<'a> {
    stream: &'a mut TcpStream,
    deadline: Instant,
}

impl Deadline<'_> {
    fn remaining(&self) -> std::io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "handshake took too long",
            ));
        }
        Ok(left)
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.remaining()?;
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let left = self.remaining()?;
        self.stream.set_write_timeout(Some(left))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

impl Hub {
    pub fn new(
        key: GroupKey,
        device: String,
        name: String,
        clipboard: Arc<dyn Clipboard>,
    ) -> Arc<Self> {
        Arc::new(Self {
            key,
            device,
            name,
            clipboard,
            applying: Mutex::new(()),
            state: Mutex::new(State::default()),
            paused: AtomicBool::new(false),
            listen_port: AtomicU16::new(0),
            last_own_addresses: Mutex::new(Vec::new()),
            devices: Mutex::new(Devices::default()),
            peers_wakeup: (Mutex::new(0), Condvar::new()),
            history: Mutex::new(History::default()),
            pending: Arc::default(),
            max_pending: MAX_PENDING_HANDSHAKES,
        })
    }

    /// While paused, copies here aren't sent and clips from others aren't applied.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        eprintln!("{}", if paused { "paused" } else { "resumed" });
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn listen_port(&self) -> u16 {
        self.listen_port.load(Ordering::Relaxed)
    }

    fn notify_peers_changed(&self) {
        let (lock, condvar) = &self.peers_wakeup;
        let mut generation = lock.lock().unwrap();
        *generation = generation.wrapping_add(1);
        condvar.notify_all();
    }

    /// Loads and keeps saving the list of devices seen, at `path`.
    pub fn remember_devices(&self, path: PathBuf) {
        let mut known: BTreeMap<String, Known> = std::fs::read(&path)
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default();
        for device in known.values_mut() {
            device
                .addresses
                .retain(|entry| parse_rememberable_endpoint(entry).is_some());
            device.addresses.truncate(MAX_PEER_ADDRESSES);
        }
        let mut forgotten: BTreeMap<String, u64> = std::fs::read(forgotten_path(&path))
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default();
        trim_forgotten(&mut forgotten);
        *self.devices.lock().unwrap() = Devices {
            known,
            forgotten,
            path: Some(path),
        };
        self.notify_peers_changed();
    }

    /// Stops syncing and drops the devices and history it knew, without
    /// saving anything more to disk.
    pub fn leave(&self) {
        self.set_paused(true);
        let _guard = self.applying.lock().unwrap();
        self.state.lock().unwrap().last_clip = None;
        *self.devices.lock().unwrap() = Devices::default();
        *self.history.lock().unwrap() = History::default();
        self.notify_peers_changed();
    }

    /// Loads and keeps saving the clip history in `dir`.
    pub fn keep_history(&self, dir: PathBuf) {
        *self.history.lock().unwrap() = History::open(dir);
    }

    /// Puts a clip from the history back on the clipboard. It isn't sent
    /// again, since the other devices had it already.
    pub fn copy_again(&self, id: &str) -> Result<()> {
        let _guard = self.applying.lock().unwrap();
        let content = self.history.lock().unwrap().content(id)?;
        self.apply(&content)?;
        let version = (self.clipboard.change_token(), content.digest());
        self.state.lock().unwrap().clipboard_version = Some(version);
        Ok(())
    }

    fn apply(&self, content: &Content) -> Result<()> {
        let token = self.clipboard.change_token();
        for delay in [40, 100, 200] {
            match self.clipboard.write(content) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    #[cfg(windows)]
                    if error.is::<crate::clipboard::windows::InvalidImage>() {
                        return Err(error);
                    }
                    thread::sleep(Duration::from_millis(delay));
                    if self.clipboard.change_token() != token {
                        return Err(error);
                    }
                }
            }
        }
        self.clipboard.write(content)
    }

    /// Removes one clip from the history, and drops it from `last_clip` if it
    /// was the latest so peers can't fetch a deleted clip.
    pub fn forget_clip(&self, id: &str) {
        let _guard = self.applying.lock().unwrap();
        self.history.lock().unwrap().remove(id);
        let mut state = self.state.lock().unwrap();
        if state.last_clip.as_deref().and_then(clip_id) == Some(id) {
            state.last_clip = None;
        }
    }

    /// Clears the clip history and drops `last_clip` so peers can't fetch
    /// anything the user cleared.
    pub fn clear_history(&self) {
        let _guard = self.applying.lock().unwrap();
        self.history.lock().unwrap().clear();
        self.state.lock().unwrap().last_clip = None;
    }

    /// Drops a device from the list. It stays hidden from stale peer reports
    /// and reappears if it connects again.
    pub fn forget(&self, device: &str) {
        self.devices.lock().unwrap().forget(device);
        self.notify_peers_changed();
        self.announce(None);
    }

    /// What this device knows, as sent to peers.
    fn presence(&self, state: &State) -> Vec<Presence> {
        let live: HashSet<&str> = state
            .peers
            .values()
            .map(|peer| peer.device.as_str())
            .collect();
        let mut entries: Vec<Presence> = self
            .devices
            .lock()
            .unwrap()
            .known
            .iter()
            .filter(|(id, _)| crate::config::is_valid_device_id(id))
            .map(|(id, known)| Presence {
                device: id.clone(),
                name: clipped_device_name(&known.name),
                connected: live.contains(id.as_str()),
                last_seen: known.last_seen,
                addresses: select_endpoints(&known.addresses, MAX_PRESENCE_ADDRESSES),
            })
            .collect();
        entries.sort_by_key(|entry| std::cmp::Reverse((entry.connected, entry.last_seen)));
        entries.truncate(MAX_PRESENCE_DEVICES);
        entries
    }

    /// Returns this device's own dialable local and VPN `ip:port` endpoints.
    fn own_addresses(&self) -> Vec<String> {
        let port = self.listen_port.load(Ordering::Relaxed);
        let ips = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter(|iface| match iface.ip() {
                IpAddr::V4(v4) if is_shared_range_v4(v4) => true,
                _ => !is_virtual_interface_name(&iface.name),
            })
            .map(|iface| iface.ip());
        select_own_endpoints(ips, port)
    }

    /// Drops sockets bound to disappeared local interfaces, broadcasts updated
    /// own IPv4 endpoints when they actually changed, and wakes backed-off
    /// dialers without churning on unrelated IPv6 address rotations.
    pub fn local_addresses_changed(&self) {
        let current_ips: HashSet<IpAddr> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .map(|iface| iface.ip())
            .collect();
        let mut dropped_dead = false;
        {
            let state = self.state.lock().unwrap();
            for (local_ip, socket) in state.live_sockets.values() {
                if !local_ip.is_loopback() && !current_ips.contains(local_ip) {
                    let _ = socket.shutdown(Shutdown::Both);
                    dropped_dead = true;
                }
            }
        }
        let addresses = self.own_addresses();
        let own_changed = {
            let mut last = self.last_own_addresses.lock().unwrap();
            if *last == addresses {
                false
            } else {
                *last = addresses.clone();
                true
            }
        };
        if own_changed && !addresses.is_empty() {
            let state = self.state.lock().unwrap();
            state.broadcast(&Arc::new(Message::Endpoints { addresses }), None);
        }
        if own_changed || dropped_dead {
            self.notify_peers_changed();
        }
    }

    /// Tells peers what changed, after a connection starts or ends.
    fn announce(&self, except: Option<u64>) {
        let state = self.state.lock().unwrap();
        let message = Message::Devices {
            devices: self.presence(&state),
        };
        state.broadcast(&Arc::new(message), except);
    }

    fn reported(&self, connection: u64, devices: Vec<Presence>) {
        let targets_changed = {
            let mut state = self.state.lock().unwrap();
            let changed = self.devices.lock().unwrap().merge(&devices, &self.device);
            if let Some(peer) = state.peers.get_mut(&connection) {
                peer.reported = devices;
            }
            changed
        };
        if targets_changed {
            self.notify_peers_changed();
        }
    }

    pub fn status(&self) -> Status {
        let state = self.state.lock().unwrap();
        let mut connected: Vec<String> =
            state.peers.values().map(|peer| peer.name.clone()).collect();
        connected.sort();
        connected.dedup();
        let live: HashSet<&str> = state
            .peers
            .values()
            .map(|peer| peer.device.as_str())
            .collect();
        let mut devices: Vec<DeviceStatus> = self
            .devices
            .lock()
            .unwrap()
            .known
            .iter()
            .map(|(id, known)| {
                let direct = live.contains(id.as_str());
                // Only direct reports count, so a device that left can't be
                // kept online by peers repeating each other.
                let via = (!direct)
                    .then(|| {
                        state.peers.values().find(|peer| {
                            peer.reported
                                .iter()
                                .any(|report| report.device == *id && report.connected)
                        })
                    })
                    .flatten()
                    .map(|peer| peer.name.clone());
                DeviceStatus {
                    id: id.clone(),
                    name: known.name.clone(),
                    connected: direct || via.is_some(),
                    via,
                    last_seen: known.last_seen,
                }
            })
            .collect();
        devices.sort_by_key(|device| std::cmp::Reverse((device.connected, device.last_seen)));
        Status {
            connected,
            paused: self.paused.load(Ordering::Relaxed),
            last_activity: state.last_activity.clone(),
            devices,
        }
    }

    pub fn peer_count(&self) -> usize {
        self.state.lock().unwrap().peers.len()
    }

    pub fn is_connected(&self, device: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .peers
            .values()
            .any(|peer| peer.device == device)
    }

    /// Only changes after startup are sent. Syncing on launch or connect would
    /// overwrite clipboards on other devices with stale content.
    pub fn watch_clipboard(self: &Arc<Self>) {
        let hub = self.clone();
        let mut token = hub.clipboard.change_token();
        thread::spawn(move || {
            loop {
                hub.clipboard.wait_for_change(POLL_INTERVAL);
                let _guard = hub.applying.lock().unwrap();
                let current = hub.clipboard.change_token();
                if current == token {
                    continue;
                }
                token = current;
                if hub
                    .state
                    .lock()
                    .unwrap()
                    .clipboard_version
                    .is_some_and(|(version, _)| version == current)
                {
                    continue;
                }
                if hub.paused.load(Ordering::Relaxed) {
                    continue;
                }
                for delay in [0, 40, 100, 200] {
                    if delay != 0 {
                        thread::sleep(Duration::from_millis(delay));
                    }
                    if hub.clipboard.change_token() != current {
                        break;
                    }
                    match hub.clipboard.read() {
                        Ok(Some(content)) => {
                            if hub.clipboard.change_token() == current {
                                hub.local_change(current, content);
                            }
                            break;
                        }
                        Ok(None) => break,
                        Err(error) if delay == 200 => {
                            hub.problem(format!("Clipboard read failed: {error}"))
                        }
                        Err(_) => continue,
                    }
                }
            }
        });
    }

    fn problem(&self, description: String) {
        let _ = writeln!(std::io::stderr(), "{description}");
        self.state.lock().unwrap().last_activity = Some(Activity {
            description,
            at: Instant::now(),
        });
    }

    fn local_change(&self, token: u64, content: Content) {
        if self.paused.load(Ordering::Relaxed) {
            return;
        }
        if matches!(&content, Content::Text(text) if text.is_empty()) {
            // Some apps clear the clipboard this way. It's not a problem to report.
            return;
        }
        if invalid_size(&content) {
            self.problem("Copy is empty or exceeds the size limit".into());
            return;
        }
        let digest = content.digest();
        let mut state = self.state.lock().unwrap();
        if state.clipboard_version == Some((token, digest)) {
            return;
        }
        if state
            .clipboard_version
            .is_some_and(|(_, previous)| previous == digest)
        {
            // The same content put there again: Universal Clipboard passing
            // back what another device received, an app that writes twice, or
            // copying it again. A new clip would show up twice everywhere.
            state.clipboard_version = Some((token, digest));
            // Offered again under its own ID, so only a device that missed it
            // takes it. Images can be too large to resend for that, and with
            // delayed ownership every clip received here looks like this.
            if matches!(&content, Content::Text(_))
                && !self.clipboard.delayed_ownership()
                && let Some(last) = state.last_clip.clone()
                && holds(&last, &content)
            {
                state.broadcast(&last, None);
            }
            return;
        }
        state.clipboard_version = Some((token, digest));
        if matches!(&content, Content::Text(text) if is_invite_link(text)) {
            return;
        }
        let id = hex::encode(rand::random::<[u8; 16]>());
        state.mark_seen(&id);
        let origin = Origin {
            device: self.device.clone(),
            name: self.name.clone(),
        };
        drop(state);
        let kind = content.kind();
        let summary = content.describe();
        self.history
            .lock()
            .unwrap()
            .add(Direction::Sent, None, &id, &content);
        let message = Arc::new(to_message(id, content, Some(origin)));
        let mut state = self.state.lock().unwrap();
        let peers = state.peers.len();
        let description = if peers == 0 {
            format!("Copied {kind} locally")
        } else if state.broadcast(&message, None) {
            format!("Queued {kind}")
        } else {
            format!("Could not send {kind} to every device")
        };
        state.last_clip = Some(message);
        state.last_activity = Some(Activity {
            description,
            at: Instant::now(),
        });
        drop(state);
        if peers > 0 {
            // Best effort, outside the lock: stderr must never stall or panic syncing.
            let _ = writeln!(
                std::io::stderr(),
                "sending {summary} to {peers} connection(s)"
            );
        }
    }

    fn remote_clip(
        &self,
        connection: u64,
        id: String,
        content: Content,
        from: Option<Origin>,
    ) -> bool {
        if !is_valid_clip_id(&id) || invalid_size(&content) {
            return false;
        }
        let _guard = self.applying.lock().unwrap();
        if self.paused.load(Ordering::Relaxed) {
            return false;
        }
        let digest = content.digest();
        let state = self.state.lock().unwrap();
        if state.seen.contains(&id) {
            return true;
        }
        let version = state.clipboard_version;
        // Versions before 0.4.2 don't say who copied it, so the best guess is
        // the device that sent it here.
        // Content that's already here and was the latest clip keeps its
        // credit: it's the phone sending back what reached it through
        // Universal Clipboard, not a new copy.
        let echoed = state
            .last_clip
            .as_deref()
            .filter(|last| version.is_some_and(|(_, hash)| hash == digest) && holds(last, &content))
            .and_then(origin_of);
        let origin = echoed.or_else(|| claimed_origin(from)).or_else(|| {
            state.peers.get(&connection).map(|peer| Origin {
                device: peer.device.clone(),
                name: peer.name.clone(),
            })
        });
        let from = origin
            .as_ref()
            .map(|origin| origin.name.clone())
            .unwrap_or_default();
        drop(state);
        let mut token = self.clipboard.change_token();
        let same = version == Some((token, digest));
        let kind = content.kind();
        let summary = content.describe();
        if !same {
            if let Err(error) = self.apply(&content) {
                self.problem(format!("Clipboard write failed: {error}"));
                return false;
            }
            token = self.clipboard.change_token();
            let _ = writeln!(std::io::stderr(), "received {summary} from {from}");
            self.history.lock().unwrap().add(
                Direction::Received,
                Some(from.clone()),
                &id,
                &content,
            );
        }
        let mut state = self.state.lock().unwrap();
        state.mark_seen(&id);
        state.clipboard_version = Some((token, digest));
        let message = Arc::new(to_message(id, content, origin));
        let forwarded = state.broadcast(&message, Some(connection));
        state.last_clip = Some(message);
        if !same {
            let description = if forwarded {
                format!("Received {kind} from {from}")
            } else {
                format!("Received {kind}; forwarding incomplete")
            };
            state.last_activity = Some(Activity {
                description,
                at: Instant::now(),
            });
        }
        true
    }

    pub fn serve(self: &Arc<Self>, listener: TcpListener) {
        if let Ok(address) = listener.local_addr() {
            self.listen_port.store(address.port(), Ordering::Relaxed);
        }
        let hub = self.clone();
        thread::spawn(move || {
            let last_rejected = Arc::new(Mutex::new(None::<Instant>));
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    // Such as too many open files. Retrying right away would spin.
                    thread::sleep(Duration::from_millis(100));
                    continue;
                };
                // Dropping the stream closes it.
                let Some(slot) = stream.peer_addr().ok().and_then(|peer| {
                    PendingSlot::acquire(&hub.pending, peer.ip(), hub.max_pending)
                }) else {
                    continue;
                };
                let hub = hub.clone();
                let last_rejected = last_rejected.clone();
                thread::spawn(move || {
                    let peer = stream.peer_addr();
                    let mut established = false;
                    if let Err(error) = hub.run_connection(
                        stream,
                        Role::Responder,
                        Some(slot),
                        None,
                        &mut established,
                    ) && (established || log_due(&mut last_rejected.lock().unwrap()))
                    {
                        eprintln!("connection from {peer:?} ended: {error:#}");
                    }
                });
            }
        });
    }

    /// Keeps a connection to `targets` up, retrying until the list is emptied.
    /// Targets are `host:port`, looked up on each attempt.
    pub fn dial(self: &Arc<Self>, targets: Arc<Mutex<Vec<String>>>) {
        self.dial_with_options(None, targets, false);
    }

    /// Like `dial`, for a known peer device ID: pauses while already connected
    /// to that device instead of opening redundant connections.
    pub fn dial_device(self: &Arc<Self>, device: String, targets: Arc<Mutex<Vec<String>>>) {
        self.dial_with_options(Some(device), targets, false);
    }

    /// Reconnects to known desktop devices from `devices.json` using saved
    /// local/VPN addresses and `.local` hostname fallback, so peers find each
    /// other even when mDNS service advertisements are missed or silent.
    pub fn dial_remembered(self: &Arc<Self>) {
        let hub = self.clone();
        thread::spawn(move || {
            let mut active: HashMap<String, Arc<Mutex<Vec<String>>>> = HashMap::new();
            // Count still-retiring workers (blocked in DNS, connect, or a live
            // session) against the cap until their dialer thread exits.
            let mut workers: Vec<Weak<Mutex<Vec<String>>>> = Vec::new();
            let mut seen_generation = 0u64;
            loop {
                let desired = hub.remembered_targets();
                active.retain(|device, shared| {
                    if let Some(targets) = desired.get(device) {
                        *shared.lock().unwrap() = targets.clone();
                        true
                    } else {
                        shared.lock().unwrap().clear();
                        false
                    }
                });
                workers.retain(|worker| worker.strong_count() > 0);
                for (device, targets) in desired {
                    if active.contains_key(&device) || workers.len() >= MAX_REMEMBERED_DIALERS {
                        continue;
                    }
                    let shared = Arc::new(Mutex::new(targets));
                    workers.push(Arc::downgrade(&shared));
                    active.insert(device.clone(), shared.clone());
                    hub.dial_with_options(Some(device), shared, true);
                }

                let (lock, condvar) = &hub.peers_wakeup;
                let guard = lock.lock().unwrap();
                if *guard != seen_generation {
                    seen_generation = *guard;
                    continue;
                }
                let (guard, _) = condvar
                    .wait_timeout(guard, REMEMBERED_SYNC_INTERVAL)
                    .unwrap();
                seen_generation = *guard;
            }
        });
    }

    fn remembered_targets(&self) -> HashMap<String, Vec<String>> {
        let now = unix_now();
        let devices = self.devices.lock().unwrap();
        let mut entries: Vec<(&String, &Known)> = devices
            .known
            .iter()
            .filter(|(id, known)| {
                id.as_str() != self.device
                    && !is_phone_name(&known.name)
                    && (known.last_seen == 0
                        || now.saturating_sub(known.last_seen) <= MAX_REMEMBERED_AGE_SECS)
            })
            .collect();
        entries.sort_by_key(|(_, known)| std::cmp::Reverse(known.last_seen));
        let mut desired = HashMap::new();
        for (id, known) in entries.into_iter().take(MAX_REMEMBERED_DIALERS) {
            let mut targets: Vec<String> = known
                .addresses
                .iter()
                .filter_map(|entry| parse_rememberable_endpoint(entry))
                .collect();
            let preferred_port = targets
                .first()
                .and_then(|addr| addr.parse::<SocketAddr>().ok())
                .map(|addr| addr.port())
                .unwrap_or(crate::config::DEFAULT_PORT);
            if let Some(hostname) = local_hostname_candidate(&known.name, preferred_port)
                && !targets.contains(&hostname)
            {
                targets.push(hostname);
            }
            if !targets.is_empty() {
                desired.insert(id.clone(), targets);
            }
        }
        desired
    }

    fn dial_with_options(
        self: &Arc<Self>,
        device: Option<String>,
        targets: Arc<Mutex<Vec<String>>>,
        local_only: bool,
    ) {
        let hub = self.clone();
        let timeout = if local_only {
            REMEMBERED_CONNECT_TIMEOUT
        } else {
            CONNECT_TIMEOUT
        };
        let max_retry = if local_only {
            REMEMBERED_MAX_RETRY
        } else {
            MAX_RETRY
        };
        thread::spawn(move || {
            let mut delay = Duration::from_millis(250);
            let mut failures = Failures::default();
            let mut seen_generation = *hub.peers_wakeup.0.lock().unwrap();
            loop {
                let addresses = targets.lock().unwrap().clone();
                if addresses.is_empty() {
                    return;
                }
                if device.as_deref().is_some_and(|id| hub.is_connected(id)) {
                    delay = Duration::from_millis(250);
                    thread::sleep(CONNECTED_RECHECK_INTERVAL);
                    continue;
                }

                // Try numeric endpoints before resolving hostnames (e.g. `.local`),
                // so a slow mDNS/DNS lookup never delays a working saved IP.
                let mut numeric = Vec::new();
                let mut hostnames = Vec::new();
                for target in &addresses {
                    match target.parse::<SocketAddr>() {
                        Ok(addr) => {
                            if !local_only || rememberable_endpoint(addr).is_some() {
                                numeric.push(addr);
                            }
                        }
                        Err(_) => hostnames.push(target.clone()),
                    }
                }
                if local_only {
                    numeric = order_dial_endpoints(numeric);
                }
                let sweep_generation = *hub.peers_wakeup.0.lock().unwrap();
                let mut attempted = Vec::new();
                let mut connected_expected = false;
                let try_endpoint = |address: SocketAddr,
                                    attempted: &mut Vec<SocketAddr>,
                                    failures: &mut Failures|
                 -> Option<bool> {
                    if attempted.contains(&address) {
                        return Some(false);
                    }
                    attempted.push(address);
                    if targets.lock().unwrap().is_empty() {
                        return None;
                    }
                    if device.as_deref().is_some_and(|id| hub.is_connected(id)) {
                        return Some(true);
                    }
                    let key = address.to_string();
                    let stream = match TcpStream::connect_timeout(&address, timeout) {
                        Ok(stream) => {
                            failures.cleared(&key);
                            stream
                        }
                        Err(error) => {
                            failures.failed(&key, "can't reach", &error);
                            return Some(false);
                        }
                    };
                    let mut established = false;
                    if let Err(error) = hub.run_connection(
                        stream,
                        Role::Initiator,
                        None,
                        device.as_deref(),
                        &mut established,
                    ) {
                        eprintln!("connection to {address} ended: {error:#}");
                    }
                    Some(established)
                };

                for address in numeric {
                    if *hub.peers_wakeup.0.lock().unwrap() != sweep_generation {
                        break;
                    }
                    match try_endpoint(address, &mut attempted, &mut failures) {
                        None => return,
                        Some(true) => {
                            connected_expected = true;
                            break;
                        }
                        Some(false) => {}
                    }
                }

                if !connected_expected {
                    'hosts: for host in hostnames {
                        if targets.lock().unwrap().is_empty() {
                            return;
                        }
                        if device.as_deref().is_some_and(|id| hub.is_connected(id)) {
                            connected_expected = true;
                            break;
                        }
                        let mut resolved: Vec<SocketAddr> = match host.to_socket_addrs() {
                            Ok(found) => {
                                failures.cleared(&host);
                                found
                                    .filter(|addr| !local_only || rememberable_endpoint(*addr).is_some())
                                    .collect()
                            }
                            Err(error) => {
                                failures.failed(&host, "couldn't look up", &error);
                                continue;
                            }
                        };
                        if local_only {
                            resolved.sort_by_key(endpoint_priority);
                        }
                        for address in resolved {
                            match try_endpoint(address, &mut attempted, &mut failures) {
                                None => return,
                                Some(true) => {
                                    connected_expected = true;
                                    break 'hosts;
                                }
                                Some(false) => {}
                            }
                        }
                    }
                }

                if connected_expected {
                    delay = Duration::from_millis(250);
                }
                let (lock, condvar) = &hub.peers_wakeup;
                let guard = lock.lock().unwrap();
                let guard = if *guard != seen_generation {
                    guard
                } else {
                    condvar.wait_timeout(guard, delay).unwrap().0
                };
                if *guard != seen_generation {
                    seen_generation = *guard;
                    delay = Duration::from_millis(250);
                } else {
                    delay = (delay * 2).min(max_retry);
                }
            }
        });
    }

    /// Runs one connection until it ends. `slot`, held by incoming
    /// connections, is given back once the peer's hello authenticates.
    /// `established` is set once it's connected to another device in the group.
    fn run_connection(
        &self,
        mut stream: TcpStream,
        role: Role,
        slot: Option<PendingSlot>,
        expected_device: Option<&str>,
        established: &mut bool,
    ) -> Result<()> {
        stream.set_nodelay(true)?;
        let peer_addr = stream.peer_addr().ok();
        let mut timed = Deadline {
            stream: &mut stream,
            deadline: Instant::now() + HANDSHAKE_TIMEOUT,
        };
        let (mut sealer, mut opener) = handshake(&mut timed, &self.key, role)?;
        let devices = self.presence(&self.state.lock().unwrap());
        let own_port = self.listen_port.load(Ordering::Relaxed);
        let own_addresses = self.own_addresses();
        sealer.send(
            &mut timed,
            &Message::Hello {
                binary: true,
                device: self.device.clone(),
                name: self.name.clone(),
                port: (own_port > 0).then_some(own_port),
                addresses: own_addresses,
                devices,
            },
        )?;
        // Nothing is shared until the peer proves it holds the group key.
        // Until then, its frame is kept small.
        let Message::Hello {
            binary,
            device,
            name,
            port: peer_port,
            addresses: peer_addresses,
            devices: reported,
        } = opener.recv_limited(&mut timed, MAX_HELLO_FRAME)?
        else {
            bail!("peer skipped its hello");
        };
        drop(slot);
        if device == self.device || !crate::config::is_valid_device_id(&device) {
            return Ok(());
        }
        let name = clipped_device_name(&name);
        // A DHCP-reassigned address may now belong to a different device in
        // the group. Reject it for this device-specific dialer so it continues
        // to the remaining candidate addresses for `expected_device`.
        if expected_device.is_some_and(|want| want != device) {
            return Ok(());
        }
        stream.set_write_timeout(Some(READ_TIMEOUT))?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        // Clone before registering in `state.peers` so a clone error can never
        // leave a permanently connected phantom peer behind.
        let writer_stream = stream.try_clone()?;
        let live_socket = stream
            .local_addr()
            .ok()
            .and_then(|addr| stream.try_clone().ok().map(|sock| (addr.ip(), sock)));

        let (sender, receiver) = mpsc::sync_channel(64);
        let connection = {
            let mut state = self.state.lock().unwrap();
            // A device found under several names at once, or at a saved
            // address too, has a dialer for each. The first one through wins.
            // Connections it opened to us don't count: with both sides
            // giving way to the other's, neither would stay.
            if expected_device.is_some() && !state.dialed.insert(device.clone()) {
                *established = true;
                return Ok(());
            }
            let connection = state.next_connection;
            state.next_connection += 1;
            state.peers.insert(
                connection,
                Peer {
                    device: device.clone(),
                    name: name.clone(),
                    sender,
                    binary,
                    pending: Arc::default(),
                    reported: Vec::new(),
                },
            );
            if let Some(entry) = live_socket {
                state.live_sockets.insert(connection, entry);
            }
            connection
        };
        *established = true;
        eprintln!("connected to {name}");
        let (remembered_addr, prefer_front) = match role {
            Role::Initiator => (peer_addr.and_then(rememberable_endpoint), true),
            Role::Responder => match peer_port {
                Some(port) if port > 0 => (
                    peer_addr
                        .map(|addr| SocketAddr::new(addr.ip(), port))
                        .and_then(rememberable_endpoint),
                    true,
                ),
                None if !is_phone_name(&name) => (
                    peer_addr
                        .map(|addr| SocketAddr::new(addr.ip(), crate::config::DEFAULT_PORT))
                        .and_then(rememberable_endpoint),
                    false,
                ),
                _ => (None, false),
            },
        };
        let peer_addresses = select_endpoints(&peer_addresses, MAX_PEER_ADDRESSES);
        if self.devices.lock().unwrap().saw_with_addresses(
            &device,
            &name,
            remembered_addr.map(|addr| (addr, prefer_front)),
            &peer_addresses,
        ) {
            self.notify_peers_changed();
        }
        self.reported(connection, reported);
        // Includes the new peer: its hello was built before it was added
        // here, so a change in between would otherwise never reach it.
        self.announce(None);

        let writer = thread::spawn(move || write_loop(writer_stream, sealer, receiver, binary));
        let result = match self.read_loop(&mut stream, &mut opener, connection, binary) {
            // The peer hung up between frames, which is how phones finish.
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof) =>
            {
                Ok(())
            }
            other => other,
        };

        {
            let mut state = self.state.lock().unwrap();
            state.peers.remove(&connection);
            state.live_sockets.remove(&connection);
            if expected_device.is_some() {
                state.dialed.remove(&device);
            }
        }
        self.devices.lock().unwrap().saw(&device, &name);
        self.announce(None);
        let _ = stream.shutdown(Shutdown::Both);
        let _ = writer.join();
        eprintln!("disconnected from {name}");
        result
    }

    fn read_loop(
        &self,
        stream: &mut TcpStream,
        opener: &mut Opener,
        connection: u64,
        binary: bool,
    ) -> Result<()> {
        loop {
            let message = opener.recv(stream)?;
            let success = matches!(message, Message::Ack { .. });
            let (id, content, from) = match message {
                Message::Clip { id, text, from } => (id, Content::Text(text), from),
                Message::Image { id, png, from }
                    if (1..=crate::protocol::LEGACY_IMAGE).contains(&png.len()) =>
                {
                    (id, Content::Image(png), from)
                }
                Message::Blob { id, size, from } if binary => {
                    (id, Content::Image(opener.receive_blob(stream, size)?), from)
                }
                Message::Latest => {
                    self.send_latest(connection);
                    continue;
                }
                Message::Devices { devices } => {
                    self.reported(connection, devices);
                    continue;
                }
                Message::Endpoints { addresses } => {
                    let advertised = select_endpoints(&addresses, MAX_PEER_ADDRESSES);
                    if advertised.is_empty() {
                        continue;
                    }
                    let peer_device = self
                        .state
                        .lock()
                        .unwrap()
                        .peers
                        .get(&connection)
                        .map(|peer| peer.device.clone());
                    if let Some(peer_device) = peer_device
                        && self
                            .devices
                            .lock()
                            .unwrap()
                            .add_addresses(&peer_device, &advertised)
                    {
                        self.notify_peers_changed();
                        self.announce(Some(connection));
                    }
                    continue;
                }
                Message::Ping | Message::Unknown | Message::Empty => continue,
                Message::Ack { ref id } | Message::Failed { ref id } => {
                    let mut state = self.state.lock().unwrap();
                    if matches!(state.last_clip.as_deref(), Some(Message::Clip { id: last, .. } | Message::Image { id: last, .. }) if last == id)
                    {
                        let name = &state.peers[&connection].name;
                        let description = if success {
                            format!("Delivered to {name}")
                        } else {
                            format!("Could not deliver to {name}")
                        };
                        state.last_activity = Some(Activity {
                            description,
                            at: Instant::now(),
                        });
                    }
                    continue;
                }
                _ => bail!("unexpected message"),
            };
            let applied = self.remote_clip(connection, id.clone(), content, from);
            if binary {
                let reply = if applied {
                    Message::Ack { id }
                } else {
                    Message::Failed { id }
                };
                if !self.state.lock().unwrap().peers[&connection].enqueue(Arc::new(reply)) {
                    bail!("delivery response queue full");
                }
            }
        }
    }

    fn send_latest(&self, connection: u64) {
        if self.is_paused() {
            return;
        }
        let state = self.state.lock().unwrap();
        if let Some(peer) = state.peers.get(&connection) {
            match &state.last_clip {
                Some(clip) => {
                    peer.enqueue(clip.clone());
                }
                None if peer.binary => {
                    peer.enqueue(Arc::new(Message::Empty));
                }
                None => {}
            }
        }
    }
}

/// Why each address a dialer tries last failed, so the log says when one
/// starts failing or fails differently, not every few seconds while a
/// device sleeps.
#[derive(Default)]
struct Failures(HashMap<String, String>);

impl Failures {
    fn failed(&mut self, target: &str, what: &str, error: &std::io::Error) {
        if let Some(line) = self.note(target, what, error) {
            eprintln!("{line}");
        }
    }

    /// The line to log, if this failure is news.
    fn note(&mut self, target: &str, what: &str, error: &std::io::Error) -> Option<String> {
        let reason = format!("{what}: {error}");
        if self.0.get(target) == Some(&reason) {
            return None;
        }
        self.0.insert(target.to_owned(), reason);
        let mut line = format!("{what} {target}: {error}");
        // How macOS reports an app it keeps off the local network, though an
        // ordinary routing problem looks the same.
        if cfg!(target_os = "macos") && error.raw_os_error() == Some(65) {
            line.push_str(
                " (if this keeps happening, check System Settings › Privacy & Security › Local Network)",
            );
        }
        Some(line)
    }

    fn cleared(&mut self, target: &str) {
        self.0.remove(target);
    }
}

/// Whether to log now, at most once per `REJECTED_LOG_INTERVAL`.
fn log_due(last: &mut Option<Instant>) -> bool {
    let due = last.is_none_or(|at| at.elapsed() >= REJECTED_LOG_INTERVAL);
    if due {
        *last = Some(Instant::now());
    }
    due
}

fn write_loop(
    mut stream: TcpStream,
    mut sealer: Sealer,
    messages: mpsc::Receiver<Queued>,
    binary: bool,
) {
    loop {
        let result = match messages.recv_timeout(PING_INTERVAL) {
            Ok(queued) => sealer.send_clip(&mut stream, &queued.message, binary),
            Err(RecvTimeoutError::Timeout) => sealer.send(&mut stream, &Message::Ping),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if result.is_err() {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct BusyClipboard(AtomicUsize);

    impl Clipboard for BusyClipboard {
        fn change_token(&self) -> u64 {
            0
        }
        fn read(&self) -> Result<Option<Content>> {
            Ok(None)
        }
        fn write(&self, _: &Content) -> Result<()> {
            if self.0.fetch_add(1, Ordering::Relaxed) < 5 {
                bail!("locked");
            }
            Ok(())
        }
    }
    use crate::clipboard::MemoryClipboard;

    fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Reads the server's 37-byte nonce, or returns None if it hung up first.
    fn server_nonce(stream: &mut TcpStream) -> Option<[u8; 37]> {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut nonce = [0u8; 37];
        match stream.read_exact(&mut nonce) {
            Ok(()) => Some(nonce),
            Err(error) => {
                assert_ne!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");
                assert_ne!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
                None
            }
        }
    }

    #[test]
    fn dial_failures_are_logged_once_until_they_change() {
        let mut failures = Failures::default();
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(failures.note("a:1", "can't reach", &refused).is_some());
        assert!(failures.note("a:1", "can't reach", &refused).is_none());
        assert!(failures.note("b:1", "can't reach", &refused).is_some());
        assert!(failures.note("a:1", "can't reach", &timeout).is_some());
        failures.cleared("a:1");
        assert!(failures.note("a:1", "can't reach", &timeout).is_some());
    }

    #[test]
    fn rejected_connections_are_logged_at_most_once_per_interval() {
        let mut last = None;
        assert!(log_due(&mut last));
        assert!(!log_due(&mut last));
        last = Instant::now().checked_sub(REJECTED_LOG_INTERVAL);
        assert!(log_due(&mut last));
    }

    #[test]
    fn empty_text_is_neither_sent_nor_applied() {
        let clipboard = Arc::new(crate::clipboard::MemoryClipboard::default());
        let hub = Hub::new([0; 32], "local".into(), "test".into(), clipboard.clone());
        hub.local_change(1, Content::Text("keep".into()));
        clipboard.copy("keep");
        let latest = hub.state.lock().unwrap().last_clip.clone();
        hub.local_change(2, Content::Text(String::new()));
        assert!(!hub.remote_clip(0, "ab".into(), Content::Text(String::new()), None));
        assert_eq!(latest, hub.state.lock().unwrap().last_clip);
        assert_eq!(clipboard.current().as_deref(), Some("keep"));
    }

    #[test]
    fn empty_images_never_replace_latest() {
        let clipboard = Arc::new(crate::clipboard::MemoryClipboard::default());
        let hub = Hub::new([0; 32], "local".into(), "test".into(), clipboard);
        hub.local_change(1, Content::Text("keep".into()));
        let latest = hub.state.lock().unwrap().last_clip.clone();
        hub.local_change(2, Content::Image(vec![]));
        assert!(!hub.remote_clip(0, "ab".into(), Content::Image(vec![]), None));
        assert_eq!(latest, hub.state.lock().unwrap().last_clip);
    }

    #[test]
    fn slow_peer_releases_byte_budget_on_drop_and_queue_rejection() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let peer = Peer {
            device: "test".into(),
            name: "test".into(),
            sender,
            binary: true,
            pending: Arc::default(),
            reported: vec![],
        };
        let image = Arc::new(Message::Image {
            from: None,
            id: "test".into(),
            png: vec![1; 1024],
        });
        assert!(peer.enqueue(image.clone()));
        assert!(!peer.enqueue(image.clone()));
        assert_eq!(peer.pending.load(Ordering::Relaxed), 1024);
        drop(receiver.recv().unwrap());
        assert_eq!(peer.pending.load(Ordering::Relaxed), 0);
        peer.pending.store(128 * 1024 * 1024, Ordering::Relaxed);
        assert!(!peer.enqueue(image));
        assert!(peer.enqueue(Arc::new(Message::Empty)));
    }

    #[test]
    fn the_same_content_again_is_offered_as_the_same_clip() {
        let (hub, received) = hub_with_peer();
        let copy = |token, text: &str| hub.local_change(token, Content::Text(text.into()));
        let next = || match received.try_recv().ok()?.message.as_ref() {
            Message::Clip { id, text, .. } => Some((id.clone(), text.clone())),
            other => panic!("unexpected {other:?}"),
        };
        copy(100, "same");
        let first = next().unwrap();
        copy(101, "same");
        assert_eq!(next().unwrap(), first);

        // Something else in between makes it a new copy.
        copy(102, "other");
        next().unwrap();
        copy(103, "same");
        assert_ne!(next().unwrap().0, first.0);
    }

    #[test]
    fn a_received_clip_written_again_keeps_its_id_and_credit() {
        let (hub, received) = hub_with_peer();
        let from = Origin {
            device: "pc".into(),
            name: "PC".into(),
        };
        assert!(hub.remote_clip(9, "ab".into(), Content::Text("hi".into()), Some(from)));
        while received.try_recv().is_ok() {}
        // As when Universal Clipboard passes it back from a phone.
        hub.local_change(1000, Content::Text("hi".into()));
        let queued = received.try_recv().unwrap();
        let Message::Clip { id, from, .. } = queued.message.as_ref() else {
            panic!("expected the clip");
        };
        assert_eq!(id, "ab");
        assert_eq!(from.as_ref().unwrap().device, "pc");
        // Images aren't resent just for that.
        hub.local_change(1001, Content::Image(vec![1]));
        assert!(received.try_recv().is_ok());
        hub.local_change(1002, Content::Image(vec![1]));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn failed_write_does_not_consume_clip_id_or_publish_content() {
        let clipboard = Arc::new(BusyClipboard::default());
        let hub = Hub::new([0; 32], "local".into(), "test".into(), clipboard.clone());
        let deliver = || hub.remote_clip(0, "ab".into(), Content::Text("retry".into()), None);
        assert!(!deliver());
        assert!(hub.state.lock().unwrap().last_clip.is_none());
        assert!(deliver());
        assert!(deliver());
        assert_eq!(clipboard.0.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn pending_handshakes_are_capped() {
        let key = [4; 32];
        let mut hub = Hub::new(
            key,
            "a".into(),
            "A".into(),
            Arc::new(MemoryClipboard::default()),
        );
        Arc::get_mut(&mut hub).unwrap().max_pending = 2;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        hub.serve(listener);
        let pending = || hub.pending.lock().unwrap().values().sum::<usize>();

        let mut first = TcpStream::connect(address).unwrap();
        let mut second = TcpStream::connect(address).unwrap();
        assert!(server_nonce(&mut first).is_some());
        assert!(server_nonce(&mut second).is_some());
        wait_until("two pending", || pending() == 2);

        let mut extra = TcpStream::connect(address).unwrap();
        assert!(
            server_nonce(&mut extra).is_none(),
            "extra connection was served"
        );
        assert_eq!(pending(), 2);

        // A stalled connection that leaves frees its place.
        drop(first);
        wait_until("one pending", || pending() == 1);

        // A peer whose hello authenticates stops counting while it stays.
        let mut peer = TcpStream::connect(address).unwrap();
        let (mut sealer, mut opener) = handshake(&mut peer, &key, Role::Initiator).unwrap();
        sealer
            .send(
                &mut peer,
                &Message::Hello {
                    binary: false,
                    device: "b".into(),
                    name: "B".into(),
                    port: None,
                    addresses: Vec::new(),
                    devices: Vec::new(),
                },
            )
            .unwrap();
        assert!(matches!(
            opener.recv(&mut peer).unwrap(),
            Message::Hello { .. }
        ));
        wait_until("hello to release its place", || pending() == 1);
        wait_until("peer connected", || {
            hub.state.lock().unwrap().peers.len() == 1
        });

        let mut third = TcpStream::connect(address).unwrap();
        assert!(server_nonce(&mut third).is_some());
        wait_until("two pending again", || pending() == 2);
        drop(second);
        drop(third);
        wait_until("none pending", || pending() == 0);
        drop(peer);
    }

    #[test]
    fn several_dialers_for_one_device_leave_one_connection() {
        let hub = |device: &str| {
            Hub::new(
                [4; 32],
                device.into(),
                device.into(),
                Arc::new(MemoryClipboard::default()),
            )
        };
        let (dialing, target) = (hub("a"), hub("b"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        target.serve(listener);
        let targets: Vec<_> = (0..8)
            .map(|_| Arc::new(Mutex::new(vec![address.clone()])))
            .collect();
        for shared in &targets {
            dialing.dial_device("b".into(), shared.clone());
        }
        let connections = |hub: &Hub| hub.state.lock().unwrap().peers.len();
        wait_until("connected", || connections(&dialing) == 1);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(connections(&dialing), 1);
        wait_until("extras to close", || connections(&target) == 1);

        // Once it drops, it's connected to again.
        let current = |hub: &Hub| hub.state.lock().unwrap().peers.keys().copied().max();
        let first = current(&dialing);
        for (_, socket) in dialing.state.lock().unwrap().live_sockets.values() {
            socket.shutdown(Shutdown::Both).unwrap();
        }
        wait_until("reconnected", || {
            connections(&dialing) == 1 && current(&dialing) > first
        });
        for shared in &targets {
            shared.lock().unwrap().clear();
        }
    }

    #[test]
    fn one_address_cannot_hold_every_pending_place() {
        let pending = Arc::default();
        let stalling: IpAddr = "192.168.1.66".parse().unwrap();
        let mapped: IpAddr = "::ffff:192.168.1.66".parse().unwrap();
        let phone: IpAddr = "192.168.1.20".parse().unwrap();
        let acquire = |address| PendingSlot::acquire(&pending, address, MAX_PENDING_HANDSHAKES);

        let mut held: Vec<_> = (0..MAX_PENDING_PER_ADDRESS)
            .map(|_| acquire(stalling).unwrap())
            .collect();
        assert!(acquire(stalling).is_none());
        assert!(acquire(mapped).is_none());
        drop(acquire(phone).expect("another device was kept out"));

        held.pop();
        held.push(acquire(stalling).expect("a freed place wasn't given back"));
        drop(held);
        assert!(pending.lock().unwrap().is_empty());
    }

    #[test]
    fn handshake_has_an_overall_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let mut timed = Deadline {
            stream: &mut server,
            deadline: Instant::now() + Duration::from_millis(300),
        };
        // The peer sends a byte every 100ms, under any per-read timeout.
        let dripper = thread::spawn(move || {
            let mut client = client;
            for _ in 0..20 {
                if client.write_all(b"x").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let started = Instant::now();
        let mut buffer = [0u8; 37];
        let error = timed.read_exact(&mut buffer).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(server);
        dripper.join().unwrap();
    }

    #[test]
    fn invalid_remote_ids_are_dropped_before_sync() {
        let clipboard = Arc::new(MemoryClipboard::default());
        let hub = Hub::new([0; 32], "a".into(), "A".into(), clipboard.clone());
        let (sender, forwarded) = mpsc::sync_channel(64);
        hub.state.lock().unwrap().peers.insert(
            2,
            Peer {
                device: "b".into(),
                name: "B".into(),
                sender,
                pending: Arc::default(),
                binary: false,
                reported: Vec::new(),
            },
        );

        for id in ["../a", "/a", "", "ABC", "ａ", &"a".repeat(65)] {
            hub.remote_clip(1, id.into(), Content::Text("text".into()), None);
            hub.remote_clip(1, id.into(), Content::Image(vec![1]), None);
        }
        assert_eq!(clipboard.writes(), 0);
        assert!(
            forwarded
                .try_recv()
                .map(|queued| (*queued.message).clone())
                .is_err()
        );
        assert!(hub.state.lock().unwrap().last_clip.is_none());
        assert!(hub.state.lock().unwrap().seen.is_empty());
        assert_eq!(hub.history.lock().unwrap().version, 0);

        for id in ["0", &"f".repeat(64)] {
            hub.remote_clip(1, id.into(), Content::Text(id.into()), None);
            assert_eq!(clipboard.current().as_deref(), Some(id));
            assert!(
                matches!(forwarded.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id: got, .. }) if got == id)
            );
        }
    }

    fn hub_with_peer() -> (Arc<Hub>, mpsc::Receiver<Queued>) {
        let clipboard = Arc::new(MemoryClipboard::default());
        let hub = Hub::new([0; 32], "a".into(), "A".into(), clipboard);
        let (sender, received) = mpsc::sync_channel(64);
        hub.state.lock().unwrap().peers.insert(
            2,
            Peer {
                device: "b".into(),
                name: "B".into(),
                sender,
                pending: Arc::default(),
                binary: false,
                reported: Vec::new(),
            },
        );
        (hub, received)
    }

    fn sent_origin(message: Result<Message, mpsc::TryRecvError>) -> Option<Origin> {
        match message {
            Ok(Message::Clip { from, .. } | Message::Image { from, .. }) => from,
            other => panic!("expected a clip, got {other:?}"),
        }
    }

    #[test]
    fn clips_keep_who_copied_them() {
        let (hub, peer) = hub_with_peer();
        let home = Origin {
            device: "home".into(),
            name: "Home Mac".into(),
        };
        // Forwarded by B, copied on Home Mac: Home Mac gets the credit, here
        // and when a phone asks for the latest clip.
        hub.remote_clip(
            2,
            "a1".into(),
            Content::Text("x".into()),
            Some(home.clone()),
        );
        hub.send_latest(2);
        assert_eq!(
            sent_origin(peer.try_recv().map(|queued| (*queued.message).clone())),
            Some(home)
        );
        let history = hub.history.lock().unwrap().to_json().to_string();
        assert!(history.contains("Home Mac"), "{history}");

        // An older version doesn't say, so it's B, which sent it here.
        hub.remote_clip(2, "a2".into(), Content::Text("y".into()), None);
        hub.send_latest(2);
        let b = sent_origin(peer.try_recv().map(|queued| (*queued.message).clone())).unwrap();
        assert_eq!((b.device.as_str(), b.name.as_str()), ("b", "B"));

        // A malformed origin is ignored the same way.
        let bad = Origin {
            device: "no spaces".into(),
            name: "X".into(),
        };
        hub.remote_clip(2, "a3".into(), Content::Text("z".into()), Some(bad));
        hub.send_latest(2);
        assert_eq!(
            sent_origin(peer.try_recv().map(|queued| (*queued.message).clone()))
                .unwrap()
                .device,
            "b"
        );

        // A local copy names this computer.
        hub.clipboard.write(&Content::Text("mine".into())).unwrap();
        hub.local_change(
            hub.clipboard.change_token(),
            hub.clipboard.read().unwrap().unwrap(),
        );
        let mine = sent_origin(peer.try_recv().map(|queued| (*queued.message).clone())).unwrap();
        assert_eq!((mine.device.as_str(), mine.name.as_str()), ("a", "A"));

        // The phone sends it back with a new ID, as after Universal
        // Clipboard carried it there. This computer still gets the credit.
        let phone = Origin {
            device: "phone".into(),
            name: "iPhone".into(),
        };
        hub.remote_clip(2, "a4".into(), Content::Text("mine".into()), Some(phone));
        hub.send_latest(2);
        let echo = sent_origin(peer.try_recv().map(|queued| (*queued.message).clone())).unwrap();
        assert_eq!(echo.device, "a");
    }

    #[test]
    fn latest_is_not_answered_while_paused() {
        let (hub, peer) = hub_with_peer();
        hub.remote_clip(1, "a1".into(), Content::Text("secret".into()), None);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id, .. }) if id == "a1")
        );

        hub.send_latest(2);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id, .. }) if id == "a1")
        );

        hub.set_paused(true);
        hub.send_latest(2);
        assert!(
            peer.try_recv()
                .map(|queued| (*queued.message).clone())
                .is_err()
        );

        hub.set_paused(false);
        hub.send_latest(2);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id, .. }) if id == "a1")
        );
    }

    #[test]
    fn deleting_or_clearing_history_drops_last_clip() {
        let (hub, peer) = hub_with_peer();
        hub.remote_clip(1, "a1".into(), Content::Text("first".into()), None);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id, .. }) if id == "a1")
        );
        hub.remote_clip(1, "a2".into(), Content::Text("second".into()), None);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id, .. }) if id == "a2")
        );

        // Deleting an older clip leaves the latest intact.
        hub.forget_clip("a1");
        assert!(hub.history.lock().unwrap().content("a1").is_err());
        hub.send_latest(2);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id, .. }) if id == "a2")
        );

        // Deleting the latest clip drops last_clip too.
        hub.forget_clip("a2");
        assert!(hub.history.lock().unwrap().content("a2").is_err());
        assert!(hub.state.lock().unwrap().last_clip.is_none());
        hub.send_latest(2);
        assert!(
            peer.try_recv()
                .map(|queued| (*queued.message).clone())
                .is_err()
        );

        // Same for an image clip.
        hub.remote_clip(1, "a3".into(), Content::Image(vec![1, 2, 3]), None);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Image { id, .. }) if id == "a3")
        );
        hub.forget_clip("a3");
        assert!(hub.history.lock().unwrap().content("a3").is_err());
        assert!(hub.state.lock().unwrap().last_clip.is_none());
        hub.send_latest(2);
        assert!(
            peer.try_recv()
                .map(|queued| (*queued.message).clone())
                .is_err()
        );

        // Clearing history drops last_clip.
        hub.remote_clip(1, "a4".into(), Content::Text("cleared".into()), None);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id, .. }) if id == "a4")
        );
        hub.clear_history();
        assert!(hub.history.lock().unwrap().content("a4").is_err());
        assert!(hub.state.lock().unwrap().last_clip.is_none());
        hub.send_latest(2);
        assert!(
            peer.try_recv()
                .map(|queued| (*queued.message).clone())
                .is_err()
        );

        // Leaving the group also drops last_clip.
        hub.remote_clip(1, "a5".into(), Content::Text("left".into()), None);
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { id, .. }) if id == "a5")
        );
        hub.leave();
        assert!(hub.is_paused());
        assert!(hub.state.lock().unwrap().last_clip.is_none());
        hub.set_paused(false);
        hub.send_latest(2);
        assert!(
            peer.try_recv()
                .map(|queued| (*queued.message).clone())
                .is_err()
        );
    }

    #[test]
    fn copied_invite_links_are_not_sent_or_recorded() {
        let clipboard = Arc::new(MemoryClipboard::default());
        let hub = Hub::new([0; 32], "a".into(), "A".into(), clipboard.clone());
        let (sender, peer) = mpsc::sync_channel(64);
        hub.state.lock().unwrap().peers.insert(
            2,
            Peer {
                device: "b".into(),
                name: "B".into(),
                sender,
                pending: Arc::default(),
                binary: false,
                reported: Vec::new(),
            },
        );

        for link in ["carryover://join?code=abc", "  COPYBLIP://join?code=abc\n"] {
            clipboard.copy(link);
            hub.local_change(
                hub.clipboard.change_token(),
                hub.clipboard.read().unwrap().unwrap(),
            );
        }
        assert!(
            peer.try_recv()
                .map(|queued| (*queued.message).clone())
                .is_err()
        );
        assert_eq!(hub.history.lock().unwrap().version, 0);
        assert!(hub.state.lock().unwrap().last_clip.is_none());
        assert!(hub.state.lock().unwrap().clipboard_version.is_some());

        // Ordinary text still syncs.
        clipboard.copy("hello");
        hub.local_change(
            hub.clipboard.change_token(),
            hub.clipboard.read().unwrap().unwrap(),
        );
        assert!(
            matches!(peer.try_recv().map(|queued| (*queued.message).clone()), Ok(Message::Clip { text, .. }) if text == "hello")
        );
    }

    #[test]
    fn forgotten_devices_ignore_stale_gossip_until_they_sync_again() {
        let dir = std::env::temp_dir().join(format!(
            "copyblip-forgotten-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let devices_file = dir.join("devices.json");
        let clipboard = Arc::new(MemoryClipboard::default());
        let hub = Hub::new([0; 32], "self".into(), "Mac".into(), clipboard.clone());
        hub.remember_devices(devices_file.clone());

        let now = unix_now();
        let stale_report = Presence {
            device: "old-linux".into(),
            name: "cole-linux".into(),
            connected: false,
            // Two hours ahead of our clock to exercise large forward skew:
            // display last_seen is capped to now, and forgetting still suppresses
            // replays of the exact same stale report.
            last_seen: now + 7200,
            addresses: Vec::new(),
        };
        hub.reported(1, vec![stale_report.clone()]);
        let status = hub.status();
        assert_eq!(status.devices.len(), 1);
        assert!(status.devices[0].last_seen <= unix_now());

        // Removing it suppresses stale gossip, even across restarts.
        hub.forget("old-linux");
        assert!(hub.status().devices.is_empty());
        hub.reported(1, vec![stale_report.clone()]);
        assert!(hub.status().devices.is_empty());

        let reloaded = Hub::new([0; 32], "self".into(), "Mac".into(), clipboard);
        reloaded.remember_devices(devices_file.clone());
        reloaded.reported(1, vec![stale_report]);
        assert!(reloaded.status().devices.is_empty());

        // Coming online through a peer brings it back and clears the tombstone.
        reloaded.reported(
            1,
            vec![Presence {
                device: "old-linux".into(),
                name: "cole-linux".into(),
                connected: true,
                last_seen: now,
                addresses: Vec::new(),
            }],
        );
        assert_eq!(reloaded.status().devices.len(), 1);
        assert!(!forgotten_path(&devices_file).exists());

        // Forgetting again, then seeing a newer offline timestamp, also brings it back.
        reloaded.forget("old-linux");
        reloaded.reported(
            1,
            vec![Presence {
                device: "old-linux".into(),
                name: "cole-linux".into(),
                connected: false,
                last_seen: unix_now() + 120,
                addresses: Vec::new(),
            }],
        );
        assert_eq!(reloaded.status().devices.len(), 1);

        // Direct connection always clears a tombstone regardless of timestamp.
        reloaded.forget("old-linux");
        reloaded
            .devices
            .lock()
            .unwrap()
            .saw("old-linux", "cole-linux");
        assert_eq!(reloaded.status().devices.len(), 1);
        assert!(reloaded.devices.lock().unwrap().forgotten.is_empty());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forgotten_list_is_bounded() {
        let mut devices = Devices::default();
        for i in 0..(MAX_FORGOTTEN + 20) {
            devices.forgotten.insert(format!("d-{i}"), i as u64);
        }
        trim_forgotten(&mut devices.forgotten);
        assert_eq!(devices.forgotten.len(), MAX_FORGOTTEN);
        assert!(!devices.forgotten.contains_key("d-0"));
        assert!(
            devices
                .forgotten
                .contains_key(&format!("d-{}", MAX_FORGOTTEN + 19))
        );
    }

    struct DelayedClipboard {
        state: Mutex<(u64, Option<Content>)>,
    }

    impl DelayedClipboard {
        fn new() -> Self {
            Self {
                state: Mutex::new((0, None)),
            }
        }

        fn settle_ownership(&self, content: Content) -> u64 {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            state.1 = Some(content);
            state.0
        }
    }

    impl Clipboard for DelayedClipboard {
        fn delayed_ownership(&self) -> bool {
            true
        }

        fn change_token(&self) -> u64 {
            self.state.lock().unwrap().0
        }

        fn read(&self) -> Result<Option<Content>> {
            Ok(self.state.lock().unwrap().1.clone())
        }

        fn write(&self, _content: &Content) -> Result<()> {
            // Simulates xclip/wl-copy returning before claiming selection ownership:
            // change_token() has not advanced yet.
            Ok(())
        }
    }

    #[test]
    fn delayed_ownership_suppresses_echo_after_remote_apply() {
        let clipboard = Arc::new(DelayedClipboard::new());
        let hub = Hub::new([0; 32], "a".into(), "A".into(), clipboard.clone());
        let (sender, peer) = mpsc::sync_channel(64);
        hub.state.lock().unwrap().peers.insert(
            1,
            Peer {
                device: "b".into(),
                name: "B".into(),
                sender,
                pending: Arc::default(),
                binary: true,
                reported: Vec::new(),
            },
        );

        let text = Content::Text("from peer".into());
        assert!(hub.remote_clip(1, "ab".into(), text.clone(), None));
        assert!(peer.try_recv().is_err());

        // Selection ownership finishes settling after remote_clip returned, advancing the token.
        let token = clipboard.settle_ownership(text.clone());
        hub.local_change(token, text);
        assert!(peer.try_recv().is_err());

        // A genuinely different local copy still syncs.
        let next_text = Content::Text("new local".into());
        let next_token = clipboard.settle_ownership(next_text.clone());
        hub.local_change(next_token, next_text);
        assert!(matches!(
            peer.try_recv().map(|queued| (*queued.message).clone()),
            Ok(Message::Clip { text, .. }) if text == "new local"
        ));
    }

    #[test]
    fn remote_clip_does_not_echo_back_to_sender() {
        let clipboard = Arc::new(MemoryClipboard::default());
        let hub = Hub::new([0; 32], "a".into(), "A".into(), clipboard);
        let (sender1, peer1) = mpsc::sync_channel(64);
        let (sender2, peer2) = mpsc::sync_channel(64);
        {
            let mut state = hub.state.lock().unwrap();
            state.peers.insert(
                1,
                Peer {
                    device: "b".into(),
                    name: "B".into(),
                    sender: sender1,
                    pending: Arc::default(),
                    binary: true,
                    reported: Vec::new(),
                },
            );
            state.peers.insert(
                2,
                Peer {
                    device: "c".into(),
                    name: "C".into(),
                    sender: sender2,
                    pending: Arc::default(),
                    binary: true,
                    reported: Vec::new(),
                },
            );
        }

        assert!(hub.remote_clip(1, "cd".into(), Content::Text("relay".into()), None));
        assert!(peer1.try_recv().is_err());
        assert!(matches!(
            peer2.try_recv().map(|queued| (*queued.message).clone()),
            Ok(Message::Clip { id, text, .. }) if id == "cd" && text == "relay"
        ));
    }

    #[test]
    fn rememberable_endpoints_and_local_hostnames_filter_safely() {
        for accepted in [
            "192.168.50.44:47820",
            "10.0.0.8:47820",
            "100.64.0.5:47820",
            "169.254.1.2:47820",
            "[fd7a:115c:a1e0::5]:47820",
        ] {
            assert_eq!(
                parse_rememberable_endpoint(accepted).as_deref(),
                Some(accepted),
                "should accept {accepted}"
            );
        }
        for rejected in [
            "127.0.0.1:47820",
            "[::1]:47820",
            "8.8.8.8:47820",
            "100.63.255.255:47820",
            "100.128.0.0:47820",
            "192.168.50.44:0",
            "[fe80::1]:47820",
        ] {
            assert_eq!(
                parse_rememberable_endpoint(rejected),
                None,
                "should reject {rejected}"
            );
        }
        assert_eq!(
            local_hostname_candidate("coles-Mac-Mini", 47820).as_deref(),
            Some("coles-Mac-Mini.local:47820")
        );
        assert_eq!(
            local_hostname_candidate("MacBook-Pro.local", 50000).as_deref(),
            Some("MacBook-Pro.local:50000")
        );
        assert_eq!(local_hostname_candidate("coles-Mac-Mini", 0), None);
        assert_eq!(local_hostname_candidate("iPhone", 47820), None);
        assert_eq!(local_hostname_candidate("Cole's iPad", 47820), None);
        assert_eq!(local_hostname_candidate("bad host name", 47820), None);
        assert_eq!(local_hostname_candidate("-leading", 47820), None);
    }

    #[test]
    fn devices_persist_and_merge_only_local_peer_addresses() {
        let dir = std::env::temp_dir().join(format!(
            "copyblip-addresses-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("devices.json");
        let clipboard = Arc::new(MemoryClipboard::default());
        let hub = Hub::new([0; 32], "self".into(), "Linux".into(), clipboard.clone());
        hub.remember_devices(path.clone());

        assert!(hub.devices.lock().unwrap().saw_with_address(
            "mac",
            "coles-Mac-Mini",
            Some("192.168.50.44:47820".into()),
            true,
        ));
        // A later saw() without an address keeps previously verified endpoints.
        hub.devices.lock().unwrap().saw("mac", "coles-Mac-Mini");
        hub.reported(
            1,
            vec![Presence {
                device: "mac".into(),
                name: "coles-Mac-Mini".into(),
                connected: true,
                last_seen: unix_now(),
                addresses: vec![
                    "8.8.8.8:47820".into(),
                    "127.0.0.1:47820".into(),
                    "100.64.0.5:47820".into(),
                ],
            }],
        );

        let reloaded = Hub::new([0; 32], "self".into(), "Linux".into(), clipboard);
        reloaded.remember_devices(path);
        let targets = reloaded.remembered_targets();
        assert_eq!(
            targets.get("mac").unwrap(),
            &vec![
                "192.168.50.44:47820".to_owned(),
                "100.64.0.5:47820".to_owned(),
                "coles-Mac-Mini.local:47820".to_owned(),
            ]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn vpn_endpoints_survive_lan_crowding_and_own_selection() {
        let crowded = vec![
            "192.168.50.10:47820".to_owned(),
            "172.17.0.1:47820".to_owned(),
            "172.18.0.1:47820".to_owned(),
            "172.19.0.1:47820".to_owned(),
            "172.20.0.1:47820".to_owned(),
            "100.64.0.7:47820".to_owned(),
        ];
        assert_eq!(
            select_endpoints(&crowded, MAX_PRESENCE_ADDRESSES),
            vec![
                "192.168.50.10:47820",
                "172.17.0.1:47820",
                "172.18.0.1:47820",
                "100.64.0.7:47820",
            ]
        );

        let own = select_own_endpoints(
            [
                IpAddr::from([127, 0, 0, 1]),
                IpAddr::from([8, 8, 8, 8]),
                IpAddr::from([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1]),
                IpAddr::from([100, 64, 0, 7]),
                IpAddr::from([192, 168, 50, 10]),
            ],
            47820,
        );
        assert_eq!(own, vec!["192.168.50.10:47820", "100.64.0.7:47820"]);
        assert!(select_own_endpoints([IpAddr::from([100, 64, 0, 7])], 0).is_empty());

        let mut list: Vec<String> = (1..=MAX_PEER_ADDRESSES)
            .map(|i| format!("172.17.0.{i}:47820"))
            .collect();
        assert!(push_address(&mut list, "100.64.0.7:47820".into(), false));
        assert_eq!(list.len(), MAX_PEER_ADDRESSES);
        assert!(list.contains(&"100.64.0.7:47820".to_owned()));
        assert!(!push_address(&mut list, "172.17.0.99:47820".into(), false));

        // Fresh direct advertisements must evict stale VPN addresses instead of
        // being dropped behind them.
        let mut devices = Devices::default();
        let stale: Vec<String> = (1..=4)
            .map(|i| format!("192.168.50.{i}:47820"))
            .chain((1..=4).map(|i| format!("100.64.0.{i}:47820")))
            .collect();
        assert!(devices.saw_with_addresses("mac", "MacBook", None, &stale));
        assert!(devices.add_addresses("mac", &["100.100.9.9:47820".into()]));
        let saved = &devices.known["mac"].addresses;
        assert_eq!(saved.len(), MAX_PEER_ADDRESSES);
        assert!(saved.contains(&"100.100.9.9:47820".to_owned()));
        assert!(!saved.contains(&"100.64.0.4:47820".to_owned()));

        // Interleaving keeps the most recent working address first and tries
        // Tailscale right after a dead LAN address instead of after all LAN IPs.
        let ordered = order_dial_endpoints(vec![
            "192.168.50.10:47820".parse().unwrap(),
            "192.168.50.11:47820".parse().unwrap(),
            "192.168.50.12:47820".parse().unwrap(),
            "100.64.0.7:47820".parse().unwrap(),
        ]);
        assert_eq!(
            ordered,
            vec![
                "192.168.50.10:47820".parse::<SocketAddr>().unwrap(),
                "100.64.0.7:47820".parse().unwrap(),
                "192.168.50.11:47820".parse().unwrap(),
                "192.168.50.12:47820".parse().unwrap(),
            ]
        );
        // When Tailscale was the last working address, it stays first.
        let vpn_first = order_dial_endpoints(vec![
            "100.64.0.7:47820".parse().unwrap(),
            "192.168.50.10:47820".parse().unwrap(),
        ]);
        assert_eq!(
            vpn_first[0],
            "100.64.0.7:47820".parse::<SocketAddr>().unwrap()
        );

        assert!(is_virtual_interface_name("docker0"));
        assert!(is_virtual_interface_name("vEthernet (WSL)"));
        assert!(!is_virtual_interface_name("en0"));
        assert!(!is_virtual_interface_name("utun4"));
    }
}
