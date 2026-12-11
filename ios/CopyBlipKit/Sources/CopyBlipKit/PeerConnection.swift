import Foundation
import Network

public enum ConnectionError: Error {
    case closed
    case timedOut
    /// The address isn't on this network, so nothing is sent to it.
    case notLocal
}

/// One authenticated connection to a desktop agent. The phone always dials.
public final class PeerConnection: @unchecked Sendable {
    private let connection: NWConnection
    private let queue = DispatchQueue(label: "copyblip.peer")
    private var sealer: Sealer?
    private var opener: Opener?
    public private(set) var peerName = ""
    /// The computer's device ID, from its hello.
    public private(set) var peerDevice = ""
    /// The devices the computer last said it knows about.
    public private(set) var reported: [Presence] = []
    /// The resolved address once connected, for dialing directly next time.
    public private(set) var address: Address?

    public init(endpoint: NWEndpoint) {
        connection = NWConnection(to: endpoint, using: .tcp)
    }

    /// Connects, handshakes and swaps hellos, telling the computer about
    /// `devices`. Gives up after `timeout`.
    public func open(group: GroupKey, device: String, name: String, devices: [Presence] = [], timeout: Duration = .seconds(4)) async throws {
        try await withTimeout(timeout) { [self] in
            try await waitUntilReady()
            // Bonjour answers can name any address. Only devices on this network
            // are sent anything, matching the desktop's discovery.
            if let path = connection.currentPath, !isLocalPeer(remote: path.remoteEndpoint, local: path.localEndpoint) {
                throw ConnectionError.notLocal
            }
            let nonce = Handshake.newNonce()
            try await write(Handshake.hello(nonce: nonce))
            let peerHello = try await read(exactly: Handshake.helloLength)
            (sealer, opener) = try Handshake.keys(group: group, ourNonce: nonce, peerHello: peerHello, role: .initiator)
            try await send(.hello(device: device, name: name, devices: devices))
            // Nothing is shared until the peer proves it holds the group key.
            // Its first message must be its hello, as the desktop requires.
            guard case let .hello(peerDevice, peerName, devices) = try await nextMessage(limit: maxHelloFrame),
                  isValidDeviceID(peerDevice) else {
                throw ProtocolError.unexpectedMessage
            }
            self.peerDevice = peerDevice
            self.peerName = clippedDeviceName(peerName)
            reported = Presence.fitting(devices)
            if case let .hostPort(host, port)? = connection.currentPath?.remoteEndpoint {
                // Drops the interface suffix, e.g. "%en0", which is only valid on this connection.
                let name = "\(host)".split(separator: "%").first.map(String.init) ?? "\(host)"
                address = Address(host: name, port: port.rawValue)
            }
        }
    }

    public func send(_ message: Message) async throws {
        guard var sealer else { throw ConnectionError.closed }
        let frame = try sealer.seal(message)
        self.sealer = sealer
        try await write(frame)
    }

    /// Next message other than a keepalive ping. Device lists are kept in
    /// `reported` rather than returned.
    /// Frames longer than `limit` end the connection, and so does no message
    /// at all starting, not even a ping, for `idle`.
    public func receive(limit: Int = maxFrame, idle: Duration? = nil) async throws -> Message {
        while true {
            let message = try await nextMessage(limit: limit, idle: idle)
            switch message {
            case .ping, .unknown: continue
            case let .devices(devices): reported = Presence.fitting(devices)
            default: return message
            }
        }
    }

    private func nextMessage(limit: Int, idle: Duration? = nil) async throws -> Message {
        guard var opener else { throw ConnectionError.closed }
        let header = if let idle {
            try await withTimeout(idle) { [self] in try await read(exactly: 4) }
        } else {
            try await read(exactly: 4)
        }
        let length = try Opener.frameLength(header: header, limit: limit)
        // Once a message starts, a large image gets as long as sending one
        // does, about 4 Mbps at the slowest, rather than the idle limit.
        let body = if let idle {
            try await withTimeout(max(idle, .seconds(30 + length / 500_000))) { [self] in try await read(exactly: length) }
        } else {
            try await read(exactly: length)
        }
        let message = try opener.open(body)
        self.opener = opener
        return message
    }

    /// Sends anything queued, then closes.
    /// Throws if the connection fails first, as then the computer may not
    /// have read everything.
    public func finish() async throws {
        defer { close() }
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, Error>) in
                connection.send(content: nil, contentContext: .finalMessage, isComplete: true, completion: .contentProcessed { error in
                    if let error { done.resume(throwing: error) } else { done.resume() }
                })
            }
            // Waits for the computer to hang up too. It only does once it has
            // read everything sent, so closing now can't cut a clip short, and
            // what it sent meanwhile is read, so closing doesn't reset the
            // connection under a clip it hasn't read yet.
            while try await drain() {}
        } onCancel: { [connection] in
            connection.cancel()
        }
    }

    /// Reads and drops whatever arrives. False once the peer has hung up.
    private func drain() async throws -> Bool {
        try await withCheckedThrowingContinuation { (done: CheckedContinuation<Bool, Error>) in
            connection.receive(minimumIncompleteLength: 1, maximumLength: 64 * 1024) { _, _, isComplete, error in
                if let error { done.resume(throwing: error) } else { done.resume(returning: !isComplete) }
            }
        }
    }

    public func close() {
        connection.cancel()
    }

    private func waitUntilReady() async throws {
        let ready = Outcome()
        connection.stateUpdateHandler = { state in
            switch state {
            case .ready: ready.settle(.success(()))
            case let .failed(error), let .waiting(error): ready.settle(.failure(error))
            case .cancelled: ready.settle(.failure(ConnectionError.closed))
            default: break
            }
        }
        try await withTaskCancellationHandler {
            connection.start(queue: queue)
            try await ready.value()
        } onCancel: { [connection] in
            // Settled here too: a connection cancelled before it started
            // never reports that it was.
            ready.settle(.failure(CancellationError()))
            connection.cancel()
        }
    }

    private func write(_ data: Data) async throws {
        // Cancelling the connection fails the send, so a stalled transfer
        // gives up when its sync times out instead of waiting forever.
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, Error>) in
                connection.send(content: data, completion: .contentProcessed { error in
                    if let error { done.resume(throwing: error) } else { done.resume() }
                })
            }
        } onCancel: { [connection] in
            connection.cancel()
        }
    }

    private func read(exactly count: Int) async throws -> Data {
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (done: CheckedContinuation<Data, Error>) in
                connection.receive(minimumIncompleteLength: count, maximumLength: count) { data, _, isComplete, error in
                    if let error {
                        done.resume(throwing: error)
                    } else if let data, data.count == count {
                        done.resume(returning: data)
                    } else {
                        done.resume(throwing: isComplete ? ConnectionError.closed : ProtocolError.notCopyBlip)
                    }
                }
            }
        } onCancel: { [connection] in
            connection.cancel()
        }
    }
}

/// Whether `remote` is on this device's network: a private, link-local or
/// loopback address, or an IPv6 address in the same /64 as `local`. Unknown
/// endpoints, which have no address to check, are allowed.
func isLocalPeer(remote: NWEndpoint?, local: NWEndpoint?) -> Bool {
    guard case let .hostPort(host, _)? = remote else { return true }
    switch host {
    case let .ipv4(ip):
        return isLocalIPv4(Array(ip.rawValue))
    case let .ipv6(ip):
        if let mapped = ip.asIPv4 { return isLocalIPv4(Array(mapped.rawValue)) }
        let bytes = Array(ip.rawValue)
        if ip.isLoopback || ip.isLinkLocal || bytes[0] & 0xfe == 0xfc { return true }
        guard case let .hostPort(.ipv6(own), _)? = local else { return false }
        return Array(own.rawValue).prefix(8) == bytes.prefix(8)
    case .name:
        return true
    @unknown default:
        return true
    }
}

private func isLocalIPv4(_ b: [UInt8]) -> Bool {
    b[0] == 127 || isSharedRangeIPv4(b)
}

/// Private, link-local, or `100.64.0.0/10`, which Tailscale and other mesh
/// VPNs assign. Bonjour doesn't cross those VPNs, so an invite's address may
/// be the only way to reach a computer on another network.
func isSharedRangeIPv4(_ b: [UInt8]) -> Bool {
    b[0] == 10 || (b[0] == 172 && (16...31).contains(b[1]))
        || (b[0] == 192 && b[1] == 168) || (b[0] == 169 && b[1] == 254)
        || (b[0] == 100 && (64...127).contains(b[1]))
}

/// Runs `body`, cancelling it if it takes longer than `limit`.
func withTimeout<T: Sendable>(_ limit: Duration, _ body: @escaping @Sendable () async throws -> T) async throws -> T {
    try await withThrowingTaskGroup(of: T.self) { group in
        group.addTask { try await body() }
        group.addTask {
            try await Task.sleep(for: limit)
            throw ConnectionError.timedOut
        }
        defer { group.cancelAll() }
        return try await group.next()!
    }
}

/// The first result reported, for a caller that may start waiting before or
/// after it arrives. Later results are ignored.
final class Outcome: @unchecked Sendable {
    private let lock = NSLock()
    private var result: Result<Void, Error>?
    private var waiting: CheckedContinuation<Void, Error>?

    func settle(_ outcome: Result<Void, Error>) {
        lock.lock()
        guard result == nil else { lock.unlock(); return }
        result = outcome
        let waiter = waiting
        waiting = nil
        lock.unlock()
        waiter?.resume(with: outcome)
    }

    func value() async throws {
        try await withCheckedThrowingContinuation { (waiter: CheckedContinuation<Void, Error>) in
            lock.lock()
            if let result {
                lock.unlock()
                waiter.resume(with: result)
            } else {
                waiting = waiter
                lock.unlock()
            }
        }
    }
}
