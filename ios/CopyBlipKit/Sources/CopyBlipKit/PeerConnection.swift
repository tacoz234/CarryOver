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
    private(set) var binary = false
    private let progressLimit: Duration = .seconds(15)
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
            try await send(.hello(device: device, name: name, devices: devices, binary: true))
            // Nothing is shared until the peer proves it holds the group key.
            // Its first message must be its hello, as the desktop requires.
            guard case let .hello(peerDevice, peerName, devices, supportsBinary) = try await nextMessage(limit: maxHelloFrame),
                  isValidDeviceID(peerDevice) else {
                throw ProtocolError.unexpectedMessage
            }
            self.peerDevice = peerDevice
            self.peerName = clippedDeviceName(peerName)
            reported = Presence.fitting(devices)
            binary = supportsBinary
            if case let .hostPort(host, port)? = connection.currentPath?.remoteEndpoint {
                // Drops the interface suffix, e.g. "%en0", which is only valid on this connection.
                let name = "\(host)".split(separator: "%").first.map(String.init) ?? "\(host)"
                address = Address(host: name, port: port.rawValue)
            }
        }
    }

    public func send(_ message: Message) async throws {
        if case let .image(id, png, from) = message {
            guard (1...(binary ? maxImage : legacyMaxImage)).contains(png.count) else { throw SyncError.tooLarge }
            if binary {
                try await sendFrame(.blob(id: id, size: png.count, from: from))
                for offset in stride(from: png.startIndex, to: png.endIndex, by: chunkSize) {
                    guard var sealer else { throw ConnectionError.closed }
                    let frame = try sealer.sealBytes(png[offset..<min(offset + chunkSize, png.endIndex)])
                    self.sealer = sealer
                    try await write(frame)
                }
                return
            }
        }
        try await sendFrame(message)
    }

    private func sendFrame(_ message: Message) async throws {
        guard var sealer else { throw ConnectionError.closed }
        let frame = try sealer.seal(message)
        self.sealer = sealer
        try await write(frame)
    }

    /// Next message other than a keepalive ping. Device lists are kept in
    /// `reported` rather than returned. Gives up if none arrives within `wait`. With `pingsExtendWait`, only a
    /// silence that long, without even a ping, gives up.
    public func receive(limit: Int = maxFrame, wait: Duration = .seconds(15), legacySilence: Bool = false, pingsExtendWait: Bool = false) async throws -> Message {
        var deadline = ContinuousClock.now + wait
        while true {
            guard var opener else { throw ConnectionError.closed }
            let first: Data
            do {
                let remaining = deadline - ContinuousClock.now
                guard remaining > .zero else { throw ConnectionError.timedOut }
                first = try await withTimeout(remaining) { [self] in try await read(exactly: 1) }
            } catch ConnectionError.timedOut where legacySilence && !binary {
                return .empty
            }
            let header = try await readProgress(3)
            let length = try Opener.frameLength(header: first + header, limit: limit)
            let message = try opener.open(try await readProgress(length))
            self.opener = opener
            if pingsExtendWait { deadline = ContinuousClock.now + wait }
            switch message {
            case let .blob(id, size, from):
                guard binary, isValidClipID(id) else { throw ProtocolError.unexpectedMessage }
                var png = Data(capacity: min(size, 4 * 1024 * 1024))
                while png.count < size {
                    let expected = min(chunkSize, size - png.count)
                    let length = try Opener.frameLength(header: try await readProgress(4))
                    guard length == expected + tagLength else { throw ProtocolError.badFrameLength(length) }
                    let sealed = try await readProgress(length)
                    png.append(try opener.openBytes(sealed))
                }
                self.opener = opener
                return .image(id: id, png: png, from: from)
            case let .image(_, png, _) where !(1...legacyMaxImage).contains(png.count): throw SyncError.tooLarge
            case let .clip(_, text, _) where text.utf8.count > maxText: throw SyncError.tooLarge
            case .ping, .unknown: continue
            case let .devices(devices): reported = Presence.fitting(devices)
            default: return message
            }
        }
    }

    private func nextMessage(limit: Int) async throws -> Message {
        guard var opener else { throw ConnectionError.closed }
        let length = try Opener.frameLength(header: try await read(exactly: 4), limit: limit)
        let message = try opener.open(try await read(exactly: length))
        self.opener = opener
        return message
    }

    /// Sends anything queued, then closes.
    public func finish() async {
        try? await withTimeout(progressLimit) { [self] in
            await withTaskCancellationHandler {
                await flush()
            } onCancel: { [connection] in connection.cancel() }
        }
        close()
    }

    private func flush() async {
        try? await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, Error>) in
            connection.send(content: nil, contentContext: .finalMessage, isComplete: true, completion: .contentProcessed { error in
                if let error { done.resume(throwing: error) } else { done.resume() }
            })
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
        try await withTimeout(progressLimit) { [self] in
            try await withTaskCancellationHandler {
                try await sendData(data)
            } onCancel: { [connection] in connection.cancel() }
        }
    }

    private func sendData(_ data: Data) async throws {
        try await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, Error>) in
            connection.send(content: data, completion: .contentProcessed { error in
                if let error { done.resume(throwing: error) } else { done.resume() }
            })
        }
    }

    private func readProgress(_ count: Int) async throws -> Data {
        var result = Data(capacity: count)
        while result.count < count {
            let amount = min(chunkSize + tagLength, count - result.count)
            let part = try await withTimeout(progressLimit) { [self] in try await read(exactly: amount) }
            result.append(part)
        }
        return result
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
