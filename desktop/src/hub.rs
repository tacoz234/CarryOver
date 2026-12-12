//! Moves clips between the local clipboard and connected peers.
use crate::clipboard::{Clipboard, Content};
use crate::history::{Direction, History};
use crate::protocol::{
    GroupKey, MAX_IMAGE, MAX_TEXT, Message, Opener, Presence, Role, Sealer, handshake,
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(45);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(10);
const SEEN_LIMIT: usize = 512;

type Hash = [u8; 32];

fn invalid_size(content: &Content) -> bool {
    match content {
        Content::Text(text) => text.len() > MAX_TEXT,
        Content::Image(png) => !(1..=MAX_IMAGE).contains(&png.len()),
    }
}

fn to_message(id: String, content: Content) -> Message {
    match content {
        Content::Text(text) => Message::Clip { id, text },
        Content::Image(png) => Message::Image { id, png },
    }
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
}

#[derive(Default)]
struct Devices {
    known: BTreeMap<String, Known>,
    /// Where to save `known`. Unset in tests and plain `run`.
    path: Option<PathBuf>,
}

impl Devices {
    fn saw(&mut self, device: &str, name: &str) {
        self.known.insert(
            device.to_owned(),
            Known {
                name: name.to_owned(),
                last_seen: unix_now(),
            },
        );
        self.save();
    }

    /// Learns about devices from a peer's report. Doesn't overwrite what
    /// this device saw itself with older news.
    fn merge(&mut self, reports: &[Presence], own: &str) {
        let mut changed = false;
        for report in reports.iter().filter(|report| report.device != own) {
            let known = self.known.entry(report.device.clone()).or_insert_with(|| {
                changed = true;
                Known {
                    name: report.name.clone(),
                    last_seen: 0,
                }
            });
            if report.last_seen > known.last_seen {
                known.last_seen = report.last_seen;
                known.name = report.name.clone();
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    fn save(&self) {
        if let Some(path) = &self.path {
            let result = serde_json::to_vec_pretty(&self.known)
                .map_err(anyhow::Error::from)
                .and_then(|json| Ok(std::fs::write(path, json)?));
            if let Err(error) = result {
                eprintln!("couldn't save the device list: {error:#}");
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
    devices: Mutex<Devices>,
    pub history: Mutex<History>,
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
            devices: Mutex::new(Devices::default()),
            history: Mutex::new(History::default()),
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

    /// Loads and keeps saving the list of devices seen, at `path`.
    pub fn remember_devices(&self, path: PathBuf) {
        let known = std::fs::read(&path)
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default();
        *self.devices.lock().unwrap() = Devices {
            known,
            path: Some(path),
        };
    }

    /// Stops syncing and drops the devices and history it knew, without
    /// saving anything more to disk.
    pub fn leave(&self) {
        self.set_paused(true);
        let _guard = self.applying.lock().unwrap();
        self.state.lock().unwrap().last_clip = None;
        *self.devices.lock().unwrap() = Devices::default();
        *self.history.lock().unwrap() = History::default();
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

    /// Drops a device from the list. It reappears if it connects again.
    pub fn forget(&self, device: &str) {
        let mut devices = self.devices.lock().unwrap();
        devices.known.remove(device);
        devices.save();
    }

    /// What this device knows, as sent to peers.
    fn presence(&self, state: &State) -> Vec<Presence> {
        let live: HashSet<&str> = state
            .peers
            .values()
            .map(|peer| peer.device.as_str())
            .collect();
        self.devices
            .lock()
            .unwrap()
            .known
            .iter()
            .map(|(id, known)| Presence {
                device: id.clone(),
                name: known.name.clone(),
                connected: live.contains(id.as_str()),
                last_seen: known.last_seen,
            })
            .collect()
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
        let mut state = self.state.lock().unwrap();
        self.devices.lock().unwrap().merge(&devices, &self.device);
        if let Some(peer) = state.peers.get_mut(&connection) {
            peer.reported = devices;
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
        self.state.lock().unwrap().last_activity = Some(Activity {
            description,
            at: Instant::now(),
        });
    }

    fn local_change(&self, token: u64, content: Content) {
        if self.paused.load(Ordering::Relaxed) {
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
        if self.clipboard.delayed_ownership()
            && state
                .clipboard_version
                .is_some_and(|(_, previous)| previous == digest)
        {
            state.clipboard_version = Some((token, digest));
            return;
        }
        state.clipboard_version = Some((token, digest));
        let id = hex::encode(rand::random::<[u8; 16]>());
        state.mark_seen(&id);
        drop(state);
        let kind = content.kind();
        self.history
            .lock()
            .unwrap()
            .add(Direction::Sent, None, &id, &content);
        let message = Arc::new(to_message(id, content));
        let mut state = self.state.lock().unwrap();
        let description = if state.peers.is_empty() {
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
    }

    fn remote_clip(&self, connection: u64, id: String, content: Content) -> bool {
        if invalid_size(&content)
            || id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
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
        let from = state
            .peers
            .get(&connection)
            .map(|peer| peer.name.clone())
            .unwrap_or_default();
        drop(state);
        let mut token = self.clipboard.change_token();
        let same = version == Some((token, digest));
        let kind = content.kind();
        if !same {
            if let Err(error) = self.apply(&content) {
                self.problem(format!("Clipboard write failed: {error}"));
                return false;
            }
            token = self.clipboard.change_token();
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
        let message = Arc::new(to_message(id, content));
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
        let hub = self.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let hub = hub.clone();
                thread::spawn(move || {
                    let peer = stream.peer_addr();
                    if let Err(error) = hub.run_connection(stream, Role::Responder) {
                        eprintln!("connection from {peer:?} ended: {error:#}");
                    }
                });
            }
        });
    }

    /// Keeps a connection to `targets` up, retrying until the list is emptied.
    /// Targets are `host:port`, looked up on each attempt.
    pub fn dial(self: &Arc<Self>, targets: Arc<Mutex<Vec<String>>>) {
        let hub = self.clone();
        thread::spawn(move || {
            let mut delay = Duration::from_millis(250);
            loop {
                let addresses = targets.lock().unwrap().clone();
                if addresses.is_empty() {
                    return;
                }
                let resolved = addresses
                    .iter()
                    .filter_map(|target| target.to_socket_addrs().ok())
                    .flatten();
                for address in resolved {
                    if let Ok(stream) = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
                        delay = Duration::from_millis(250);
                        if let Err(error) = hub.run_connection(stream, Role::Initiator) {
                            eprintln!("connection to {address} ended: {error:#}");
                        }
                        break;
                    }
                }
                thread::sleep(delay);
                delay = (delay * 2).min(MAX_RETRY);
            }
        });
    }

    /// Runs one connection until it ends.
    fn run_connection(&self, mut stream: TcpStream, role: Role) -> Result<()> {
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(READ_TIMEOUT))?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let (mut sealer, mut opener) = handshake(&mut stream, &self.key, role)?;
        let devices = self.presence(&self.state.lock().unwrap());
        sealer.send(
            &mut stream,
            &Message::Hello {
                binary: true,
                device: self.device.clone(),
                name: self.name.clone(),
                devices,
            },
        )?;
        // Nothing is shared until the peer proves it holds the group key.
        let Message::Hello {
            binary,
            device,
            name,
            devices: reported,
        } = opener.recv(&mut stream)?
        else {
            bail!("peer skipped its hello");
        };
        if device == self.device {
            return Ok(());
        }
        stream.set_read_timeout(Some(READ_TIMEOUT))?;

        let (sender, receiver) = mpsc::sync_channel(64);
        let connection = {
            let mut state = self.state.lock().unwrap();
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
            connection
        };
        eprintln!("connected to {name}");
        self.devices.lock().unwrap().saw(&device, &name);
        self.reported(connection, reported);
        // Includes the new peer: its hello was built before it was added
        // here, so a change in between would otherwise never reach it.
        self.announce(None);

        let writer_stream = stream.try_clone()?;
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

        self.state.lock().unwrap().peers.remove(&connection);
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
            let (id, content) = match message {
                Message::Clip { id, text } => (id, Content::Text(text)),
                Message::Image { id, png }
                    if (1..=crate::protocol::LEGACY_IMAGE).contains(&png.len()) =>
                {
                    (id, Content::Image(png))
                }
                Message::Blob { id, size } if binary => {
                    (id, Content::Image(opener.receive_blob(stream, size)?))
                }
                Message::Latest => {
                    let state = self.state.lock().unwrap();
                    if let Some(peer) = state.peers.get(&connection) {
                        let reply = match &state.last_clip {
                            Some(clip) => clip.clone(),
                            None if binary => Arc::new(Message::Empty),
                            None => continue,
                        };
                        if !peer.enqueue(reply) {
                            bail!("latest clip unavailable for peer");
                        }
                    }
                    continue;
                }
                Message::Devices { devices } => {
                    self.reported(connection, devices);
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
            let applied = self.remote_clip(connection, id.clone(), content);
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

    #[test]
    fn empty_images_never_replace_latest() {
        let clipboard = Arc::new(crate::clipboard::MemoryClipboard::default());
        let hub = Hub::new([0; 32], "local".into(), "test".into(), clipboard);
        hub.local_change(1, Content::Text("keep".into()));
        let latest = hub.state.lock().unwrap().last_clip.clone();
        hub.local_change(2, Content::Image(vec![]));
        assert!(!hub.remote_clip(0, "empty".into(), Content::Image(vec![])));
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
    fn copying_the_same_text_again_creates_a_new_delivery() {
        let clipboard = Arc::new(crate::clipboard::MemoryClipboard::default());
        let hub = Hub::new([0; 32], "local".into(), "test".into(), clipboard.clone());
        let copy = || {
            clipboard.copy("same");
            hub.local_change(clipboard.change_token(), clipboard.read().unwrap().unwrap());
            hub.state.lock().unwrap().last_clip.clone().unwrap()
        };
        let first = copy();
        let second = copy();
        assert_ne!(first, second);
    }

    #[test]
    fn failed_write_does_not_consume_clip_id_or_publish_content() {
        let clipboard = Arc::new(BusyClipboard::default());
        let hub = Hub::new([0; 32], "local".into(), "test".into(), clipboard.clone());
        let deliver = || hub.remote_clip(0, "copy".into(), Content::Text("retry".into()));
        assert!(!deliver());
        assert!(hub.state.lock().unwrap().last_clip.is_none());
        assert!(deliver());
        assert!(deliver());
        assert_eq!(clipboard.0.load(Ordering::Relaxed), 6);
    }
}
