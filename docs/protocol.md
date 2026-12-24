# Protocol v1

Devices in a group share a 32-byte group key. The pairing code is that key in hex.

## Discovery

mDNS service `_copyblip._tcp.local.` with TXT records:

- `device`: random device ID
- `group`: first 8 bytes of `HKDF-SHA256(ikm = key, no salt, info = "copyblip v1 group tag")`, in hex. Not secret, it only lets devices skip other groups.

The default port is TCP 47820.

## Handshake

Each side sends `"CBLP" 0x01` followed by 32 random bytes, then reads the same from the peer.

```
okm = HKDF-SHA256(ikm = key, salt = initiator_random || responder_random,
                  info = "copyblip v1 session", length = 64)
initiator -> responder key = okm[0..32]
responder -> initiator key = okm[32..64]
```

## Frames

```
u32 big-endian ciphertext length (16 to 24 MiB)
ChaCha20-Poly1305 ciphertext and tag
```

The nonce is 4 zero bytes followed by a big-endian `u64` frame counter, which starts at 0 for each direction. There's no associated data. A frame that fails authentication ends the connection.

Each side's first frame, its `hello`, may be at most 256 KiB, since it's read before the sender has proven it holds the key. A longer length ends the connection before the frame is read. Later frames may be up to 24 MiB. A computer drops new incoming connections while 32 others are still waiting for a `hello`, and gives each connection 5 seconds in total to finish the nonce exchange and both `hello` frames.

## Messages

The plaintext of each frame is one JSON object:

```json
{"t":"hello","device":"<id>","name":"<display name>","devices":[<presence>, ...]}
{"t":"clip","id":"<random hex>","text":"<up to 1 MiB>","from":<origin>}
{"t":"image","id":"<random hex>","png":"<base64 PNG, up to 16 MiB>","from":<origin>}
{"t":"latest"}
{"t":"devices","devices":[<presence>, ...]}
{"t":"ping"}
```

An origin is `{"device":"<id>","name":"<display name>"}`: the device that copied the clip. The device that copies it sets it, and computers pass it on unchanged, so every device credits the right one, including the iPhone when it fetches the latest clip from a computer that only forwarded it. Versions before 0.4.2 leave it out and drop it when forwarding. A clip without one, or with a malformed one, is credited to the device that sent it.

A presence is `{"device":"<id>","name":"<display name>","connected":true,"last_seen":<unix seconds>}`: a device the sender knows about, whether the sender is connected to it now, and when it last was.

Devices skip message types and fields they don't recognize, so newer versions can add them without breaking older ones.

Each side's first frame is `hello`. Nothing else is sent until the peer's `hello` authenticates, which proves it holds the key.

## Binary transfers

The `blob` header uses the same clip ID rules and optional `from` origin as `image`.

When both authenticated hellos include `"binary":true`, send images as a JSON `{"t":"blob","id":"<id>","size":123}` frame followed immediately by the declared number of PNG bytes. Each 262144-byte chunk (or shorter final remainder) is its own authenticated frame using the same directional counter. Do not interleave messages. Reject sizes outside 1 through 104857600 bytes, wrong chunk lengths, and failed authentication. Never apply partial data. Platform decoded-image limits still apply.

On negotiated connections, desktops reply to incoming copies with `{"t":"ack","id":"<id>"}` after successful application or deduplication, or `{"t":"failed","id":"<id>"}` on rejection. This confirms one desktop, not delivery to forwarded peers. If either hello omits the flag, retain the legacy 16 MiB Base64 image format and omit acknowledgements.

## Sync rules

- A clip ID contains 1 to 64 lowercase ASCII hexadecimal digits (`0–9`, `a–f`). Devices generate 32-digit IDs and drop any `clip` or `image` with an invalid ID before applying or forwarding it.
- A `clip` or `image` with an ID that's already been seen is dropped. Otherwise it's applied and forwarded to other connections. If the content is already on the clipboard, it isn't rewritten, but it's still forwarded: a device that was away when the content first went around may be reachable only through this one.
- When a copy holds both text and an image, only the text is sent.
- Empty text isn't sent, and a `clip` with empty text is rejected.
- The most recent clip to arrive wins. Device clocks aren't used, so a wrong clock can't block a device.
- Nothing is sent on startup or connect, only after a new copy.
- `latest` requests the most recent clip with its original ID. If none exists, negotiated peers reply with `{"t":"empty"}`; legacy peers stay silent.
- Computers send their known devices in `hello`, and send `devices` to every connection whenever one of their own connections starts or ends. A device counts as online if it's connected directly, or if a directly connected computer reports it as connected. Only direct reports count, so peers can't keep a departed device online by repeating each other. The iPhone sends the devices it knows about in its `hello`, all marked not connected, so a computer that joined through the iPhone learns the rest of the group even while they're off.
- Pings go out after 15 seconds of silence, and a connection is dropped after 45 seconds without a frame.

## Invite links

`carryover://join?code=<pairing code>`. Devices also accept `copyblip://`, from before the app was renamed, and ignore other parameters, such as the `relay` that older versions added. `carryover invite` shows this as a QR code, and the iPhone app opens it after asking.

## Known limits

- The group key is long-lived, so there's no forward secrecy: anyone who later gets the key can decrypt recorded traffic.
- A single device can't be removed from a group. Start a new group instead.

## Local addresses in invites

Desktop invites include optional repeated `peer=<IPv4>:<port>` query items alongside the group code. Only private, link-local, or `100.64.0.0/10` IPv4 addresses and nonzero ports are accepted. The `100.64.0.0/10` shared range is what Tailscale and other mesh VPNs assign; mDNS doesn't cross those VPNs, so a computer on a different network may have no other way to reach the group. The desktop app accepts these, and so does the iPhone app from 0.4.2. A device lists its own current addresses first, then the addresses it was itself invited with, up to 16 in total. The joining device keeps these as direct connection candidates and tries them alongside Bonjour. Each connection still completes the encrypted group handshake before sharing any clipboard data. Older apps ignore these extra query items, and old invites and bare codes still use Bonjour. Hosts regenerate their local addresses when displaying an invite; if DHCP changes addresses and discovery is blocked, scan a fresh invite.
