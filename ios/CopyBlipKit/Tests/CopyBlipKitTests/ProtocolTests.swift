@testable import CopyBlipKit
import Foundation
import Testing

@Test func clipIDsAcceptOnlyOneTo64LowercaseHexDigits() {
    for id in ["0", "0123456789abcdef", String(repeating: "a", count: 64)] {
        #expect(isValidClipID(id))
    }
    for id in ["", "A", "ａ", "ab\n", "../a", "/a", #"C:\a"#, String(repeating: "f", count: 65)] {
        #expect(!isValidClipID(id))
    }
}

@Test func groupTagMatchesDesktop() {
    // Same value as group_tag_matches_reference_value in desktop/src/protocol.rs.
    #expect(GroupKey(bytes: Data(repeating: 1, count: 32)).tag == "22953167989813ac")
}

@Test func pairingCodeRoundTripsAndRejectsBadInput() {
    let key = GroupKey(bytes: Data((0..<32).map { UInt8($0) }))
    #expect(GroupKey(pairingCode: key.pairingCode) == key)
    #expect(GroupKey(pairingCode: " " + key.pairingCode.uppercased() + "\n") == key)
    #expect(GroupKey(pairingCode: "abc") == nil)
    #expect(GroupKey(pairingCode: String(repeating: "zz", count: 32)) == nil)
}

@Test func imagesAndUnknownTypesDecodeLikeTheDesktop() throws {
    // Same JSON as images_travel_as_base64_and_unknown_types_are_tolerated in protocol.rs.
    let image = try JSONDecoder().decode(Message.self, from: Data(#"{"t":"image","id":"1","png":"AAEC/w=="}"#.utf8))
    #expect(image == .image(id: "1", png: Data([0, 1, 2, 255])))
    let future = try JSONDecoder().decode(Message.self, from: Data(#"{"t":"files","id":"2"}"#.utf8))
    #expect(future == .unknown)
}

@Test func messagesUseTheDesktopJSONShape() throws {
    let encoded = try JSONEncoder().encode(Message.latest)
    #expect(String(decoding: encoded, as: UTF8.self) == #"{"t":"latest"}"#)
    let clip = try JSONDecoder().decode(Message.self, from: Data(#"{"t":"clip","id":"a","text":"hi"}"#.utf8))
    #expect(clip == .clip(id: "a", text: "hi"))
}

@Test func clipsSayWhoCopiedThemLikeTheDesktop() throws {
    // Same JSON as origin_is_optional_and_round_trips in protocol.rs.
    let json = #"{"t":"clip","id":"1","text":"hi","from":{"device":"d","name":"Home Mac"}}"#
    let clip = try JSONDecoder().decode(Message.self, from: Data(json.utf8))
    #expect(clip == .clip(id: "1", text: "hi", from: Origin(device: "d", name: "Home Mac")))
    let again = try JSONDecoder().decode(Message.self, from: JSONEncoder().encode(clip))
    #expect(again == clip)
    // Older computers leave it out, and nothing is added when there's none.
    let old = try JSONDecoder().decode(Message.self, from: Data(#"{"t":"clip","id":"1","text":"hi"}"#.utf8))
    #expect(old == .clip(id: "1", text: "hi"))
    #expect(!String(decoding: try JSONEncoder().encode(old), as: UTF8.self).contains("from"))
    // A malformed one is dropped, not the clip.
    for bad in [#""from":5"#, #""from":{"device":"","name":"X"}"#, #""from":{"device":"d","name":" "}"#] {
        let message = try JSONDecoder().decode(Message.self, from: Data(#"{"t":"image","id":"1","png":"AA==",\#(bad)}"#.utf8))
        #expect(message == .image(id: "1", png: Data([0])), "\(bad)")
    }
}

private func session(key: GroupKey = GroupKey(bytes: Data(repeating: 7, count: 32))) throws -> (Sealer, Opener, Sealer, Opener) {
    let (ni, nr) = (Handshake.newNonce(), Handshake.newNonce())
    let (si, oi) = try Handshake.keys(group: key, ourNonce: ni, peerHello: Handshake.hello(nonce: nr), role: .initiator)
    let (sr, or) = try Handshake.keys(group: key, ourNonce: nr, peerHello: Handshake.hello(nonce: ni), role: .responder)
    return (si, oi, sr, or)
}

private func body(_ frame: Data) throws -> Data {
    let length = try Opener.frameLength(header: frame.prefix(4))
    #expect(length == frame.count - 4)
    return frame.dropFirst(4)
}

@Test func framesRoundTripAndRejectTamperingAndReplay() throws {
    var (initiator, _, _, responder) = try session()
    let frame = try body(initiator.seal(.clip(id: "1", text: "héllo 🌍")))
    var tampered = Data(frame)
    tampered[tampered.startIndex] ^= 1
    var copy = responder
    #expect(throws: ProtocolError.authenticationFailed) { try copy.open(tampered) }
    #expect(try responder.open(frame) == .clip(id: "1", text: "héllo 🌍"))
    #expect(throws: ProtocolError.authenticationFailed) { try responder.open(frame) }
}

@Test func binaryControlMessagesMatchDesktop() throws {
    let fixtures: [(String, Message)] = [
        (#"{"t":"hello","device":"a","name":"Mac","binary":true}"#, .hello(device: "a", name: "Mac", binary: true)),
        (#"{"t":"blob","id":"a","size":104857600}"#, .blob(id: "a", size: maxImage)),
        (#"{"t":"ack","id":"a"}"#, .ack(id: "a")),
        (#"{"t":"failed","id":"a"}"#, .failed(id: "a")),
        (#"{"t":"empty"}"#, .empty)
    ]
    for (json, message) in fixtures {
        #expect(try JSONDecoder().decode(Message.self, from: Data(json.utf8)) == message)
        #expect(try JSONDecoder().decode(Message.self, from: JSONEncoder().encode(message)) == message)
    }
    for size in [-1, 0, maxImage + 1] {
        let encoded = try JSONEncoder().encode(Message.blob(id: "a", size: size))
        #expect(throws: ProtocolError.badFrameLength(size)) { try JSONDecoder().decode(Message.self, from: encoded) }
    }
}

@Test func binaryChunksShareTheMessageCounter() throws {
    var (sender, _, _, receiver) = try session()
    let header = Message.blob(id: "a", size: 262145)
    #expect(try receiver.open(body(sender.seal(header))) == header)
    for bytes in [Data(repeating: 255, count: 262144), Data([0])] {
        let frame = try body(sender.sealBytes(bytes))
        #expect(frame.count == bytes.count + 16)
        #expect(try receiver.openBytes(frame) == bytes)
        #expect(throws: ProtocolError.authenticationFailed) { try receiver.openBytes(frame) }
    }
    #expect(try receiver.open(body(sender.seal(.ping))) == .ping)
}

@Test func ownFramesCannotBeReflected() throws {
    var (initiator, initiatorOpener, _, _) = try session()
    let frame = try body(initiator.seal(.ping))
    #expect(throws: ProtocolError.authenticationFailed) { try initiatorOpener.open(frame) }
}

@Test func nonCopyBlipPeerIsRejected() {
    #expect(throws: ProtocolError.notCopyBlip) {
        try Handshake.keys(group: GroupKey(bytes: Data(count: 32)), ourNonce: Handshake.newNonce(), peerHello: Data(count: 37), role: .initiator)
    }
}

@Test func invitesParseLinksAndBareCodes() {
    let group = GroupKey(bytes: Data(repeating: 7, count: 32))
    #expect(Invite("carryover://join?code=\(group.pairingCode)")?.group == group)
    // From before the rename.
    #expect(Invite("copyblip://join?code=\(group.pairingCode)")?.group == group)
    #expect(Invite(" \(group.pairingCode)\n")?.group == group)
    // Links from versions that had a relay still work.
    #expect(Invite("copyblip://join?code=\(group.pairingCode)&relay=https://relay.example.dev")?.group == group)
    #expect(Invite("copyblip://join?relay=https://relay.example.dev") == nil)
    #expect(Invite("https://example.com/join?code=\(group.pairingCode)") == nil)
}

@Test func invitePeersAreDedupedAndCappedLikeTheDesktop() {
    let group = GroupKey(bytes: Data(repeating: 7, count: 32))
    let repeated = Array(repeating: "&peer=100.64.0.2:47820", count: 3).joined()
    let many = (1...20).map { "&peer=192.168.1.\($0):47820" }.joined()
    let invite = Invite("carryover://join?code=\(group.pairingCode)\(repeated)&peer=8.8.8.8:47820\(many)")
    #expect(invite?.addresses.first == Address(host: "100.64.0.2", port: 47820))
    #expect(invite?.addresses.count == 16)
    #expect(Set(invite?.addresses ?? []).count == 16)
}

@Test func hellosCarryPresenceAndOlderHellosStillDecode() throws {
    let old = try JSONDecoder().decode(Message.self, from: Data(#"{"t":"hello","device":"a","name":"Mac"}"#.utf8))
    #expect(old == .hello(device: "a", name: "Mac"))
    // As desktop/src/protocol.rs writes it.
    let json = #"{"t":"hello","device":"a","name":"Mac","devices":[{"device":"b","name":"PC","connected":true,"last_seen":5}]}"#
    let hello = try JSONDecoder().decode(Message.self, from: Data(json.utf8))
    let pc = Presence(device: "b", name: "PC", connected: true, lastSeen: Date(timeIntervalSince1970: 5))
    #expect(hello == .hello(device: "a", name: "Mac", devices: [pc]))
    let update = try JSONDecoder().decode(Message.self, from: Data(#"{"t":"devices","devices":[]}"#.utf8))
    #expect(update == .devices([]))
}

@Test func seenMergesReportsFromSeveralComputers() {
    let early = Date(timeIntervalSince1970: 10), late = Date(timeIntervalSince1970: 20)
    let seen = Seen(reached: ["Mac"], reports: [
        [Presence(device: "pc", name: "PC", connected: false, lastSeen: early)],
        [Presence(device: "pc", name: "PC", connected: true, lastSeen: late)],
    ])
    #expect(seen.devices == [Presence(device: "pc", name: "PC", connected: true, lastSeen: late)])
    #expect(seen.isOnline("Mac") && seen.isOnline("PC") && !seen.isOnline("iPad"))
}

@Test func invitesRetainLocalConnectionHints() {
    let group = GroupKey(bytes: Data(repeating: 7, count: 32))
    let invite = Invite("carryover://join?code=\(group.pairingCode)&peer=192.168.50.117:47820&peer=10.0.0.8:47820")
    #expect(invite?.addresses == [Address(host: "192.168.50.117", port: 47820), Address(host: "10.0.0.8", port: 47820)])
    #expect(Invite(group.pairingCode)?.addresses == [])
    let unsafe = Invite("carryover://join?code=\(group.pairingCode)&peer=example.com:80&peer=8.8.8.8:47820&peer=192.168.1.2:0")
    #expect(unsafe?.addresses == [])
}

@Test func helloFrameLengthIsCappedBeforeAuthentication() throws {
    let header = { (length: Int) in withUnsafeBytes(of: UInt32(length).bigEndian) { Data($0) } }
    #expect(throws: ProtocolError.self) { try Opener.frameLength(header: header(maxHelloFrame + 1), limit: maxHelloFrame) }
    #expect(try Opener.frameLength(header: header(maxHelloFrame), limit: maxHelloFrame) == maxHelloFrame)
    #expect(try Opener.frameLength(header: header(maxHelloFrame + 1)) == maxHelloFrame + 1)
}
