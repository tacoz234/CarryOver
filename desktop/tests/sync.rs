use copyblip::clipboard::{Clipboard, Content, MemoryClipboard};
use copyblip::hub::Hub;
use copyblip::protocol::{Message, Opener, Role, handshake};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

const KEY: [u8; 32] = [9; 32];

struct Node {
    hub: Arc<Hub>,
    clipboard: Arc<MemoryClipboard>,
    address: SocketAddr,
}

fn node(name: &str, key: [u8; 32]) -> Node {
    let clipboard = Arc::new(MemoryClipboard::default());
    let shared: Arc<dyn Clipboard> = clipboard.clone();
    let hub = Hub::new(key, name.to_owned(), name.to_owned(), shared);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    hub.serve(listener);
    hub.watch_clipboard();
    Node {
        hub,
        clipboard,
        address,
    }
}

fn connect(from: &Node, to: &Node) {
    from.hub
        .dial(Arc::new(Mutex::new(vec![to.address.to_string()])));
}

fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(20));
    }
}

fn wait_for_clip(node: &Node, text: &str) {
    wait_for(text, || node.clipboard.current().as_deref() == Some(text));
}

/// Lets the 250 ms watcher notice an earlier change before the next one.
fn settle() {
    sleep(Duration::from_millis(400));
}

#[test]
fn negotiated_peer_gets_empty_failure_ack_and_lossless_chunks() {
    let desktop = node("desktop", KEY);
    let mut stream = TcpStream::connect(desktop.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let (mut sender, mut receiver) = handshake(&mut stream, &KEY, Role::Initiator).unwrap();
    sender
        .send(
            &mut stream,
            &Message::Hello {
                device: "mobile".into(),
                name: "mobile".into(),
                port: None,
                addresses: vec![],
                devices: vec![],
                binary: true,
            },
        )
        .unwrap();
    assert!(matches!(
        receiver.recv(&mut stream).unwrap(),
        Message::Hello { binary: true, .. }
    ));
    sender.send(&mut stream, &Message::Latest).unwrap();
    assert_eq!(next(&mut receiver, &mut stream).unwrap(), Message::Empty);
    let id = String::from("af");
    let clip = Message::Clip {
        from: None,
        id: "ab".into(),
        text: "hello".into(),
    };
    desktop.hub.set_paused(true);
    sender.send(&mut stream, &clip).unwrap();
    assert_eq!(
        next(&mut receiver, &mut stream).unwrap(),
        Message::Failed { id: "ab".into() }
    );
    desktop.hub.set_paused(false);
    sender.send(&mut stream, &clip).unwrap();
    assert_eq!(
        next(&mut receiver, &mut stream).unwrap(),
        Message::Ack { id: "ab".into() }
    );
    assert_eq!(desktop.clipboard.current().as_deref(), Some("hello"));
    let image = Message::Image {
        from: None,
        id: id.clone(),
        png: vec![137; 262_151],
    };
    sender.send_clip(&mut stream, &image, true).unwrap();
    assert_eq!(
        next(&mut receiver, &mut stream).unwrap(),
        Message::Ack { id: id.clone() }
    );
    sender.send(&mut stream, &Message::Latest).unwrap();
    let Message::Blob { id: got, size, .. } = next(&mut receiver, &mut stream).unwrap() else {
        panic!()
    };
    assert_eq!(got, id);
    assert_eq!(
        receiver.receive_blob(&mut stream, size).unwrap(),
        vec![137; 262_151]
    );
}

#[test]
fn dialing_skips_addresses_that_are_not_in_the_group() {
    // As when an invite lists an address that, on this network, is this
    // computer or a computer in another group.
    let (a, b, stranger) = (node("a", KEY), node("b", KEY), node("x", [42; 32]));
    a.hub.dial(Arc::new(Mutex::new(vec![
        a.address.to_string(),
        stranger.address.to_string(),
        b.address.to_string(),
    ])));
    wait_for("connection past the first two", || b.hub.peer_count() == 1);
}

#[test]
fn copies_sync_both_ways_without_echoing() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || {
        a.hub.peer_count() == 1 && b.hub.peer_count() == 1
    });

    a.clipboard.copy("from a");
    wait_for_clip(&b, "from a");
    settle();
    b.clipboard.copy("from b");
    wait_for_clip(&a, "from b");
    settle();

    // One user copy and one applied clip each. An echo would add more.
    assert_eq!(a.clipboard.writes(), 2);
    assert_eq!(b.clipboard.writes(), 2);
}

#[test]
fn clips_are_forwarded_across_a_chain() {
    let (a, b, c) = (node("a", KEY), node("b", KEY), node("c", KEY));
    connect(&a, &b);
    connect(&c, &b);
    wait_for("connections", || b.hub.peer_count() == 2);

    a.clipboard.copy("across the chain");
    wait_for_clip(&c, "across the chain");
    settle();
    assert_eq!(b.clipboard.writes(), 1);
    assert_eq!(c.clipboard.writes(), 1);
}

#[test]
fn a_cycle_of_peers_applies_each_clip_once() {
    let (a, b, c) = (node("a", KEY), node("b", KEY), node("c", KEY));
    connect(&a, &b);
    connect(&b, &c);
    connect(&c, &a);
    wait_for("connections", || {
        a.hub.peer_count() == 2 && b.hub.peer_count() == 2 && c.hub.peer_count() == 2
    });

    a.clipboard.copy("once");
    wait_for_clip(&b, "once");
    wait_for_clip(&c, "once");
    settle();
    assert_eq!(a.clipboard.writes(), 1);
    assert_eq!(b.clipboard.writes(), 1);
    assert_eq!(c.clipboard.writes(), 1);
}

#[test]
fn other_groups_receive_nothing() {
    let (a, outsider) = (node("a", KEY), node("outsider", [8; 32]));
    connect(&outsider, &a);
    sleep(Duration::from_millis(300));
    assert_eq!(a.hub.peer_count(), 0);
    assert_eq!(outsider.hub.peer_count(), 0);

    a.clipboard.copy("private");
    settle();
    assert_eq!(outsider.clipboard.current(), None);
}

#[test]
fn connecting_does_not_overwrite_existing_clipboards() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    a.clipboard.copy("old a");
    b.clipboard.copy("old b");
    settle();
    connect(&a, &b);
    wait_for("connection", || a.hub.peer_count() == 1);
    settle();
    assert_eq!(a.clipboard.current().as_deref(), Some("old a"));
    assert_eq!(b.clipboard.current().as_deref(), Some("old b"));
}

#[test]
fn keeps_dialing_until_the_peer_appears() {
    let a = node("a", KEY);
    let free_port = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free_port.local_addr().unwrap();
    drop(free_port);
    a.hub.dial(Arc::new(Mutex::new(vec![address.to_string()])));
    sleep(Duration::from_millis(600));
    assert_eq!(a.hub.peer_count(), 0);

    let clipboard = Arc::new(MemoryClipboard::default());
    let shared: Arc<dyn Clipboard> = clipboard.clone();
    let b = Hub::new(KEY, "b".to_owned(), "b".to_owned(), shared);
    b.serve(TcpListener::bind(address).unwrap());
    wait_for("connection", || a.hub.peer_count() == 1);

    a.clipboard.copy("still works");
    wait_for("clip", || {
        clipboard.current().as_deref() == Some("still works")
    });
}

/// Talks to a hub the way the iPhone app does.
fn phone(
    to: &Node,
) -> (
    TcpStream,
    copyblip::protocol::Sealer,
    copyblip::protocol::Opener,
) {
    let mut stream = TcpStream::connect(to.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (mut sealer, mut opener) = handshake(&mut stream, &KEY, Role::Initiator).unwrap();
    let hello = Message::Hello {
        binary: false,
        device: "phone".into(),
        name: "phone".into(),
        port: None,
        addresses: Vec::new(),
        devices: Vec::new(),
    };
    sealer.send(&mut stream, &hello).unwrap();
    assert!(matches!(
        opener.recv(&mut stream).unwrap(),
        Message::Hello { .. }
    ));
    (stream, sealer, opener)
}

/// The next message a phone would act on. Like the iPhone app, skips
/// device lists, which computers send whenever their connections change.
fn next(opener: &mut Opener, stream: &mut TcpStream) -> anyhow::Result<Message> {
    loop {
        match opener.recv(stream)? {
            Message::Devices { .. } | Message::Ping => {}
            message => return Ok(message),
        }
    }
}

fn device<'a>(
    status: &'a copyblip::hub::Status,
    name: &str,
) -> Option<&'a copyblip::hub::DeviceStatus> {
    status.devices.iter().find(|device| device.name == name)
}

#[test]
fn devices_connected_through_a_peer_count_as_online() {
    let (a, b, c) = (node("a", KEY), node("b", KEY), node("c", KEY));
    connect(&a, &b);
    connect(&b, &c);
    wait_for("c through b", || {
        device(&a.hub.status(), "c").is_some_and(|c| c.connected && c.via.as_deref() == Some("b"))
    });
    let status = a.hub.status();
    let b_seen = device(&status, "b").unwrap();
    assert!(b_seen.connected && b_seen.via.is_none());
}

#[test]
fn a_phone_reaching_one_computer_shows_on_the_others() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || a.hub.peer_count() == 1);
    let (stream, _, _) = phone(&b);
    wait_for("phone through b", || {
        device(&a.hub.status(), "phone").is_some_and(|phone| phone.connected)
    });
    drop(stream);
    wait_for("phone gone", || {
        device(&a.hub.status(), "phone")
            .is_some_and(|phone| !phone.connected && phone.last_seen > 0)
    });
}

#[test]
fn the_hello_tells_a_phone_who_is_online() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || b.hub.peer_count() == 1);
    let mut stream = TcpStream::connect(b.address).unwrap();
    let (mut sealer, mut opener) = handshake(&mut stream, &KEY, Role::Initiator).unwrap();
    let hello = Message::Hello {
        binary: false,
        device: "phone".into(),
        name: "phone".into(),
        port: None,
        addresses: Vec::new(),
        devices: Vec::new(),
    };
    sealer.send(&mut stream, &hello).unwrap();
    let Message::Hello { devices, .. } = opener.recv(&mut stream).unwrap() else {
        panic!("expected a hello");
    };
    assert!(
        devices
            .iter()
            .any(|device| device.name == "a" && device.connected)
    );
}

#[test]
fn latest_returns_the_most_recent_clip_to_the_asker_only() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || b.hub.peer_count() == 1);
    a.clipboard.copy("newest");
    wait_for_clip(&b, "newest");

    let (mut stream, mut sealer, mut opener) = phone(&b);
    wait_for("phone", || b.hub.peer_count() == 2);
    sealer.send(&mut stream, &Message::Latest).unwrap();
    match next(&mut opener, &mut stream).unwrap() {
        Message::Clip { text, .. } => assert_eq!(text, "newest"),
        other => panic!("expected a clip, got {other:?}"),
    }
    settle();
    assert_eq!(a.clipboard.writes(), 1);
}

#[test]
fn latest_with_nothing_copied_sends_nothing() {
    let a = node("a", KEY);
    let (mut stream, mut sealer, mut opener) = phone(&a);
    sealer.send(&mut stream, &Message::Latest).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    assert!(next(&mut opener, &mut stream).is_err());
}

#[test]
fn a_clip_from_the_phone_reaches_every_device() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || b.hub.peer_count() == 1);
    let (mut stream, mut sealer, _) = phone(&b);
    let clip = Message::Clip {
        id: "a1".into(),
        text: "copied on iPhone".into(),
        from: None,
    };
    sealer.send(&mut stream, &clip).unwrap();
    wait_for_clip(&b, "copied on iPhone");
    wait_for_clip(&a, "copied on iPhone");
}

#[test]
fn a_device_that_missed_a_clip_gets_it_when_the_phone_sends_it_again() {
    // a and b share a clip while c is away, as when c is restarting.
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || b.hub.peer_count() == 1);
    a.clipboard.copy("copied while c was away");
    wait_for_clip(&b, "copied while c was away");
    settle();

    let c = node("c", KEY);
    connect(&c, &b);
    wait_for("c", || b.hub.peer_count() == 2 && c.hub.peer_count() == 1);

    // The phone reaches only b, which already has it.
    let (mut stream, mut sealer, _) = phone(&b);
    let resend = Message::Clip {
        id: "a2".into(),
        text: "copied while c was away".into(),
        from: None,
    };
    sealer.send(&mut stream, &resend).unwrap();
    wait_for_clip(&c, "copied while c was away");
    settle();
    // Nobody who had it already rewrites it.
    assert_eq!(a.clipboard.writes(), 1);
    assert_eq!(b.clipboard.writes(), 1);
    assert_eq!(c.clipboard.writes(), 1);
    drop(stream);
}

#[test]
fn text_already_on_the_clipboard_is_not_rewritten() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || b.hub.peer_count() == 1);
    a.clipboard.copy("same text");
    wait_for_clip(&b, "same text");
    settle();

    // The phone sends back what the computer already has.
    let (mut stream, mut sealer, mut opener) = phone(&b);
    wait_for("phone", || b.hub.peer_count() == 2);
    let echo = Message::Clip {
        id: "a3".into(),
        text: "same text".into(),
        from: None,
    };
    sealer.send(&mut stream, &echo).unwrap();
    settle();
    assert_eq!(b.clipboard.writes(), 1);
    assert_eq!(a.clipboard.writes(), 1);

    // It still counts as the latest clip, so the phone sees itself as up to
    // date. It's the same copy, so a, which copied it, keeps the credit.
    sealer.send(&mut stream, &Message::Latest).unwrap();
    let Message::Clip { id, text, from } = next(&mut opener, &mut stream).unwrap() else {
        panic!("expected a clip");
    };
    assert_eq!((id.as_str(), text.as_str()), ("a3", "same text"));
    assert_eq!(from.map(|origin| origin.device).as_deref(), Some("a"));
}

#[test]
fn images_sync_and_are_returned_by_latest() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || b.hub.peer_count() == 1);
    let png = b"\x89PNG pretend image bytes".to_vec();
    a.clipboard.copy_image(&png);
    wait_for("image", || {
        b.clipboard.content() == Some(Content::Image(png.clone()))
    });
    settle();
    assert_eq!(a.clipboard.writes(), 1);

    let (mut stream, mut sealer, mut opener) = phone(&b);
    sealer.send(&mut stream, &Message::Latest).unwrap();
    assert!(
        matches!(next(&mut opener, &mut stream).unwrap(), Message::Image { png: got, .. } if got == png)
    );
}

#[test]
fn unknown_message_types_keep_the_connection() {
    let a = node("a", KEY);
    let (mut stream, mut sealer, _) = phone(&a);
    wait_for("phone", || a.hub.peer_count() == 1);
    sealer.send(&mut stream, &Message::Unknown).unwrap();
    sealer
        .send(
            &mut stream,
            &Message::Clip {
                id: "a4".into(),
                text: "still connected".into(),
                from: None,
            },
        )
        .unwrap();
    wait_for_clip(&a, "still connected");
}

#[test]
fn copying_from_history_does_not_send_it_again() {
    let (a, b) = (node("a", KEY), node("b", KEY));
    connect(&a, &b);
    wait_for("connection", || b.hub.peer_count() == 1);
    a.clipboard.copy("first");
    wait_for_clip(&b, "first");
    settle();
    a.clipboard.copy("second");
    wait_for_clip(&b, "second");
    settle();

    let history = b.hub.history.lock().unwrap().to_json();
    let first = history
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["text"] == "first")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(history[0]["direction"], "received");
    b.hub.copy_again(&first).unwrap();
    assert_eq!(b.clipboard.current().as_deref(), Some("first"));
    settle();
    // a still has "second": the old clip stayed on b.
    assert_eq!(a.clipboard.current().as_deref(), Some("second"));
}

#[test]
fn joined_invite_connects_without_discovery() {
    use copyblip::config::Config;
    // Bind a real LAN interface so this exercises the same private-address
    // invite parser as setup. Neither hub starts a discovery daemon.
    let Some(ip) = if_addrs::get_if_addrs()
        .unwrap()
        .into_iter()
        .find_map(|interface| match interface.ip() {
            std::net::IpAddr::V4(ip) if ip.is_private() && !ip.is_loopback() => Some(ip),
            _ => None,
        })
    else {
        return;
    };
    let listener = TcpListener::bind((ip, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server_clipboard = Arc::new(MemoryClipboard::default());
    let server = Hub::new(
        KEY,
        "existing".into(),
        "Existing Mac".into(),
        server_clipboard,
    );
    server.serve(listener);
    let invite = format!("carryover://join?code={}&peer={address}", hex::encode(KEY));
    let config = Config::from_invite(&invite).unwrap();
    let joined = Hub::new(
        config.key().unwrap(),
        config.device,
        "Joined Mac".into(),
        Arc::new(MemoryClipboard::default()),
    );
    joined.dial(Arc::new(Mutex::new(config.pairing_addresses)));
    wait_for("direct invite connection", || {
        server.peer_count() == 1 && joined.peer_count() == 1
    });
}

#[test]
fn interrupted_blob_recovers_without_applying_partial_image_or_acking() {
    let receiver_node = node("receiver", KEY);
    receiver_node.clipboard.copy("existing-before-drop");
    let history_len = || {
        receiver_node
            .hub
            .history
            .lock()
            .unwrap()
            .to_json()
            .as_array()
            .unwrap()
            .len()
    };
    // Let the watcher record the local copy first, so the baseline is stable.
    wait_for("local copy recorded", || history_len() == 1);
    let mut stream = TcpStream::connect(receiver_node.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (mut sender, mut receiver) = handshake(&mut stream, &KEY, Role::Initiator).unwrap();
    sender
        .send(
            &mut stream,
            &Message::Hello {
                device: "sender".into(),
                name: "sender".into(),
                port: None,
                addresses: vec![],
                devices: vec![],
                binary: true,
            },
        )
        .unwrap();
    assert!(matches!(
        receiver.recv(&mut stream).unwrap(),
        Message::Hello { binary: true, .. }
    ));
    wait_for("peer registered", || receiver_node.hub.peer_count() == 1);

    // Stream only the first half of a 1 MiB binary image blob, then drop the socket mid-stream.
    let mut encoded = Vec::new();
    sender
        .send_clip(
            &mut encoded,
            &Message::Image {
                from: None,
                id: "deadbeef01".into(),
                png: vec![0xAB; 1024 * 1024],
            },
            true,
        )
        .unwrap();
    use std::io::Write;
    stream.write_all(&encoded[..encoded.len() / 2]).unwrap();
    stream.flush().unwrap();
    // Half-close so the receiver hits EOF mid-blob, then read until it hangs up:
    // the interrupted image must never be acknowledged.
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    loop {
        match receiver.recv(&mut stream) {
            Ok(Message::Ack { id }) => {
                assert_ne!(id, "deadbeef01", "interrupted image was acknowledged")
            }
            Ok(_) => continue,
            Err(error) => {
                let hung_up = error
                    .chain()
                    .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                    .any(|io| {
                        matches!(
                            io.kind(),
                            std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::BrokenPipe
                        )
                    });
                assert!(hung_up, "receiver didn't hang up: {error:#}");
                break;
            }
        }
    }
    drop(stream);

    // Give the receiver's read_loop a moment to hit EOF and clean up the broken connection.
    wait_for("disconnected peer cleanup", || {
        receiver_node.hub.peer_count() == 0
    });
    assert_eq!(
        receiver_node.clipboard.current().as_deref(),
        Some("existing-before-drop")
    );
    assert_eq!(history_len(), 1, "interrupted image must not enter history");

    // Confirm receiver still accepts subsequent valid transfers on a fresh connection.
    let mut stream2 = TcpStream::connect(receiver_node.address).unwrap();
    stream2
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (mut sender2, mut receiver2) = handshake(&mut stream2, &KEY, Role::Initiator).unwrap();
    sender2
        .send(
            &mut stream2,
            &Message::Hello {
                device: "sender2".into(),
                name: "sender2".into(),
                port: None,
                addresses: vec![],
                devices: vec![],
                binary: true,
            },
        )
        .unwrap();
    assert!(matches!(
        receiver2.recv(&mut stream2).unwrap(),
        Message::Hello { .. }
    ));
    sender2
        .send(
            &mut stream2,
            &Message::Clip {
                from: None,
                id: "deadbeef02".into(),
                text: "recovered-after-interrupt".into(),
            },
        )
        .unwrap();
    assert_eq!(
        next(&mut receiver2, &mut stream2).unwrap(),
        Message::Ack {
            id: "deadbeef02".into()
        }
    );
    wait_for_clip(&receiver_node, "recovered-after-interrupt");
}

#[test]
fn remembered_peer_addresses_reconnect_without_discovery() {
    let Some(ip) = if_addrs::get_if_addrs()
        .unwrap()
        .into_iter()
        .find_map(|interface| match interface.ip() {
            std::net::IpAddr::V4(ip) if ip.is_private() && !ip.is_loopback() => Some(ip),
            _ => None,
        })
    else {
        return;
    };
    let dir = std::env::temp_dir().join(format!(
        "copyblip-remembered-{}",
        hex::encode(rand::random::<[u8; 8]>())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let devices_file = dir.join("devices.json");

    let listener = TcpListener::bind((ip, 0)).unwrap();
    let server_addr = listener.local_addr().unwrap();
    let server_clip = Arc::new(MemoryClipboard::default());
    // Name includes a space so this test exercises saved numeric endpoints
    // exclusively without triggering any `.local` DNS lookup on the host.
    let server = Hub::new(
        KEY,
        "mac-mini".into(),
        "Test Mac Mini".into(),
        server_clip.clone(),
    );
    server.serve(listener);
    server.watch_clipboard();

    // First session learns the server's address through a direct connection.
    let first = Hub::new(
        KEY,
        "linux".into(),
        "Test Linux".into(),
        Arc::new(MemoryClipboard::default()),
    );
    first.remember_devices(devices_file.clone());
    let initial = Arc::new(Mutex::new(vec![server_addr.to_string()]));
    first.dial(initial.clone());
    wait_for("initial connection", || {
        first.is_connected("mac-mini") && server.is_connected("linux")
    });
    initial.lock().unwrap().clear();

    // Simulate a restart reusing the same device ID with no pairing_addresses
    // and no mDNS—only devices.json.
    let restarted_clip = Arc::new(MemoryClipboard::default());
    let restarted = Hub::new(
        KEY,
        "linux".into(),
        "Test Linux".into(),
        restarted_clip.clone(),
    );
    restarted.remember_devices(devices_file);
    restarted.dial_remembered();
    wait_for("reconnected via remembered address", || {
        restarted.is_connected("mac-mini")
    });

    server_clip.copy("reconnected without mdns");
    wait_for("clip after remembered reconnect", || {
        restarted_clip.current().as_deref() == Some("reconnected without mdns")
    });

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn device_dialer_skips_reassigned_peer_and_connects_to_expected_device() {
    let wrong = node("other-pc", KEY);
    let target = node("expected-mac", KEY);
    let client = node("client", KEY);

    // Simulates DHCP reassigning `expected-mac`'s old IP to `other-pc`:
    // the device-specific dialer must reject `other-pc` and move on to `target`.
    client.hub.dial_device(
        "expected-mac".into(),
        Arc::new(Mutex::new(vec![
            wrong.address.to_string(),
            target.address.to_string(),
        ])),
    );
    wait_for("connected to expected device past reassigned address", || {
        client.hub.is_connected("expected-mac") && target.hub.is_connected("client")
    });
    assert!(!client.hub.is_connected("other-pc"));
}

#[test]
fn presence_gossips_peer_address_for_direct_reconnect() {
    let Some(ip) = if_addrs::get_if_addrs()
        .unwrap()
        .into_iter()
        .find_map(|interface| match interface.ip() {
            std::net::IpAddr::V4(ip) if ip.is_private() && !ip.is_loopback() => Some(ip),
            _ => None,
        })
    else {
        return;
    };

    let b_listener = TcpListener::bind((ip, 0)).unwrap();
    let b_addr = b_listener.local_addr().unwrap();
    let b = Hub::new(
        KEY,
        "dev-b".into(),
        "Mac Mini".into(),
        Arc::new(MemoryClipboard::default()),
    );
    b.serve(b_listener);

    let a_listener = TcpListener::bind((ip, 0)).unwrap();
    let a_addr = a_listener.local_addr().unwrap();
    let a = Hub::new(
        KEY,
        "dev-a".into(),
        "Laptop".into(),
        Arc::new(MemoryClipboard::default()),
    );
    a.serve(a_listener);
    a.dial(Arc::new(Mutex::new(vec![b_addr.to_string()])));
    wait_for("a connected to b", || a.is_connected("dev-b"));

    // c connects only to a, learns b's LAN endpoint from a's Presence, and
    // connects directly to b via dial_remembered without mDNS.
    let c = Hub::new(
        KEY,
        "dev-c".into(),
        "Linux Desktop".into(),
        Arc::new(MemoryClipboard::default()),
    );
    c.dial_remembered();
    c.dial(Arc::new(Mutex::new(vec![a_addr.to_string()])));
    wait_for("c directly connected to b via presence gossip", || {
        c.is_connected("dev-b") && b.is_connected("dev-c")
    });
}

#[test]
fn hello_and_endpoints_persist_tailscale_addresses_and_gossip_updates() {
    let dir = std::env::temp_dir().join(format!(
        "copyblip-tailscale-sync-{}",
        hex::encode(rand::random::<[u8; 8]>())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let devices_path = dir.join("devices.json");

    let desktop = node("desktop", KEY);
    desktop.hub.remember_devices(devices_path.clone());
    let observer = node("observer", KEY);
    connect(&desktop, &observer);
    wait_for("observer connected", || desktop.hub.peer_count() == 1);

    let mut stream = TcpStream::connect(desktop.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (mut sealer, mut opener) = handshake(&mut stream, &KEY, Role::Initiator).unwrap();
    sealer
        .send(
            &mut stream,
            &Message::Hello {
                binary: true,
                device: "macbook".into(),
                name: "MacBook".into(),
                port: Some(47820),
                addresses: vec![
                    "192.168.50.35:47820".into(),
                    "100.64.0.9:47820".into(),
                    "8.8.8.8:47820".into(),
                ],
                devices: Vec::new(),
            },
        )
        .unwrap();
    assert!(matches!(
        opener.recv(&mut stream).unwrap(),
        Message::Hello { .. }
    ));

    wait_for("macbook tailscale address persisted", || {
        std::fs::read_to_string(&devices_path)
            .ok()
            .is_some_and(|json| {
                json.contains("100.64.0.9:47820")
                    && json.contains("192.168.50.35:47820")
                    && !json.contains("8.8.8.8:47820")
            })
    });

    // Simulate Tailscale coming up with a new address while already connected.
    sealer
        .send(
            &mut stream,
            &Message::Endpoints {
                addresses: vec!["100.100.10.11:47820".into(), "127.0.0.1:47820".into()],
            },
        )
        .unwrap();
    wait_for("updated tailscale address persisted", || {
        std::fs::read_to_string(&devices_path)
            .ok()
            .is_some_and(|json| {
                json.contains("100.100.10.11:47820") && !json.contains("127.0.0.1:47820")
            })
    });

    // Observer should have learned MacBook's Tailscale address via presence gossip.
    let observer_devices = dir.join("observer-devices.json");
    observer.hub.remember_devices(observer_devices.clone());
    // Send one more update so observer persists after remember_devices is attached.
    sealer
        .send(
            &mut stream,
            &Message::Endpoints {
                addresses: vec!["100.100.10.12:47820".into()],
            },
        )
        .unwrap();
    wait_for("observer learned tailscale address", || {
        std::fs::read_to_string(&observer_devices)
            .ok()
            .is_some_and(|json| json.contains("100.100.10.12:47820"))
    });

    drop(stream);
    wait_for("macbook disconnected", || desktop.hub.peer_count() == 1);
    let _ = std::fs::remove_dir_all(dir);
}
