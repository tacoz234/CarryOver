//! Wire protocol. See docs/protocol.md for the byte-level description.
use anyhow::{Context, Result, bail, ensure};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit,
    aead::{Aead, Payload},
};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::io::{Read, Write};

pub const GROUP_KEY_LEN: usize = 32;
pub const MAX_TEXT: usize = 1024 * 1024;
pub const LEGACY_IMAGE: usize = 16 * 1024 * 1024;
pub const MAX_IMAGE: usize = 100 * 1024 * 1024;
const CHUNK: usize = 256 * 1024;
/// Leaves room for LEGACY_IMAGE in base64, and MAX_TEXT after JSON escaping,
/// which can grow text up to sixfold.
const MAX_FRAME: usize = 24 * 1024 * 1024;
/// Limit for the first frame, the peer's `hello`, which arrives before the
/// peer has proven it holds the group key. A hello carries a device list,
/// roughly 150 bytes per device, so this fits well over 1000 devices while
/// keeping what an unauthenticated peer can make us allocate small.
pub const MAX_HELLO_FRAME: usize = 256 * 1024;
const MAGIC: &[u8; 5] = b"CBLP\x01";
const NONCE_LEN: usize = 32;
const TAG_LEN: usize = 16;

pub type GroupKey = [u8; GROUP_KEY_LEN];

pub(crate) fn is_valid_clip_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Initiator,
    Responder,
}

/// A device the sender knows about, for showing who's online.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Presence {
    pub device: String,
    pub name: String,
    /// Whether the sender is connected to it right now.
    pub connected: bool,
    /// Seconds since the Unix epoch when the sender last saw it connected.
    pub last_seen: u64,
    /// Local or VPN `ip:port` endpoints where this device was reached, if known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
}

/// The device that copied a clip. It travels with the clip as it's
/// forwarded, so every device credits the right one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub device: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Message {
    Hello {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        binary: bool,
        device: String,
        name: String,
        /// The TCP port this device listens on, if it accepts connections.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        /// Local or VPN `ip:port` endpoints where the sender accepts connections.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        addresses: Vec<String>,
        /// The devices the sender knows about. Older versions leave it out.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        devices: Vec<Presence>,
    },
    Clip {
        id: String,
        text: String,
        /// Versions before 0.4.2 leave it out.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient"
        )]
        from: Option<Origin>,
    },
    Image {
        id: String,
        #[serde(with = "base64_bytes")]
        png: Vec<u8>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient"
        )]
        from: Option<Origin>,
    },
    /// Asks for the most recent clip. Phones send this when opened.
    Latest,
    Blob {
        id: String,
        size: usize,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient"
        )]
        from: Option<Origin>,
    },
    Empty,
    Ack {
        id: String,
    },
    Failed {
        id: String,
    },
    /// The sender's devices changed, such as one connecting or leaving.
    Devices {
        devices: Vec<Presence>,
    },
    /// The sender's own local or VPN `ip:port` endpoints changed.
    Endpoints {
        addresses: Vec<String>,
    },
    Ping,
    /// A message type from a newer version, which is skipped rather than
    /// ending the connection.
    #[serde(other)]
    Unknown,
}

/// A malformed origin is treated as missing, so the clip still arrives.
fn lenient<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Origin>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

mod base64_bytes {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(D::Error::custom)
    }
}

pub struct Sealer {
    cipher: ChaCha20Poly1305,
    counter: u64,
}

pub struct Opener {
    cipher: ChaCha20Poly1305,
    counter: u64,
}

fn frame_nonce(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

impl Sealer {
    pub fn send<W: Write>(&mut self, writer: &mut W, message: &Message) -> Result<()> {
        self.frame(writer, &serde_json::to_vec(message)?)
    }

    pub fn send_clip<W: Write>(
        &mut self,
        writer: &mut W,
        message: &Message,
        binary: bool,
    ) -> Result<()> {
        if let Message::Image { id, png, from } = message {
            ensure!((1..=MAX_IMAGE).contains(&png.len()), "invalid image size");
            if binary {
                self.send(
                    writer,
                    &Message::Blob {
                        from: from.clone(),
                        id: id.clone(),
                        size: png.len(),
                    },
                )?;
                for chunk in png.chunks(CHUNK) {
                    self.frame(writer, chunk)?;
                }
                return Ok(());
            }
            ensure!(
                png.len() <= LEGACY_IMAGE,
                "peer needs an update for large images"
            );
        }
        self.send(writer, message)
    }

    fn frame<W: Write>(&mut self, writer: &mut W, plaintext: &[u8]) -> Result<()> {
        let nonce = frame_nonce(self.counter);
        let sealed = self
            .cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: plaintext,
                    aad: b"",
                },
            )
            .map_err(|_| anyhow::anyhow!("encryption failed"))?;
        ensure!(sealed.len() <= MAX_FRAME, "frame too large");
        self.counter += 1;
        let mut frame = Vec::with_capacity(4 + sealed.len());
        frame.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        frame.extend_from_slice(&sealed);
        writer.write_all(&frame)?;
        Ok(())
    }
}

impl Opener {
    pub fn recv<R: Read>(&mut self, reader: &mut R) -> Result<Message> {
        self.recv_limited(reader, MAX_FRAME)
    }

    /// Like `recv`, but rejects frames longer than `max` before allocating
    /// room for them. Used for the unauthenticated first frame.
    pub fn recv_limited<R: Read>(&mut self, reader: &mut R, max: usize) -> Result<Message> {
        let plaintext = self.frame(reader, max.min(MAX_FRAME))?;
        serde_json::from_slice(&plaintext).context("malformed message")
    }

    pub fn receive_blob<R: Read>(&mut self, reader: &mut R, size: usize) -> Result<Vec<u8>> {
        ensure!((1..=MAX_IMAGE).contains(&size), "invalid image size");
        let mut bytes = Vec::new();
        while bytes.len() < size {
            let expected = CHUNK.min(size - bytes.len());
            let chunk = self.frame(reader, expected + TAG_LEN)?;
            ensure!(chunk.len() == expected, "bad chunk length");
            if bytes.capacity() - bytes.len() < expected {
                bytes.try_reserve_exact((size - bytes.len()).min(4 * 1024 * 1024))?;
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    fn frame<R: Read>(&mut self, reader: &mut R, limit: usize) -> Result<Vec<u8>> {
        let mut len = [0u8; 4];
        reader.read_exact(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        ensure!((TAG_LEN..=limit).contains(&len), "bad frame length {len}");
        let mut sealed = vec![0u8; len];
        reader.read_exact(&mut sealed)?;
        let nonce = frame_nonce(self.counter);
        let plaintext = self
            .cipher
            .decrypt(
                (&nonce).into(),
                Payload {
                    msg: &sealed,
                    aad: b"",
                },
            )
            .map_err(|_| anyhow::anyhow!("frame failed authentication"))?;
        self.counter += 1;
        Ok(plaintext)
    }
}

fn cipher(key: &[u8]) -> Result<ChaCha20Poly1305> {
    ChaCha20Poly1305::new_from_slice(key).map_err(|_| anyhow::anyhow!("bad key length"))
}

/// Exchanges fresh nonces and derives one key per direction, so frames can't be
/// replayed into a later connection or reflected back at their sender.
pub fn handshake<S: Read + Write>(
    stream: &mut S,
    key: &GroupKey,
    role: Role,
) -> Result<(Sealer, Opener)> {
    let ours: [u8; NONCE_LEN] = rand::random();
    let mut hello = [0u8; MAGIC.len() + NONCE_LEN];
    hello[..MAGIC.len()].copy_from_slice(MAGIC);
    hello[MAGIC.len()..].copy_from_slice(&ours);
    stream.write_all(&hello)?;

    let mut reply = [0u8; MAGIC.len() + NONCE_LEN];
    stream.read_exact(&mut reply)?;
    if &reply[..MAGIC.len()] != MAGIC {
        bail!("peer is not speaking Carryover v1");
    }
    let theirs = &reply[MAGIC.len()..];

    let (initiator, responder) = match role {
        Role::Initiator => (&ours[..], theirs),
        Role::Responder => (theirs, &ours[..]),
    };
    let salt = [initiator, responder].concat();
    let mut okm = [0u8; 64];
    Hkdf::<Sha256>::new(Some(&salt), key)
        .expand(b"copyblip v1 session", &mut okm)
        .map_err(|_| anyhow::anyhow!("key derivation failed"))?;
    let (send, recv) = match role {
        Role::Initiator => (&okm[..32], &okm[32..]),
        Role::Responder => (&okm[32..], &okm[..32]),
    };
    Ok((
        Sealer {
            cipher: cipher(send)?,
            counter: 0,
        },
        Opener {
            cipher: cipher(recv)?,
            counter: 0,
        },
    ))
}

/// A non-secret tag advertised over mDNS so devices can skip other groups.
pub fn group_tag(key: &GroupKey) -> String {
    let mut tag = [0u8; 8];
    Hkdf::<Sha256>::new(None, key)
        .expand(b"copyblip v1 group tag", &mut tag)
        .expect("8 bytes is a valid HKDF length");
    hex::encode(tag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn pair(
        a: GroupKey,
        b: GroupKey,
    ) -> ((Sealer, Opener), (Sealer, Opener), TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            let session = handshake(&mut stream, &a, Role::Initiator).unwrap();
            (session, stream)
        });
        let (mut server, _) = listener.accept().unwrap();
        let server_session = handshake(&mut server, &b, Role::Responder).unwrap();
        let (client_session, client) = client.join().unwrap();
        (client_session, server_session, client, server)
    }

    fn clip(text: &str) -> Message {
        Message::Clip {
            id: "1".into(),
            text: text.into(),
            from: None,
        }
    }

    #[test]
    fn oversized_hello_length_is_rejected_before_reading_the_body() {
        let key = [5; 32];
        let mut opener = Opener {
            cipher: cipher(&key).unwrap(),
            counter: 0,
        };
        // Only the length header is present: had the frame been accepted,
        // reading its body would fail with an unexpected EOF instead.
        for len in [MAX_HELLO_FRAME + 1, MAX_FRAME, u32::MAX as usize] {
            let header = (len as u32).to_be_bytes();
            let error = opener
                .recv_limited(&mut &header[..], MAX_HELLO_FRAME)
                .unwrap_err();
            assert!(
                error.to_string().contains("bad frame length"),
                "{len}: {error:#}"
            );
        }
        // A large frame is still fine after the hello.
        let header = (MAX_HELLO_FRAME as u32 + 1).to_be_bytes();
        let error = opener.recv(&mut &header[..]).unwrap_err();
        assert!(
            error.downcast_ref::<std::io::Error>().is_some(),
            "{error:#}"
        );
    }

    #[test]
    fn hello_with_many_devices_fits_the_first_frame() {
        let devices = (0..1000)
            .map(|i| Presence {
                device: format!("{:036}", i),
                name: "N".repeat(64),
                connected: false,
                last_seen: 1_800_000_000,
                addresses: Vec::new(),
            })
            .collect();
        let hello = Message::Hello {
            binary: true,
            device: "0".repeat(36),
            name: "N".repeat(64),
            port: None,
            addresses: Vec::new(),
            devices,
        };
        let mut frame = Vec::new();
        let mut sealer = Sealer {
            cipher: cipher(&[6; 32]).unwrap(),
            counter: 0,
        };
        sealer.send(&mut frame, &hello).unwrap();
        let mut opener = Opener {
            cipher: cipher(&[6; 32]).unwrap(),
            counter: 0,
        };
        assert_eq!(
            opener
                .recv_limited(&mut &frame[..], MAX_HELLO_FRAME)
                .unwrap(),
            hello
        );
    }

    #[test]
    fn round_trips_both_directions() {
        let ((mut cs, mut co), (mut ss, mut so), mut c, mut s) = pair([7; 32], [7; 32]);
        cs.send(&mut c, &clip("to server")).unwrap();
        assert_eq!(so.recv(&mut s).unwrap(), clip("to server"));
        ss.send(&mut s, &clip("to client")).unwrap();
        assert_eq!(co.recv(&mut c).unwrap(), clip("to client"));
    }

    #[test]
    #[ignore = "large transfer; run in release mode"]
    fn maximum_image_round_trip() {
        let ((mut sender, _), (_, mut receiver), mut client, mut server) = pair([7; 32], [7; 32]);
        let writer = thread::spawn(move || {
            let image = Message::Image {
                id: "full".into(),
                png: vec![173; MAX_IMAGE],
                from: None,
            };
            assert!(sender.send_clip(&mut client, &image, false).is_err());
            sender.send_clip(&mut client, &image, true).unwrap();
            sender.send(&mut client, &Message::Ping).unwrap();
        });
        let Message::Blob { size, .. } = receiver.recv(&mut server).unwrap() else {
            panic!()
        };
        assert_eq!(size, MAX_IMAGE);
        let bytes = receiver.receive_blob(&mut server, size).unwrap();
        assert_eq!(bytes.len(), MAX_IMAGE);
        assert!(bytes.iter().all(|byte| *byte == 173));
        assert_eq!(receiver.recv(&mut server).unwrap(), Message::Ping);
        writer.join().unwrap();
    }

    #[test]
    fn chunks_are_authenticated_and_bounded() {
        let ((mut sender, _), (_, mut receiver), _client, _server) = pair([7; 32], [7; 32]);
        let mut wire = Vec::new();
        let image = Message::Image {
            id: "photo".into(),
            png: vec![23; CHUNK + 13],
            from: None,
        };
        sender.send_clip(&mut wire, &image, true).unwrap();
        assert!(wire.len() < CHUNK + 256);
        *wire.last_mut().unwrap() ^= 1;
        let mut input = wire.as_slice();
        let Message::Blob { size, .. } = receiver.recv(&mut input).unwrap() else {
            panic!()
        };
        assert!(receiver.receive_blob(&mut input, MAX_IMAGE + 1).is_err());
        assert!(receiver.receive_blob(&mut input, 0).is_err());
        assert!(receiver.receive_blob(&mut input, size).is_err());
    }

    #[test]
    fn wrong_group_key_is_rejected() {
        let ((mut cs, _), (_, mut so), mut c, mut s) = pair([1; 32], [2; 32]);
        cs.send(&mut c, &clip("secret")).unwrap();
        assert!(so.recv(&mut s).is_err());
    }

    #[test]
    fn tampered_frame_is_rejected() {
        let ((mut cs, _), (_, mut so), _c, _s) = pair([3; 32], [3; 32]);
        let mut wire = Vec::new();
        cs.send(&mut wire, &clip("secret")).unwrap();
        let last = wire.len() - 1;
        wire[last] ^= 1;
        assert!(so.recv(&mut wire.as_slice()).is_err());
    }

    #[test]
    fn replayed_frame_is_rejected() {
        let ((mut cs, _), (_, mut so), _c, _s) = pair([4; 32], [4; 32]);
        let mut wire = Vec::new();
        cs.send(&mut wire, &clip("once")).unwrap();
        assert_eq!(so.recv(&mut wire.as_slice()).unwrap(), clip("once"));
        assert!(so.recv(&mut wire.as_slice()).is_err());
    }

    #[test]
    fn frame_from_old_session_is_rejected() {
        let ((mut old, _), _, _c1, _s1) = pair([5; 32], [5; 32]);
        let (_, (_, mut new), _c2, _s2) = pair([5; 32], [5; 32]);
        let mut wire = Vec::new();
        old.send(&mut wire, &clip("captured")).unwrap();
        assert!(new.recv(&mut wire.as_slice()).is_err());
    }

    #[test]
    fn own_frame_cannot_be_reflected_back() {
        let ((mut cs, mut co), _, _c, _s) = pair([6; 32], [6; 32]);
        let mut wire = Vec::new();
        cs.send(&mut wire, &clip("mine")).unwrap();
        assert!(co.recv(&mut wire.as_slice()).is_err());
    }

    #[test]
    fn origin_is_optional_and_round_trips() {
        // From a version before 0.4.2.
        let old: Message = serde_json::from_str(r#"{"t":"clip","id":"1","text":"hi"}"#).unwrap();
        assert_eq!(old, clip("hi"));
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"t":"clip","id":"1","text":"hi"}"#
        );
        let new = Message::Clip {
            id: "1".into(),
            text: "hi".into(),
            from: Some(Origin {
                device: "d".into(),
                name: "Home Mac".into(),
            }),
        };
        let json = serde_json::to_string(&new).unwrap();
        assert_eq!(
            json,
            r#"{"t":"clip","id":"1","text":"hi","from":{"device":"d","name":"Home Mac"}}"#
        );
        assert_eq!(serde_json::from_str::<Message>(&json).unwrap(), new);

        // A malformed one is dropped, not the clip.
        for bad in [r#""from":5"#, r#""from":{"device":"d"}"#, r#""from":null"#] {
            let json = format!(r#"{{"t":"clip","id":"1","text":"hi",{bad}}}"#);
            assert_eq!(
                serde_json::from_str::<Message>(&json).unwrap(),
                clip("hi"),
                "{bad}"
            );
            let json = format!(r#"{{"t":"image","id":"1","png":"AA==",{bad}}}"#);
            assert!(matches!(
                serde_json::from_str::<Message>(&json).unwrap(),
                Message::Image { from: None, .. }
            ));
        }
    }

    #[test]
    fn images_travel_as_base64_and_unknown_types_are_tolerated() {
        let image = Message::Image {
            id: "1".into(),
            png: vec![0, 1, 2, 255],
            from: None,
        };
        let json = serde_json::to_string(&image).unwrap();
        assert_eq!(json, r#"{"t":"image","id":"1","png":"AAEC/w=="}"#);
        assert_eq!(serde_json::from_str::<Message>(&json).unwrap(), image);
        // Swift's JSON encoder escapes slashes.
        let swift = r#"{"t":"image","id":"1","png":"AAEC\/w=="}"#;
        assert_eq!(serde_json::from_str::<Message>(swift).unwrap(), image);
        let future = r#"{"t":"files","id":"2","names":["a"]}"#;
        assert_eq!(
            serde_json::from_str::<Message>(future).unwrap(),
            Message::Unknown
        );
    }

    #[test]
    fn hellos_carry_presence_and_older_hellos_still_parse() {
        let old = r#"{"t":"hello","device":"a","name":"Mac"}"#;
        let Message::Hello { devices, .. } = serde_json::from_str(old).unwrap() else {
            panic!("not a hello");
        };
        assert!(devices.is_empty());
        let hello = Message::Hello {
            binary: false,
            device: "a".into(),
            name: "Mac".into(),
            port: None,
            addresses: Vec::new(),
            devices: vec![Presence {
                device: "b".into(),
                name: "PC".into(),
                connected: true,
                last_seen: 5,
                addresses: Vec::new(),
            }],
        };
        let json = serde_json::to_string(&hello).unwrap();
        assert_eq!(
            json,
            r#"{"t":"hello","device":"a","name":"Mac","devices":[{"device":"b","name":"PC","connected":true,"last_seen":5}]}"#
        );
        assert_eq!(serde_json::from_str::<Message>(&json).unwrap(), hello);

        let with_endpoints = Message::Hello {
            binary: true,
            device: "a".into(),
            name: "Mac".into(),
            port: Some(47820),
            addresses: vec!["192.168.50.10:47820".into(), "100.64.0.7:47820".into()],
            devices: vec![Presence {
                device: "b".into(),
                name: "PC".into(),
                connected: true,
                last_seen: 5,
                addresses: vec!["192.168.50.44:47820".into()],
            }],
        };
        let encoded = serde_json::to_string(&with_endpoints).unwrap();
        assert!(encoded.contains(r#""port":47820"#), "{encoded}");
        assert!(
            encoded.contains(r#""addresses":["192.168.50.10:47820","100.64.0.7:47820"]"#),
            "{encoded}"
        );
        assert!(
            encoded.contains(r#""addresses":["192.168.50.44:47820"]"#),
            "{encoded}"
        );
        assert_eq!(
            serde_json::from_str::<Message>(&encoded).unwrap(),
            with_endpoints
        );

        let endpoints = Message::Endpoints {
            addresses: vec!["100.64.0.7:47820".into()],
        };
        let encoded = serde_json::to_string(&endpoints).unwrap();
        assert_eq!(
            encoded,
            r#"{"t":"endpoints","addresses":["100.64.0.7:47820"]}"#
        );
        assert_eq!(serde_json::from_str::<Message>(&encoded).unwrap(), endpoints);
    }

    #[test]
    fn group_tag_differs_by_key_and_hides_it() {
        assert_ne!(group_tag(&[1; 32]), group_tag(&[2; 32]));
        assert_eq!(group_tag(&[1; 32]).len(), 16);
    }

    #[test]
    fn group_tag_matches_reference_value() {
        assert_eq!(group_tag(&[1; 32]), "22953167989813ac");
    }
}
