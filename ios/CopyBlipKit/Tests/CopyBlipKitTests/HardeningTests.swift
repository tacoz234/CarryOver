@testable import CopyBlipKit
import Foundation
import Network
import Testing

/// A desktop stand-in on localhost. Answers each connection's handshake, then
/// sends `replies` whatever the phone says.
private final class FakeDesktop: @unchecked Sendable {
    let listener: NWListener
    let port: UInt16

    /// `hangsUp: false` never reads past the handshake or closes, like a
    /// computer that stopped responding partway through.
    /// `closesRightAway` hangs up as soon as the replies are sent.
    init(group: GroupKey, replies: [Message], hangsUp: Bool = true, closesRightAway: Bool = false) async throws {
        listener = try NWListener(using: .tcp, on: .any)
        listener.newConnectionHandler = { connection in
            connection.start(queue: .global())
            Task { try? await Self.serve(connection, group: group, replies: replies, hangsUp: hangsUp, closesRightAway: closesRightAway) }
        }
        let ready = Outcome()
        listener.stateUpdateHandler = { state in
            switch state {
            case .ready: ready.settle(.success(()))
            case let .failed(error): ready.settle(.failure(error))
            default: break
            }
        }
        listener.start(queue: .global())
        try await ready.value()
        port = listener.port!.rawValue
    }

    deinit { listener.cancel() }

    var endpoint: NWEndpoint { .hostPort(host: "127.0.0.1", port: NWEndpoint.Port(rawValue: port)!) }

    private static func serve(_ connection: NWConnection, group: GroupKey, replies: [Message], hangsUp: Bool, closesRightAway: Bool) async throws {
        let theirs = try await receive(connection, Handshake.helloLength)
        let nonce = Handshake.newNonce()
        try await send(connection, Handshake.hello(nonce: nonce))
        var (sealer, _) = try Handshake.keys(group: group, ourNonce: nonce, peerHello: theirs, role: .responder)
        for reply in replies { try await send(connection, try sealer.seal(reply)) }
        if closesRightAway {
            try await Task.sleep(for: .milliseconds(200))
            connection.cancel()
            return
        }
        guard hangsUp else { return }
        // Held open until the phone hangs up.
        while await drain(connection) {}
        connection.cancel()
    }

    private static func receive(_ connection: NWConnection, _ count: Int) async throws -> Data {
        try await withCheckedThrowingContinuation { done in
            connection.receive(minimumIncompleteLength: count, maximumLength: count) { data, _, _, error in
                if let data, data.count == count { done.resume(returning: data) } else { done.resume(throwing: error ?? ConnectionError.closed) }
            }
        }
    }

    private static func drain(_ connection: NWConnection) async -> Bool {
        await withCheckedContinuation { done in
            connection.receive(minimumIncompleteLength: 1, maximumLength: 65536) { data, _, isComplete, error in
                done.resume(returning: error == nil && !isComplete && data != nil)
            }
        }
    }

    private static func send(_ connection: NWConnection, _ data: Data) async throws {
        try await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, Error>) in
            connection.send(content: data, completion: .contentProcessed { error in
                if let error { done.resume(throwing: error) } else { done.resume() }
            })
        }
    }
}

private let group = GroupKey(bytes: Data(repeating: 3, count: 32))
private let desktopHello = Message.hello(device: "desktop-1", name: "Mac")

private func phone(found: [NWEndpoint] = [], remembered: [Address] = []) -> SyncClient {
    SyncClient(group: group, device: "test-phone", name: "Test iPad", remembered: remembered, endpoints: { found })
}

@Test func theFirstMessageMustBeTheHello() async throws {
    let strict = try await FakeDesktop(group: group, replies: [.ping, desktopHello])
    await #expect(throws: SyncError.unreachable) { try await phone(found: [strict.endpoint]).connect() }
    let normal = try await FakeDesktop(group: group, replies: [desktopHello])
    let (seen, _) = try await phone(found: [normal.endpoint]).connect()
    #expect(seen.reached == ["Mac"])
}

@Test func receivedClipsAreHeldToTheSendingLimits() async throws {
    let cases: [(Message, Bool)] = [
        (.clip(id: "ab", text: "hello"), true),
        (.clip(id: "ab", text: String(repeating: "a", count: maxText + 1)), false),
        (.image(id: "ab", png: Data(count: maxImage + 1)), false),
        (.clip(id: "ab", text: "carryover://join?code=00"), false),
    ]
    for (reply, accepted) in cases {
        let desktop = try await FakeDesktop(group: group, replies: [desktopHello, reply])
        let (received, _, _) = try await phone(found: [desktop.endpoint]).latest()
        #expect((received != nil) == accepted)
    }
}

@Test func onlyAComputerFoundOnTheNetworkCanSayTheCodeIsWrong() async throws {
    let other = try await FakeDesktop(group: GroupKey(bytes: Data(repeating: 4, count: 32)), replies: [desktopHello])
    await #expect(throws: SyncError.wrongCode) { try await phone(found: [other.endpoint]).connect() }
    let saved = Address(host: "127.0.0.1", port: other.port)
    await #expect(throws: SyncError.rejectedAtSavedAddress) { try await phone(remembered: [saved]).connect() }
}

@Test func hostileHellosAreTrimmed() async throws {
    // Under the first-frame limit, but past every per-device limit.
    let long = String(repeating: "x", count: 300)
    let reports = (0..<500).map { Presence(device: "d\($0)", name: long, connected: false, lastSeen: .now) }
        + [Presence(device: long, name: "Bad ID", connected: true, lastSeen: .now)]
    let desktop = try await FakeDesktop(group: group, replies: [.hello(device: "desktop-1", name: long, devices: reports)])
    let (seen, _) = try await phone(found: [desktop.endpoint]).connect()
    #expect(seen.devices.count == maxKnownDevices)
    #expect(seen.devices.allSatisfy { $0.name.utf8.count <= maxDeviceNameBytes && $0.device != long })
    #expect(seen.reached.allSatisfy { $0.utf8.count <= maxDeviceNameBytes })
    let unnamed = try await FakeDesktop(group: group, replies: [.hello(device: long, name: "Mac")])
    await #expect(throws: SyncError.unreachable) { try await phone(found: [unnamed.endpoint]).connect() }
}

/// A computer that stops reading, before or after the clip, holds a send
/// until it's cancelled, and the send then fails rather than counting it.
@Test(arguments: [Content.text("hello"), .image(Data(count: maxImage))])
func aStalledSendGivesUpWhenCancelled(content: Content) async throws {
    let stuck = try await FakeDesktop(group: group, replies: [desktopHello], hangsUp: false)
    let client = phone(found: [stuck.endpoint])
    let sending = Task { try await client.send(content) }
    try await Task.sleep(for: .seconds(1))
    let cancelled = ContinuousClock.now
    sending.cancel()
    let result = await sending.result
    #expect(ContinuousClock.now - cancelled < .seconds(2))
    #expect(throws: (any Error).self) { try result.get() }
}

@Test func sendingWaitsForTheComputerToHangUp() async throws {
    let desktop = try await FakeDesktop(group: group, replies: [desktopHello])
    let (sent, _) = try await phone(found: [desktop.endpoint]).send(.text("hello"))
    #expect(sent.to == ["Mac"])
}

@Test func outOfRangeLastSeenNeverTraps() throws {
    for value in ["1e300", "-5", "18446744073709551616", "1.5"] {
        let json = #"{"device":"a","name":"PC","connected":false,"last_seen":\#(value)}"#
        let presence = try JSONDecoder().decode(Presence.self, from: Data(json.utf8))
        _ = try JSONEncoder().encode(Message.hello(device: "p", name: "Phone", devices: [presence]))
    }
    // Dates saved before this check, from any source, still encode.
    let saved = Presence(device: "a", name: "PC", connected: false, lastSeen: .distantFuture)
    _ = try JSONEncoder().encode(saved)
}

@Test func theLargestHelloFitsTheFirstFrameLimit() throws {
    // Control characters grow sixfold when JSON escapes them.
    let name = String(repeating: "\u{1}", count: 10_000)
    let known = (0..<1000).map { Presence(device: String(repeating: "f", count: maxDeviceIDBytes - 4) + String(format: "%04d", $0), name: name, connected: true, lastSeen: .now) }
    var (sealer, _) = try Handshake.keys(group: group, ourNonce: Handshake.newNonce(), peerHello: Handshake.hello(nonce: Handshake.newNonce()), role: .initiator)
    let frame = try sealer.seal(.hello(device: UUID().uuidString, name: clippedDeviceName(name), devices: Presence.fitting(known)))
    #expect(frame.count - 4 <= maxHelloFrame)
}

@Test func deviceNamesAreCutOnCharacterBoundaries() {
    let name = String(repeating: "🌍", count: 100)
    let clipped = clippedDeviceName(name)
    #expect(clipped.utf8.count <= maxDeviceNameBytes && clipped.allSatisfy { $0 == "🌍" })
    #expect(clippedDeviceName("Mac") == "Mac")
}

@Test func inviteLinksAreRecognizedLikeTheDesktop() {
    for link in ["carryover://join?code=abc", "  COPYBLIP://join?code=abc\n"] { #expect(isInviteLink(link)) }
    for text in ["hello", "see carryover://join?code=abc", "carryover://joint"] { #expect(!isInviteLink(text)) }
}

@Test func invitesCarryLANAndMeshVPNAddressesOnly() {
    // Matches the desktop's check in config.rs.
    for endpoint in ["192.168.1.5:47820", "10.0.0.2:1", "169.254.1.1:47820", "100.64.0.2:47820", "100.127.255.255:47820"] {
        #expect(Address(inviteEndpoint: endpoint) != nil, "\(endpoint)")
    }
    for endpoint in ["8.8.8.8:47820", "100.63.255.255:47820", "100.128.0.0:47820", "127.0.0.1:47820", "192.168.1.5:0", "192.168.1.5", "example.com:47820"] {
        #expect(Address(inviteEndpoint: endpoint) == nil, "\(endpoint)")
    }
}

@Test func onlyLocalAddressesAreDialed() {
    func at(_ host: String) -> NWEndpoint { .hostPort(host: NWEndpoint.Host(host), port: 47820) }
    for host in ["192.168.1.5", "10.0.0.2", "172.20.10.3", "169.254.1.1", "100.64.0.1", "100.127.255.254", "127.0.0.1", "fe80::1", "fd7a:115c:a1e0::1", "fd12::5", "::1", "::ffff:192.168.1.5"] {
        #expect(isLocalPeer(remote: at(host), local: at("192.168.1.2")), "\(host)")
    }
    for host in ["8.8.8.8", "100.63.255.255", "100.128.0.1", "2001:db8:1::5", "::ffff:8.8.8.8"] {
        #expect(!isLocalPeer(remote: at(host), local: at("192.168.1.2")), "\(host)")
    }
    // A global IPv6 address on the same network, which Bonjour often returns.
    #expect(isLocalPeer(remote: at("2001:db8:0:1::5"), local: at("2001:db8:0:1::9")))
    #expect(!isLocalPeer(remote: at("2001:db8:0:2::5"), local: at("2001:db8:0:1::9")))
}

@Test func inviteLinksAreNeverSent() async throws {
    let desktop = try await FakeDesktop(group: group, replies: [desktopHello])
    await #expect(throws: SyncError.inviteLink) {
        try await phone(found: [desktop.endpoint]).send(.text(" carryover://join?code=\(group.pairingCode)\n"))
    }
}

private actor Clips {
    var ids: [String] = []
    func add(_ id: String) { ids.append(id) }
}

/// Watching passes on clips a computer sends, held to the same limits as
/// fetching, connects once to a computer at two addresses, and stops when
/// cancelled.
@Test func watchingPassesOnClipsUntilCancelled() async throws {
    let desktop = try await FakeDesktop(group: group, replies: [
        desktopHello,
        .clip(id: "aa", text: "first"),
        .clip(id: "bb", text: "carryover://join?code=00"),
        .clip(id: "cc", text: "second"),
    ])
    let saved = Address(host: "127.0.0.1", port: desktop.port)
    let client = phone(found: [desktop.endpoint], remembered: [saved])
    let clips = Clips()
    let watching = Task { await client.watch { await clips.add($0.id) } }
    let deadline = ContinuousClock.now + .seconds(10)
    while await clips.ids.count < 2, ContinuousClock.now < deadline {
        try await Task.sleep(for: .milliseconds(50))
    }
    // Long enough for a second connection's clips to arrive, if there were one.
    try await Task.sleep(for: .seconds(1))
    #expect(await clips.ids == ["aa", "cc"])
    let cancelled = ContinuousClock.now
    watching.cancel()
    await watching.value
    #expect(ContinuousClock.now - cancelled < .seconds(2))
}

/// A computer that drops the connection is connected to again.
@Test func watchingReconnects() async throws {
    let desktop = try await FakeDesktop(group: group, replies: [desktopHello, .clip(id: "aa", text: "hi")], closesRightAway: true)
    let clips = Clips()
    let client = phone(found: [desktop.endpoint])
    let watching = Task { await client.watch { await clips.add($0.id) } }
    let deadline = ContinuousClock.now + .seconds(10)
    while await clips.ids.count < 2, ContinuousClock.now < deadline {
        try await Task.sleep(for: .milliseconds(50))
    }
    watching.cancel()
    await watching.value
    #expect(await clips.ids == ["aa", "aa"])
}
