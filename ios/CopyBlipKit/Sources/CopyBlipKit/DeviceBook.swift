import Foundation

public let maxForgottenDevices = 128

/// A device this iPhone or iPad has synced with or heard about from peers.
public struct KnownDevice: Codable, Hashable, Identifiable, Sendable {
    /// As the device reports it, such as coles-Mac-Mini.local.
    public var name: String
    public var lastSeen: Date
    /// Its device ID, which computers need to add it to their lists.
    /// Missing from lists saved by older versions until it's seen again.
    public var device: String?
    /// The highest raw timestamp peers reported for this device, kept so
    /// slight forward clock skew on a peer doesn't resurrect it after removal.
    public var reportedLastSeen: Date?

    public var id: String { device ?? name }

    public init(name: String, lastSeen: Date, device: String?, reportedLastSeen: Date? = nil) {
        self.name = name
        self.lastSeen = lastSeen
        self.device = device
        self.reportedLastSeen = reportedLastSeen
    }
}

/// Tracks known devices and locally removed tombstones so stale peer gossip
/// doesn't bring back devices the user removed.
public struct DeviceBook: Equatable, Sendable {
    public var devices: [KnownDevice]
    /// Keyed by `KnownDevice.id` (device ID, or legacy name), mapped to the
    /// Unix second when the device was forgotten.
    public var forgotten: [String: UInt64]

    public init(devices: [KnownDevice] = [], forgotten: [String: UInt64] = [:]) {
        self.devices = Self.boundedDevices(devices)
        self.forgotten = Self.boundedForgotten(forgotten)
    }

    /// The devices this device knows about, as told to computers.
    public var presence: [Presence] {
        devices.compactMap { item in
            item.device.map { Presence(device: $0, name: item.name, connected: false, lastSeen: item.lastSeen) }
        }
    }

    public mutating func forget(at offsets: IndexSet, now: Date = Date()) {
        let nowSeconds = Self.unixSeconds(now)
        for index in offsets where devices.indices.contains(index) {
            let removed = devices[index]
            // Only tombstone concrete device IDs so removing a legacy
            // name-only entry can never hide a real device with the same name.
            if let id = removed.device {
                let seen = Self.unixSeconds(removed.lastSeen)
                let reported = removed.reportedLastSeen.map(Self.unixSeconds) ?? 0
                forgotten[id] = max(nowSeconds, max(seen, reported))
            }
        }
        forgotten = Self.boundedForgotten(forgotten)
        for index in offsets.sorted(by: >) where devices.indices.contains(index) {
            devices.remove(at: index)
        }
    }

    public mutating func recordDirect(_ peers: [(device: String?, name: String)], now: Date = Date()) {
        for peer in peers {
            clearForgotten(device: peer.device)
            if let index = Self.matchingIndex(in: devices, device: peer.device, name: peer.name) {
                let resolvedID = peer.device ?? devices[index].device
                devices.remove(at: index)
                devices.insert(KnownDevice(name: peer.name, lastSeen: now, device: resolvedID), at: 0)
            } else {
                devices.insert(KnownDevice(name: peer.name, lastSeen: now, device: peer.device), at: 0)
            }
        }
        if devices.count > maxKnownDevices { devices = Self.boundedDevices(devices) }
    }

    /// Merges what was seen in a sync and returns the set of online device IDs.
    @discardableResult
    public mutating func merge(seen: Seen, ownDevice: String, now: Date = Date()) -> Set<String> {
        let others = seen.devices.filter { $0.device != ownDevice }
        let reachedPeers: [(device: String?, name: String)] = if !seen.reachedDevices.isEmpty {
            seen.reachedDevices.map { (device: $0.key, name: $0.value) }
        } else {
            seen.reached.map { (device: seen.reachedIDs[$0], name: $0) }
        }
        let reachedOnline = seen.reachedDevices.isEmpty
            ? seen.reached.map { seen.reachedIDs[$0] ?? $0 }
            : Array(seen.reachedDevices.keys)

        var merged = devices
        for peer in reachedPeers {
            clearForgotten(device: peer.device)
            if let index = Self.matchingIndex(in: merged, device: peer.device, name: peer.name) {
                let resolvedID = peer.device ?? merged[index].device
                merged[index] = KnownDevice(name: peer.name, lastSeen: now, device: resolvedID)
            } else {
                merged.append(KnownDevice(name: peer.name, lastSeen: now, device: peer.device))
            }
        }
        for report in others {
            if let forgottenAt = forgotten[report.device] {
                if !report.connected && Self.unixSeconds(report.lastSeen) <= forgottenAt {
                    continue
                }
                clearForgotten(device: report.device)
            }
            // A date in the future would keep a device at the front for good.
            let lastSeen = report.connected ? now : min(report.lastSeen, now)
            if let index = Self.matchingIndex(in: merged, device: report.device, name: report.name) {
                if lastSeen >= merged[index].lastSeen {
                    merged[index].name = report.name
                }
                merged[index].lastSeen = max(merged[index].lastSeen, lastSeen)
                merged[index].device = merged[index].device ?? report.device
                if !report.connected {
                    let previous = merged[index].reportedLastSeen ?? .distantPast
                    merged[index].reportedLastSeen = max(previous, report.lastSeen)
                }
            } else {
                merged.append(KnownDevice(
                    name: report.name,
                    lastSeen: lastSeen,
                    device: report.device,
                    reportedLastSeen: report.connected ? nil : report.lastSeen
                ))
            }
        }
        merged.sort { $0.lastSeen > $1.lastSeen }
        devices = Self.boundedDevices(merged)
        return Set(reachedOnline + others.filter(\.connected).map(\.device))
    }

    private mutating func clearForgotten(device: String?) {
        if let device { forgotten.removeValue(forKey: device) }
    }

    /// Matches by device ID when both sides have one, falling back to name
    /// for legacy entries that lack an ID.
    static func matchingIndex(in devices: [KnownDevice], device: String?, name: String) -> Int? {
        if let device, let exact = devices.firstIndex(where: { $0.device == device }) {
            return exact
        }
        return devices.firstIndex { existing in
            (existing.device == nil || device == nil) && existing.name == name
        }
    }

    /// Most recent first, at most as many as a hello can list, and with names
    /// cut to size. Lists saved by older versions may be longer.
    public static func boundedDevices(_ devices: [KnownDevice]) -> [KnownDevice] {
        devices.prefix(maxKnownDevices).map { device in
            var device = device
            device.name = clippedDeviceName(device.name)
            return device
        }
    }

    public static func boundedForgotten(_ forgotten: [String: UInt64]) -> [String: UInt64] {
        guard forgotten.count > maxForgottenDevices else { return forgotten }
        let kept = forgotten.sorted { $0.value > $1.value }.prefix(maxForgottenDevices)
        return Dictionary(uniqueKeysWithValues: kept.map { ($0.key, $0.value) })
    }

    static func unixSeconds(_ date: Date) -> UInt64 {
        UInt64(Presence.seconds(date.timeIntervalSince1970))
    }
}
