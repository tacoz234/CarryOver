import Foundation
import Network

public struct Received: Equatable, Sendable {
    public let id: String
    public let content: Content
    /// Who copied it.
    public let from: String
    public let fromDevice: String?
    /// The computer that sent it here, which may not be the one that copied it.
    public let via: String
    public let viaDevice: String?

    init(id: String, content: Content, from: String, fromDevice: String? = nil, via: String? = nil, viaDevice: String? = nil) {
        self.id = id
        self.content = content
        self.from = from
        self.fromDevice = fromDevice
        self.via = via ?? from
        self.viaDevice = via == nil ? fromDevice : viaDevice
    }

    /// The clip in `message`, if it's one, held to the same limits as
    /// sending. Invite links are never taken in, as on the desktop.
    init?(_ message: Message, from peer: PeerConnection) {
        switch message {
        case let .clip(id, text, origin) where isValidClipID(id) && text.utf8.count <= maxText && !isInviteLink(text):
            self.init(id: id, content: .text(text), origin: origin, peer: peer)
        case let .image(id, png, origin) where isValidClipID(id) && png.count <= maxImage:
            self.init(id: id, content: .image(png), origin: origin, peer: peer)
        default:
            return nil
        }
    }

    /// Credits `origin` when the computer said who copied it. Computers before
    /// 0.4.2 don't, so the best guess is the one that answered.
    init(id: String, content: Content, origin: Origin?, peer: PeerConnection) {
        self.init(
            id: id, content: content,
            from: origin?.name ?? peer.peerName, fromDevice: origin?.device ?? peer.peerDevice,
            via: peer.peerName, viaDevice: peer.peerDevice
        )
    }
}

public struct Sent: Equatable, Sendable {
    public let id: String
    public let to: [String]
    public let seen: Seen
}

/// Who answered a sync, and what they said about the rest of the group.
public struct Seen: Equatable, Sendable {
    /// Names of the computers this iPhone reached.
    public let reached: [String]
    /// The devices those computers know about, one entry each. Connected if
    /// any of them is connected to it.
    public let devices: [Presence]
    /// Device IDs of the computers reached, by name.
    public let reachedIDs: [String: String]
    /// Names of the computers reached, by device ID.
    public let reachedDevices: [String: String]

    init(reached: [String], reports: [[Presence]], reachedIDs: [String: String] = [:], reachedDevices: [String: String] = [:]) {
        self.reached = reached
        self.reachedIDs = reachedIDs
        self.reachedDevices = reachedDevices
        var merged: [String: Presence] = [:]
        for report in reports.joined() {
            guard let existing = merged[report.device] else {
                merged[report.device] = report
                continue
            }
            merged[report.device] = Presence(
                device: report.device,
                name: report.lastSeen > existing.lastSeen ? report.name : existing.name,
                connected: existing.connected || report.connected,
                lastSeen: max(existing.lastSeen, report.lastSeen)
            )
        }
        devices = merged.values.sorted { $0.name < $1.name }
    }

    init<T>(_ reached: [SyncClient.Reached<T>]) {
        self.init(
            reached: reached.map(\.name),
            reports: reached.map(\.reported),
            reachedIDs: Dictionary(reached.map { ($0.name, $0.device) }, uniquingKeysWith: { first, _ in first }),
            reachedDevices: Dictionary(reached.map { ($0.device, $0.name) }, uniquingKeysWith: { first, _ in first })
        )
    }

    /// Whether `name` answered, or is connected to a computer that did.
    public func isOnline(_ name: String) -> Bool {
        reached.contains(name) || devices.contains { $0.name == name && $0.connected }
    }
}

/// A device address that worked, so the next sync can skip discovery.
public struct Address: Codable, Hashable, Sendable {
    public let host: String
    public let port: UInt16

    public init(host: String, port: UInt16) {
        self.host = host
        self.port = port
    }

    /// Invites only carry IPv4 LAN or mesh VPN endpoints, never public servers or URLs.
    public init?(inviteEndpoint: String) {
        let parts = inviteEndpoint.split(separator: ":", omittingEmptySubsequences: false)
        guard parts.count == 2, let port = UInt16(parts[1]), port > 0,
              let ip = IPv4Address(String(parts[0])) else { return nil }
        guard isSharedRangeIPv4(Array(ip.rawValue)) else { return nil }
        self.init(host: String(parts[0]), port: port)
    }

    var endpoint: NWEndpoint? {
        NWEndpoint.Port(rawValue: port).map { .hostPort(host: NWEndpoint.Host(host), port: $0) }
    }
}

/// What the app does when opened: push one clip out, or pull the latest one in.
public struct SyncClient: Sendable {
    public typealias EndpointSource = @Sendable () async -> [NWEndpoint]

    let group: GroupKey
    let device: String
    let name: String
    let remembered: [Address]
    /// The devices this iPhone knows about, told to each computer it reaches
    /// so a computer that joined through the iPhone learns the whole group.
    let known: [Presence]
    let endpoints: EndpointSource

    /// `remembered` holds addresses that worked last time, tried before
    /// searching the network.
    public init(
        group: GroupKey,
        device: String,
        name: String,
        remembered: [Address] = [],
        known: [Presence] = [],
        endpoints: EndpointSource? = nil
    ) {
        self.group = group
        self.device = device
        self.name = name
        self.remembered = remembered
        self.known = Presence.fitting(known)
        self.endpoints = endpoints ?? { await Discovery.find(group: group) }
    }

    /// Proves a device in the group is reachable without sending or fetching
    /// clipboard contents. Used to check pairing independently from syncing.
    public func connect() async throws -> (Seen, [Address]) {
        let reached = try await reach { peer in
            await peer.finish()
            return true
        }
        return (Seen(reached), reached.compactMap(\.address))
    }

    /// Sends `content` to every device reached. Also returns the addresses that worked.
    public func send(_ content: Content) async throws -> (Sent, [Address]) {
        if case let .image(bytes) = content, bytes.isEmpty { throw SyncError.tooLarge }
        let limit = if case .image = content { maxImage } else { maxText }
        guard content.byteCount <= limit else { throw SyncError.tooLarge }
        if case let .text(text) = content, isInviteLink(text) { throw SyncError.inviteLink }
        let id = Data((0..<16).map { _ in UInt8.random(in: .min ... .max) }).hex
        // Every device gets the same ID, so they apply it once even though it
        // arrives from more than one direction.
        let clip = content.message(id: id, from: Origin(device: device, name: clippedDeviceName(name)))
        let reached = try await reach { peer in
            try await peer.send(clip)
            if peer.binary {
                try await withTimeout(.seconds(30)) { () async throws -> Void in
                    while true {
                        switch try await peer.receive() {
                        case .ack(let received) where received == id: return
                        case .failed(let received) where received == id: throw SyncError.transferFailed
                        case .clip, .image, .ack, .failed: continue
                        default: throw SyncError.transferFailed
                        }
                    }
                }
            }
            await peer.finish()
            return true
        }
        let seen = Seen(reached)
        return (Sent(id: id, to: reached.map(\.name), seen: seen), reached.compactMap(\.address))
    }

    /// The most recent clip any device has, or nil if none has copied anything
    /// yet. Also returns the addresses that worked, and who's online.
    public func latest(wait: Duration = .seconds(2)) async throws -> (Received?, [Address], Seen) {
        let reached = try await reach(stopWhen: { $0 != nil }, isEmpty: { $0 == nil }) { peer -> Received? in
            try await peer.send(.latest)
            let reply = try await peer.receive(wait: wait, legacySilence: true)
            if case .empty = reply { return nil }
            guard let received = Received(reply, from: peer) else { throw SyncError.transferFailed }
            return received
        }
        // Devices in a group hold the same latest clip, so the first answer
        // will do. Since 0.4.2 it says who copied it.
        let seen = Seen(reached)
        return (reached.lazy.compactMap(\.value).first, reached.compactMap(\.address), seen)
    }

    /// Stays connected to every computer it can reach until cancelled, and
    /// calls `onClip` with each one's latest clip, then with every clip they
    /// pass on as it's copied. For while the app is open, so a copy shows up
    /// without opening the app again. Reconnects when a connection drops.
    public func watch(_ onClip: @escaping @Sendable (Received) async -> Void) async {
        var delay = Duration.seconds(2)
        while !Task.isCancelled {
            let started = ContinuousClock.now
            let peers = await openEach()
            if !peers.isEmpty {
                await withTaskGroup(of: Void.self) { listening in
                    for peer in peers {
                        listening.addTask { await listen(to: peer, onClip) }
                    }
                    // Reconnecting to all of them, rather than only the one
                    // that dropped, also picks up a computer that came back.
                    await listening.next()
                    listening.cancelAll()
                }
            }
            if ContinuousClock.now - started > .seconds(60) { delay = .seconds(2) }
            try? await Task.sleep(for: delay)
            delay = min(delay * 2, .seconds(30))
        }
    }

    /// One connection to each computer reached, at a remembered address or
    /// found on the network.
    private func openEach() async -> [PeerConnection] {
        async let searched = endpoints()
        var peers = await open(remembered.compactMap(\.endpoint), timeout: .milliseconds(1500))
        let found = await searched
        let reached = Set(peers.map(\.peerDevice))
        peers += await open(found.filter { endpoint in
            guard case let .service(name, _, _, _) = endpoint else { return true }
            return !reached.contains(name)
        }, timeout: .seconds(4))
        if Task.isCancelled {
            peers.forEach { $0.close() }
            return []
        }
        // A computer can answer at more than one address.
        var devices = Set<String>()
        return peers.filter { peer in
            if devices.insert(peer.peerDevice).inserted { return true }
            peer.close()
            return false
        }
    }

    private func open(_ targets: [NWEndpoint], timeout: Duration) async -> [PeerConnection] {
        await withTaskGroup(of: PeerConnection?.self) { opening in
            for target in targets {
                opening.addTask { [self] in
                    let peer = PeerConnection(endpoint: target)
                    do {
                        try await peer.open(group: group, device: device, name: name, devices: known, timeout: timeout)
                        return peer
                    } catch {
                        peer.close()
                        return nil
                    }
                }
            }
            var opened: [PeerConnection] = []
            for await peer in opening {
                if let peer { opened.append(peer) }
            }
            return opened
        }
    }

    /// Returns once the connection fails or goes quiet.
    private func listen(to peer: PeerConnection, _ onClip: @escaping @Sendable (Received) async -> Void) async {
        defer { peer.close() }
        await withThrowingTaskGroup(of: Void.self) { tasks in
            // The only task that sends, since two at once could reuse a nonce.
            tasks.addTask {
                // Catches up on anything copied before this connected.
                try await withTimeout(.seconds(10)) { try await peer.send(.latest) }
                while true {
                    // The computer drops a connection that's quiet for 45 seconds.
                    try await Task.sleep(for: .seconds(15))
                    try await withTimeout(.seconds(10)) { try await peer.send(.ping) }
                }
            }
            tasks.addTask {
                while true {
                    // The computer pings every 15 seconds, so a longer silence
                    // means it's gone, as when it sleeps or Wi-Fi changes.
                    let message = try await peer.receive(wait: .seconds(45), pingsExtendWait: true)
                    if let clip = Received(message, from: peer) { await onClip(clip) }
                }
            }
            _ = try? await tasks.next()
            tasks.cancelAll()
        }
    }

    struct Reached<T: Sendable>: Sendable {
        let value: T
        let name: String
        let device: String
        let address: Address?
        let reported: [Presence]
    }

    struct Attempt<T: Sendable>: Sendable {
        var reached: [Reached<T>] = []
        /// From addresses remembered or carried in an invite. One of these may
        /// now belong to someone else's computer, as on another Wi-Fi network.
        var rememberedFailures: [Error] = []
        /// From computers Bonjour found advertising this group's tag.
        var discoveredFailures: [Error] = []
        var foundAny = false
    }

    /// Runs `body` against each device: remembered addresses right away, and
    /// every other computer the search finds.
    func reach<T: Sendable>(
        stopWhen: @escaping @Sendable (T) -> Bool = { _ in false },
        isEmpty: (T) -> Bool = { _ in false },
        _ body: @escaping @Sendable (PeerConnection) async throws -> T
    ) async throws -> [Reached<T>] {
        let combined = await direct(stopWhen: stopWhen, body)
        if combined.reached.allSatisfy({ isEmpty($0.value) }),
           let failure = (combined.discoveredFailures + combined.rememberedFailures).compactMap({ $0 as? SyncError }).first {
            throw failure
        }
        if !combined.reached.isEmpty {
            // A computer reached twice, at a remembered address and through
            // Bonjour or on two networks, counts once.
            var devices = Set<String>()
            return combined.reached.filter { devices.insert($0.device).inserted }
        }
        let rejected = { (failures: [Error]) in failures.contains { ($0 as? ProtocolError) == .authenticationFailed } }
        if rejected(combined.discoveredFailures) { throw SyncError.wrongCode }
        if rejected(combined.rememberedFailures) { throw SyncError.rejectedAtSavedAddress }
        throw combined.foundAny ? SyncError.unreachable : SyncError.noDevices
    }

    private func direct<T: Sendable>(
        stopWhen: @escaping @Sendable (T) -> Bool,
        _ body: @escaping @Sendable (PeerConnection) async throws -> T
    ) async -> Attempt<T> {
        // The search runs alongside the remembered addresses, never instead of
        // them. Otherwise a computer that missed one sync, as when it was
        // restarting, would be left out of every sync after it.
        async let searched = endpoints()
        var attempt = Attempt<T>()
        var rejected = Set<String>()
        if !remembered.isEmpty {
            // Short timeout, because a stale address shouldn't delay the search.
            let targets = remembered.compactMap(\.endpoint)
            (attempt.reached, attempt.rememberedFailures, rejected) = await each(targets, timeout: .milliseconds(1500), stopWhen: stopWhen, body)
            attempt.foundAny = !attempt.reached.isEmpty
            // Fetching needs only one answer. Returning cancels the search.
            if Task.isCancelled || attempt.reached.contains(where: { stopWhen($0.value) }) { return attempt }
        }
        let found = await searched
        // Bonjour names each computer by its device ID, so ones already
        // reached at a remembered address aren't connected to twice.
        let reachedDevices = Set(attempt.reached.map(\.device)).union(rejected)
        let fresh = found.filter { endpoint in
            guard case let .service(name, _, _, _) = endpoint else { return true }
            return !reachedDevices.contains(name)
        }
        let (reached, failed, _) = await each(fresh, timeout: .seconds(4), stopWhen: stopWhen, body)
        attempt.reached += reached
        attempt.discoveredFailures += failed
        attempt.foundAny = attempt.foundAny || !found.isEmpty
        return attempt
    }

    private func each<T: Sendable>(
        _ targets: [NWEndpoint],
        timeout: Duration,
        stopWhen: @escaping @Sendable (T) -> Bool,
        _ body: @escaping @Sendable (PeerConnection) async throws -> T
    ) async -> ([Reached<T>], [Error], Set<String>) {
        await withTaskGroup(of: (Result<Reached<T>, Error>, String?).self) { tasks in
            for target in targets {
                tasks.addTask { [self] in
                    let peer = PeerConnection(endpoint: target)
                    defer { peer.close() }
                    do {
                        try await peer.open(group: group, device: device, name: name, devices: known, timeout: timeout)
                        let value: T
                        do {
                            value = try await body(peer)
                        } catch let error as SyncError {
                            return (.failure(error), peer.peerDevice)
                        } catch {
                            throw SyncError.transferFailed
                        }
                        return (.success(Reached(value: value, name: peer.peerName, device: peer.peerDevice, address: peer.address, reported: peer.reported)), nil)
                    } catch {
                        return (.failure(error), nil)
                    }
                }
            }
            var reached: [Reached<T>] = []
            var failed: [Error] = []
            var rejected = Set<String>()
            for await (result, device) in tasks {
                if let device { rejected.insert(device) }
                switch result {
                case let .success(value):
                    reached.append(value)
                    if stopWhen(value.value) {
                        tasks.cancelAll()
                        return (reached, failed, rejected)
                    }
                case let .failure(error):
                    failed.append(error)
                }
            }
            return (reached, failed, rejected)
        }
    }
}

public enum SyncError: Error, Equatable {
    case noDevices
    case unreachable
    case wrongCode
    /// Only a remembered address refused the group. It may be another
    /// computer now, or this computer may have started a new group.
    case rejectedAtSavedAddress
    case tooLarge
    case transferFailed
    /// Invite links hold the group key, so they aren't sent.
    case inviteLink
}
