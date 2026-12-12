@testable import CopyBlipKit
import Foundation
import Testing

@Test func forgottenDeviceIgnoresStaleGossipWithoutAffectingSameNamePeer() {
    let base = Date(timeIntervalSince1970: 1_800_000_000)
    var book = DeviceBook()

    // Two distinct Linux IDs share the same hostname; the stale one even has a
    // peer timestamp two hours ahead (large forward clock skew).
    let initial = Seen(
        reached: ["Mac"],
        reports: [[
            Presence(device: "new-linux", name: "cole-linux", connected: true, lastSeen: base),
            Presence(device: "old-linux", name: "cole-linux", connected: false, lastSeen: base.addingTimeInterval(7200)),
        ]],
        reachedDevices: ["mac-1": "Mac"]
    )
    _ = book.merge(seen: initial, ownDevice: "phone-1", now: base)
    #expect(Set(book.devices.compactMap(\.device)) == ["mac-1", "new-linux", "old-linux"])

    // User swipes to remove old-linux.
    let oldIndex = book.devices.firstIndex { $0.device == "old-linux" }!
    book.forget(at: IndexSet(integer: oldIndex), now: base)
    #expect(Set(book.devices.compactMap(\.device)) == ["mac-1", "new-linux"])
    #expect(book.forgotten["old-linux"] == UInt64(base.timeIntervalSince1970) + 7200)

    // Next sync: Mac still gossips old-linux offline; it stays gone, while new-linux stays.
    let online = book.merge(seen: initial, ownDevice: "phone-1", now: base.addingTimeInterval(60))
    #expect(Set(book.devices.compactMap(\.device)) == ["mac-1", "new-linux"])
    #expect(online == ["mac-1", "new-linux"])
    #expect(book.forgotten["old-linux"] != nil)
}

@Test func removingLegacyNameOnlyEntryDoesNotHideRealSameNameDevice() {
    let base = Date(timeIntervalSince1970: 1_800_000_000)
    var book = DeviceBook(devices: [
        KnownDevice(name: "cole-linux", lastSeen: base.addingTimeInterval(-60), device: nil),
    ])
    book.forget(at: IndexSet(integer: 0), now: base)
    #expect(book.devices.isEmpty)
    #expect(book.forgotten.isEmpty)

    let report = Seen(
        reached: ["Mac"],
        reports: [[Presence(device: "real-linux", name: "cole-linux", connected: false, lastSeen: base.addingTimeInterval(-30))]],
        reachedDevices: ["mac-1": "Mac"]
    )
    _ = book.merge(seen: report, ownDevice: "phone-1", now: base.addingTimeInterval(10))
    #expect(book.devices.contains { $0.device == "real-linux" })
}

@Test func forgottenDeviceReappearsWhenItSyncsAgain() {
    let base = Date(timeIntervalSince1970: 1_800_000_000)
    var book = DeviceBook(devices: [
        KnownDevice(name: "cole-linux", lastSeen: base.addingTimeInterval(-60), device: "old-linux"),
    ])
    book.forget(at: IndexSet(integer: 0), now: base)
    #expect(book.devices.isEmpty)

    // 1. Reported connected through a peer brings it back and clears the tombstone.
    let viaPeer = Seen(
        reached: ["Mac"],
        reports: [[Presence(device: "old-linux", name: "cole-linux", connected: true, lastSeen: base.addingTimeInterval(-10))]],
        reachedDevices: ["mac-1": "Mac"]
    )
    let online = book.merge(seen: viaPeer, ownDevice: "phone-1", now: base.addingTimeInterval(10))
    #expect(book.devices.contains { $0.device == "old-linux" })
    #expect(online.contains("old-linux"))
    #expect(book.forgotten["old-linux"] == nil)

    // 2. Forget again, then a newer offline report brings it back.
    let idx = book.devices.firstIndex { $0.device == "old-linux" }!
    book.forget(at: IndexSet(integer: idx), now: base.addingTimeInterval(20))
    let newerOffline = Seen(
        reached: ["Mac"],
        reports: [[Presence(device: "old-linux", name: "cole-linux", connected: false, lastSeen: base.addingTimeInterval(90))]],
        reachedDevices: ["mac-1": "Mac"]
    )
    _ = book.merge(seen: newerOffline, ownDevice: "phone-1", now: base.addingTimeInterval(100))
    #expect(book.devices.contains { $0.device == "old-linux" })
    #expect(book.forgotten["old-linux"] == nil)

    // 3. Forget again, then a direct connection always brings it back.
    let idx2 = book.devices.firstIndex { $0.device == "old-linux" }!
    book.forget(at: IndexSet(integer: idx2), now: base.addingTimeInterval(120))
    book.recordDirect([(device: "old-linux", name: "cole-linux")], now: base.addingTimeInterval(121))
    #expect(book.devices.contains { $0.device == "old-linux" })
    #expect(book.forgotten["old-linux"] == nil)
}

@Test func legacyDeviceJsonDecodesAndForgottenMapIsBounded() throws {
    // Saved by earlier app versions without `reportedLastSeen`.
    let legacy = Data(#"[{"name":"cole-linux","lastSeen":100,"device":"abc"}]"#.utf8)
    let decoded = try JSONDecoder().decode([KnownDevice].self, from: legacy)
    #expect(decoded.count == 1)
    #expect(decoded[0].device == "abc")
    #expect(decoded[0].reportedLastSeen == nil)

    var many: [String: UInt64] = [:]
    for i in 0..<(maxForgottenDevices + 25) {
        many["d-\(i)"] = UInt64(i)
    }
    let book = DeviceBook(forgotten: many)
    #expect(book.forgotten.count == maxForgottenDevices)
    #expect(book.forgotten["d-0"] == nil)
    #expect(book.forgotten["d-\(maxForgottenDevices + 24)"] != nil)
}
