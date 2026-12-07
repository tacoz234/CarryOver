// Wire protocol v1. Must match desktop/src/protocol.rs; see docs/protocol.md.
import CryptoKit
import Foundation

public func isValidClipID(_ id: String) -> Bool {
    let bytes = id.utf8
    return (1...64).contains(bytes.count) && bytes.allSatisfy {
        (UInt8(ascii: "0")...UInt8(ascii: "9")).contains($0)
            || (UInt8(ascii: "a")...UInt8(ascii: "f")).contains($0)
    }
}

/// A device a computer knows about, for showing who's online.
public struct Presence: Codable, Equatable, Sendable {
    public let device: String
    public let name: String
    /// Whether the computer that sent this is connected to it right now.
    public let connected: Bool
    /// When that computer last saw it connected.
    public let lastSeen: Date

    public init(device: String, name: String, connected: Bool, lastSeen: Date) {
        self.device = device
        self.name = name
        self.connected = connected
        self.lastSeen = lastSeen
    }

    private enum CodingKeys: String, CodingKey {
        case device, name, connected
        case lastSeen = "last_seen"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        device = try c.decode(String.self, forKey: .device)
        name = try c.decode(String.self, forKey: .name)
        connected = try c.decode(Bool.self, forKey: .connected)
        // Seconds since 1970, as computers send it. Kept in range, so a bad
        // value can't trap when it's sent on as a UInt64.
        lastSeen = Date(timeIntervalSince1970: Self.seconds(try c.decode(Double.self, forKey: .lastSeen)))
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(device, forKey: .device)
        try c.encode(name, forKey: .name)
        try c.encode(connected, forKey: .connected)
        try c.encode(UInt64(Self.seconds(lastSeen.timeIntervalSince1970)), forKey: .lastSeen)
    }

    /// Clamps to 1970 through 2106, which always fits the desktop's u64.
    static func seconds(_ value: Double) -> Double {
        value.isFinite ? min(max(0, value), Double(UInt32.max)) : 0
    }

    /// At most `maxKnownDevices`, keeping the first ones, with IDs no longer
    /// than `maxDeviceIDBytes` and names cut to `maxDeviceNameBytes`. Keeps a
    /// hello well under `maxHelloFrame`, however much peers reported.
    public static func fitting(_ devices: [Presence]) -> [Presence] {
        Array(devices.lazy.filter(\.hasValidID).map(\.clipped).prefix(maxKnownDevices))
    }

    var hasValidID: Bool { isValidDeviceID(device) }

    var clipped: Presence {
        Presence(device: device, name: clippedDeviceName(name), connected: connected, lastSeen: lastSeen)
    }
}

/// How many devices a hello lists. Matches the desktop's mDNS dialer cap.
public let maxKnownDevices = 64
/// Device IDs are UUIDs, so anything much longer isn't one.
public let maxDeviceIDBytes = 128
public let maxDeviceNameBytes = 256

public func isValidDeviceID(_ id: String) -> Bool {
    (1...maxDeviceIDBytes).contains(id.utf8.count)
}

/// Cuts `name` to at most `maxDeviceNameBytes` of UTF-8, on a character boundary.
public func clippedDeviceName(_ name: String) -> String {
    guard name.utf8.count > maxDeviceNameBytes else { return name }
    var result = ""
    var bytes = 0
    for character in name {
        bytes += character.utf8.count
        guard bytes <= maxDeviceNameBytes else { break }
        result.append(character)
    }
    return result
}

/// The device that copied a clip. Computers from 0.4.2 on pass it along with
/// the clip, so the right one gets the credit however the clip got here.
public struct Origin: Codable, Equatable, Sendable {
    public let device: String
    public let name: String

    public init(device: String, name: String) {
        self.device = device
        self.name = name
    }

    /// Nil unless well formed. Anyone in the group could say anything here,
    /// so it's only ever used as a label.
    var checked: Origin? {
        guard isValidDeviceID(device), !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        return Origin(device: device, name: clippedDeviceName(name))
    }
}

public enum Message: Equatable, Sendable {
    /// Each side lists the other devices it knows about.
    case hello(device: String, name: String, devices: [Presence] = [])
    /// `from` is who copied it. Versions before 0.4.2 leave it out.
    case clip(id: String, text: String, from: Origin? = nil)
    case image(id: String, png: Data, from: Origin? = nil)
    case latest
    /// A computer's devices changed while connected.
    case devices([Presence])
    case ping
    /// A message type from a newer version, skipped rather than ending the connection.
    case unknown
}

/// What a copy holds.
public enum Content: Equatable, Sendable {
    case text(String)
    /// PNG bytes.
    case image(Data)

    func message(id: String, from: Origin? = nil) -> Message {
        switch self {
        case let .text(text): .clip(id: id, text: text, from: from)
        case let .image(png): .image(id: id, png: png, from: from)
        }
    }

    var byteCount: Int {
        switch self {
        case let .text(text): text.utf8.count
        case let .image(png): png.count
        }
    }
}

extension Message: Codable {
    private enum Keys: String, CodingKey { case t, device, name, id, text, png, devices, from }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        switch try c.decode(String.self, forKey: .t) {
        case "hello":
            self = .hello(
                device: try c.decode(String.self, forKey: .device),
                name: try c.decode(String.self, forKey: .name),
                // Older computers leave it out.
                devices: try c.decodeIfPresent([Presence].self, forKey: .devices) ?? []
            )
        case "clip":
            self = .clip(id: try c.decode(String.self, forKey: .id), text: try c.decode(String.self, forKey: .text), from: Self.origin(c))
        case "image":
            // JSONDecoder reads Data as base64, matching the desktop.
            self = .image(id: try c.decode(String.self, forKey: .id), png: try c.decode(Data.self, forKey: .png), from: Self.origin(c))
        case "latest": self = .latest
        case "devices": self = .devices(try c.decode([Presence].self, forKey: .devices))
        case "ping": self = .ping
        default: self = .unknown
        }
    }

    /// A malformed `from` is dropped rather than losing the clip.
    private static func origin(_ c: KeyedDecodingContainer<Keys>) -> Origin? {
        ((try? c.decodeIfPresent(Origin.self, forKey: .from)) ?? nil)?.checked
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: Keys.self)
        switch self {
        case let .hello(device, name, devices):
            try c.encode("hello", forKey: .t)
            try c.encode(device, forKey: .device)
            try c.encode(name, forKey: .name)
            if !devices.isEmpty { try c.encode(devices, forKey: .devices) }
        case let .clip(id, text, from):
            try c.encode("clip", forKey: .t)
            try c.encode(id, forKey: .id)
            try c.encode(text, forKey: .text)
            try c.encodeIfPresent(from, forKey: .from)
        case let .image(id, png, from):
            try c.encode("image", forKey: .t)
            try c.encode(id, forKey: .id)
            try c.encode(png, forKey: .png)
            try c.encodeIfPresent(from, forKey: .from)
        case .latest: try c.encode("latest", forKey: .t)
        case let .devices(devices):
            try c.encode("devices", forKey: .t)
            try c.encode(devices, forKey: .devices)
        case .ping: try c.encode("ping", forKey: .t)
        case .unknown: throw EncodingError.invalidValue(self, .init(codingPath: [], debugDescription: "unknown messages can't be sent"))
        }
    }
}

public enum ProtocolError: Error, Equatable {
    case notCopyBlip
    case badFrameLength(Int)
    case authenticationFailed
    case unexpectedMessage
}

public struct GroupKey: Sendable, Equatable {
    public static let length = 32
    public let bytes: Data

    /// Accepts the hex code printed by `copyblip pairing-code`, ignoring spaces and dashes.
    public init?(pairingCode: String) {
        let hex = pairingCode.filter { !$0.isWhitespace && $0 != "-" }
        guard hex.count == Self.length * 2 else { return nil }
        var bytes = Data(capacity: Self.length)
        var index = hex.startIndex
        while index < hex.endIndex {
            let next = hex.index(index, offsetBy: 2)
            guard let byte = UInt8(hex[index..<next], radix: 16) else { return nil }
            bytes.append(byte)
            index = next
        }
        self.bytes = bytes
    }

    public init(bytes: Data) {
        precondition(bytes.count == Self.length)
        self.bytes = bytes
    }

    public var pairingCode: String { bytes.hex }

    /// Non-secret tag advertised over mDNS so devices can skip other groups.
    public var tag: String {
        let tag = HKDF<SHA256>.deriveKey(
            inputKeyMaterial: SymmetricKey(data: bytes),
            info: Data("copyblip v1 group tag".utf8),
            outputByteCount: 8
        )
        return tag.withUnsafeBytes { Data($0) }.hex
    }
}

public enum Role: Sendable { case initiator, responder }

public enum Handshake {
    static let magic = Data("CBLP".utf8) + [1]
    public static let helloLength = magic.count + 32

    public static func hello(nonce: Data) -> Data { magic + nonce }

    public static func newNonce() -> Data {
        Data((0..<32).map { _ in UInt8.random(in: .min ... .max) })
    }

    /// Derives one key per direction from both sides' random nonces.
    public static func keys(group: GroupKey, ourNonce: Data, peerHello: Data, role: Role) throws -> (Sealer, Opener) {
        guard peerHello.count == helloLength, peerHello.prefix(magic.count) == magic else {
            throw ProtocolError.notCopyBlip
        }
        let theirNonce = peerHello.suffix(32)
        let salt = role == .initiator ? ourNonce + theirNonce : theirNonce + ourNonce
        let okm = HKDF<SHA256>.deriveKey(
            inputKeyMaterial: SymmetricKey(data: group.bytes),
            salt: salt,
            info: Data("copyblip v1 session".utf8),
            outputByteCount: 64
        ).withUnsafeBytes { Data($0) }
        let toResponder = SymmetricKey(data: okm.prefix(32))
        let toInitiator = SymmetricKey(data: okm.suffix(32))
        return role == .initiator
            ? (Sealer(key: toResponder), Opener(key: toInitiator))
            : (Sealer(key: toInitiator), Opener(key: toResponder))
    }
}

/// Matches the desktop's limits. Leaves room for maxImage in base64, and
/// maxText after JSON escaping, which can grow text up to sixfold.
public let maxFrame = 24 * 1024 * 1024
/// Limit for the first frame, the peer's hello, which arrives before the peer
/// has proven it holds the group key. Matches the desktop.
public let maxHelloFrame = 256 * 1024
public let maxText = 1024 * 1024
public let maxImage = 16 * 1024 * 1024
private let tagLength = 16

private func nonce(_ counter: UInt64) -> ChaChaPoly.Nonce {
    var bytes = Data(count: 4)
    withUnsafeBytes(of: counter.bigEndian) { bytes.append(contentsOf: $0) }
    return try! ChaChaPoly.Nonce(data: bytes)
}

public struct Sealer: Sendable {
    let key: SymmetricKey
    var counter: UInt64 = 0

    /// Returns the length-prefixed frame ready to write.
    public mutating func seal(_ message: Message) throws -> Data {
        let box = try ChaChaPoly.seal(JSONEncoder().encode(message), using: key, nonce: nonce(counter))
        counter += 1
        let sealed = box.ciphertext + box.tag
        guard sealed.count <= maxFrame else { throw ProtocolError.badFrameLength(sealed.count) }
        var frame = Data()
        withUnsafeBytes(of: UInt32(sealed.count).bigEndian) { frame.append(contentsOf: $0) }
        return frame + sealed
    }
}

public struct Opener: Sendable {
    let key: SymmetricKey
    var counter: UInt64 = 0

    public static func frameLength(header: Data, limit: Int = maxFrame) throws -> Int {
        let length = Int(header.reduce(UInt32(0)) { $0 << 8 | UInt32($1) })
        guard header.count == 4, (tagLength...min(limit, maxFrame)).contains(length) else {
            throw ProtocolError.badFrameLength(length)
        }
        return length
    }

    public mutating func open(_ sealed: Data) throws -> Message {
        let box: ChaChaPoly.SealedBox
        do {
            box = try ChaChaPoly.SealedBox(
                nonce: nonce(counter),
                ciphertext: sealed.dropLast(tagLength),
                tag: sealed.suffix(tagLength)
            )
        } catch {
            throw ProtocolError.authenticationFailed
        }
        guard let plaintext = try? ChaChaPoly.open(box, using: key) else {
            throw ProtocolError.authenticationFailed
        }
        counter += 1
        return try JSONDecoder().decode(Message.self, from: plaintext)
    }
}

extension Data {
    var hex: String { map { String(format: "%02x", $0) }.joined() }
}
