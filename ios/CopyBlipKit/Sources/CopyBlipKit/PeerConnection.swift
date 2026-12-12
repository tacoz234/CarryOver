import Foundation
import Network

public enum ConnectionError: Error {
    case closed
    case timedOut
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
            let nonce = Handshake.newNonce()
            try await write(Handshake.hello(nonce: nonce))
            let peerHello = try await read(exactly: Handshake.helloLength)
            (sealer, opener) = try Handshake.keys(group: group, ourNonce: nonce, peerHello: peerHello, role: .initiator)
            try await send(.hello(device: device, name: name, devices: devices, binary: true))
            // Nothing is shared until the peer proves it holds the group key.
            guard case let .hello(peerDevice, peerName, devices, supportsBinary) = try await receive() else {
                throw ProtocolError.unexpectedMessage
            }
            self.peerDevice = peerDevice
            binary = supportsBinary
            self.peerName = peerName
            reported = devices
            if case let .hostPort(host, port)? = connection.currentPath?.remoteEndpoint {
                // Drops the interface suffix, e.g. "%en0", which is only valid on this connection.
                let name = "\(host)".split(separator: "%").first.map(String.init) ?? "\(host)"
                address = Address(host: name, port: port.rawValue)
            }
        }
    }

    public func send(_ message: Message) async throws {
        if case let .image(id, png) = message {
            guard (1...(binary ? maxImage : legacyMaxImage)).contains(png.count) else { throw SyncError.tooLarge }
            if binary {
                try await sendFrame(.blob(id: id, size: png.count))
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
    /// `reported` rather than returned.
    public func receive(wait: Duration = .seconds(15), legacySilence: Bool = false) async throws -> Message {
        let deadline = ContinuousClock.now + wait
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
            let length = try Opener.frameLength(header: first + header)
            let message = try opener.open(try await readProgress(length))
            self.opener = opener
            switch message {
            case let .blob(id, size):
                guard binary else { throw ProtocolError.unexpectedMessage }
                var png = Data(capacity: min(size, 4 * 1024 * 1024))
                while png.count < size {
                    let expected = min(chunkSize, size - png.count)
                    let length = try Opener.frameLength(header: try await readProgress(4))
                    guard length == expected + tagLength else { throw ProtocolError.badFrameLength(length) }
                    let sealed = try await readProgress(length)
                    png.append(try opener.openBytes(sealed))
                }
                self.opener = opener
                return .image(id: id, png: png)
            case let .image(_, png) where !(1...legacyMaxImage).contains(png.count): throw SyncError.tooLarge
            case let .clip(_, text) where text.utf8.count > maxText: throw SyncError.tooLarge
            case .ping, .unknown: continue
            case let .devices(devices): reported = devices
            default: return message
            }
        }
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
        let once = Once()
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (ready: CheckedContinuation<Void, Error>) in
                connection.stateUpdateHandler = { state in
                    switch state {
                    case .ready: once.run { ready.resume() }
                    case let .failed(error), let .waiting(error): once.run { ready.resume(throwing: error) }
                    case .cancelled: once.run { ready.resume(throwing: ConnectionError.closed) }
                    default: break
                    }
                }
                connection.start(queue: queue)
            }
        } onCancel: { [connection] in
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

/// Guards a continuation that several callbacks may try to resume.
final class Once: @unchecked Sendable {
    private let lock = NSLock()
    private var done = false

    func run(_ action: () -> Void) {
        lock.lock()
        let first = !done
        done = true
        lock.unlock()
        if first { action() }
    }
}
