import CopyBlipKit
import ImageIO
import Observation
import Security
import UIKit
import UniformTypeIdentifiers
import os

private let log = Logger(subsystem: "com.coledeterman.CopyBlip", category: "sync")

/// The name of the device this app is running on, for user-facing copy.
@MainActor
enum DeviceKind {
    static var name: String { UIDevice.current.userInterfaceIdiom == .pad ? "iPad" : "iPhone" }
    /// The SF Symbol for this device.
    static var symbol: String { UIDevice.current.userInterfaceIdiom == .pad ? "ipad" : "iphone" }
}

@MainActor
@Observable
final class SyncModel {
    enum Status: Equatable {
        case idle
        case working(String)
        /// `devices` holds the IDs of the devices reached, for the tiles' badges.
        case sent(Preview, to: [String], devices: Set<String>)
        case received(Preview, from: String, device: String)
        case upToDate
        case failed(String)
    }

    enum Preview: Equatable {
        case text(String)
        case image(UIImage)
    }

    /// A device this iPhone has synced with, for the device grid.
    typealias Device = KnownDevice

    /// A clip this iPhone sent or received, for the Recent list.
    struct HistoryItem: Codable, Identifiable, Equatable {
        enum Direction: String, Codable { case sent, received }
        let id: String
        let date: Date
        let direction: Direction
        let peers: [String]
        /// Nil for images, which are saved as files named after the ID.
        let text: String?
    }

    private(set) var pasteCheck = PasteAccessCheck.notChecked
    private(set) var localConnectionVerified = false
    private(set) var verifyingGroupConnection = false
    /// Prevent a check's system alert from starting an automatic sync.
    private var checkingPaste = false
    /// Watching stops while it's open, so a clip arriving can't change the
    /// clipboard under its paste check.
    var permissionChecklistVisible = false {
        didSet { permissionChecklistVisible ? stopWatching() : startWatching() }
    }
    private(set) var status = Status.idle
    private(set) var group: GroupKey?
    var showingSetup = false
    private(set) var needsOnboarding = false

    /// Most recently seen first.
    private(set) var devices: [Device] = [] {
        didSet { defaults.set(try? JSONEncoder().encode(devices), forKey: "devices") }
    }

    /// Locally removed devices, so stale peer gossip doesn't re-add them.
    private var forgotten: [String: UInt64] = [:] {
        didSet {
            if forgotten.isEmpty {
                defaults.removeObject(forKey: "forgottenDevices")
            } else {
                defaults.set(try? JSONEncoder().encode(forgotten), forKey: "forgottenDevices")
            }
        }
    }

    /// Devices that answered the last sync, or are connected to a computer
    /// that did. Nil until a sync has finished, since it isn't known yet.
    private(set) var online: Set<String>?

    /// Newest first, up to `historyLimit`.
    private(set) var history: [HistoryItem] = [] {
        didSet { try? JSONEncoder().encode(history).write(to: Self.historyIndex, options: .atomic) }
    }

    private static let historyLimit = 20
    private static let historyFolder: URL = {
        var folder = URL.applicationSupportDirectory.appending(path: "History", directoryHint: .isDirectory)
        try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        // Clips stay on this device rather than going to iCloud or computer backups.
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? folder.setResourceValues(values)
        return folder
    }()
    private static var historyIndex: URL { historyFolder.appending(path: "history.json") }
    private static func imageFile(_ id: String) -> URL? {
        guard isValidClipID(id) else { return nil }
        return historyFolder.appending(path: "\(id).png")
    }
    /// Decoded once, since full-size images can be several megabytes.
    @ObservationIgnored private var thumbnails: [String: UIImage] = [:]
    private var running: Task<Void, Never>?
    /// Tells apart overlapping calls to `run`, so only the last one clears `running`.
    private var runCount = 0
    /// Bumped when the group changes or is left, so a sync started for the old
    /// group can't change what's shown for the new one.
    private var generation = 0
    /// System alerts, including the paste prompt, make the app inactive and then
    /// active again. Only a real open, from launch or the background, should sync.
    private var syncedSinceOpen = false

    private let defaults = UserDefaults.standard
    private let device: String

    init() {
        #if DEBUG
        // Keychain items survive uninstalling. Used explicitly by device tests
        // after reinstalling to exercise the first-run wizard with no pairing.
        if ProcessInfo.processInfo.arguments.contains("--reset-pairing-for-testing") {
            Keychain.delete()
            precondition(Keychain.load() == nil, "Couldn't clear the saved pairing for testing")
        }
        #endif
        let loadedGroup = Keychain.load().flatMap { GroupKey(bytes: $0) as GroupKey? }
        if let saved = Keychain.loadDeviceID(), isValidDeviceID(saved) {
            device = saved
        } else if loadedGroup != nil, let migrated = defaults.string(forKey: "device"), isValidDeviceID(migrated) {
            // In-place upgrade on the same device: preserve its existing ID in
            // Keychain so future uninstall/reinstall keeps the same identity,
            // while a backup restored to a new phone (where ThisDeviceOnly
            // Keychain items are absent) gets a fresh ID.
            device = migrated
            _ = Keychain.saveDeviceID(migrated)
        } else {
            let generated = UUID().uuidString.lowercased()
            if Keychain.saveDeviceID(generated) {
                device = generated
            } else if let fallback = defaults.string(forKey: "device"), isValidDeviceID(fallback) {
                device = fallback
            } else {
                device = generated
            }
        }
        defaults.set(device, forKey: "device")
        group = loadedGroup
        needsOnboarding = group == nil || defaults.bool(forKey: "onboardingPending")
        // Left by versions that could sync away from home.
        defaults.removeObject(forKey: "manualAddresses")
        defaults.removeObject(forKey: "relay")
        let savedDevices = defaults.data(forKey: "devices")
            .flatMap { try? JSONDecoder().decode([Device].self, from: $0) } ?? []
        let savedForgotten = defaults.data(forKey: "forgottenDevices")
            .flatMap { try? JSONDecoder().decode([String: UInt64].self, from: $0) } ?? [:]
        let book = DeviceBook(devices: savedDevices, forgotten: savedForgotten)
        devices = book.devices
        forgotten = book.forgotten
        history = (try? Data(contentsOf: Self.historyIndex))
            .flatMap { try? JSONDecoder().decode([HistoryItem].self, from: $0) }?
            .filter { isValidClipID($0.id) } ?? []
        retainRecent(history)
        #if DEBUG
        // Lets scripts pair a simulator without typing the code.
        if let code = ProcessInfo.processInfo.environment["COPYBLIP_PAIRING_CODE"] {
            // Scripts can't tap through the setup guide.
            defaults.set(true, forKey: "setupShown")
            defaults.set(true, forKey: "permissionChecklistShown")
            needsOnboarding = false
            if group != GroupKey(pairingCode: code) { _ = join(code: code) }
        }
        #endif
        if group != nil && !needsOnboarding { showSetupOnce() }
    }

    private func showSetupOnce() {
        guard !needsOnboarding, !defaults.bool(forKey: "permissionChecklistShown") else { return }
        defaults.set(true, forKey: "setupShown")
        defaults.set(true, forKey: "permissionChecklistShown")
        showingSetup = true
    }

    /// The pasteboard change count when we last sent or wrote it. Reading the
    /// count doesn't trigger the paste prompt; reading the contents does.
    private var handledChangeCount: Int? {
        get { defaults.object(forKey: "handledChangeCount") as? Int }
        set { defaults.set(newValue, forKey: "handledChangeCount") }
    }

    /// A copy the user wouldn't let Carryover paste. It isn't asked about
    /// again, or the prompt and setup guide would keep coming back.
    private var refusedChangeCount: Int? {
        get { defaults.object(forKey: "refusedChangeCount") as? Int }
        set { defaults.set(newValue, forKey: "refusedChangeCount") }
    }

    /// The clip this phone last sent or received, so opening the app again
    /// doesn't rewrite the same clip.
    private var lastClipID: String? {
        get { defaults.string(forKey: "lastClipID") }
        set { defaults.set(newValue, forKey: "lastClipID") }
    }

    /// Addresses that worked last time, tried before searching the network.
    private var addresses: [Address] {
        get { defaults.data(forKey: "addresses").flatMap { try? JSONDecoder().decode([Address].self, from: $0) } ?? [] }
        set { defaults.set(try? JSONEncoder().encode(newValue), forKey: "addresses") }
    }

    /// Adds addresses that just worked to the front. Older ones are kept, so a
    /// computer that was off for one sync isn't forgotten if Bonjour can't
    /// see it. Stale ones only cost a short, parallel connection attempt.
    private func remember(_ worked: [Address]) {
        var merged: [Address] = []
        for address in worked + addresses where !merged.contains(address) {
            merged.append(address)
        }
        // As many as an invite carries.
        addresses = Array(merged.prefix(16))
    }

    /// An invite opened from a link, waiting for the user to confirm.
    var pendingInvite: Invite?

    func open(_ url: URL) {
        // The confirmation can't appear over the setup guide.
        showingSetup = false
        pendingInvite = Invite(url.absoluteString)
        if pendingInvite == nil {
            status = .failed("That Carryover link isn't valid. Make a new one from Add a Device on one of your devices.")
        }
    }

    func acceptInvite() {
        guard let invite = pendingInvite else { return }
        pendingInvite = nil
        _ = join(invite.group, remembered: invite.addresses)
    }

    /// Accepts an invite link or a bare pairing code.
    func join(code: String) -> Bool {
        guard let invite = Invite(code) else { return false }
        return join(invite.group, remembered: invite.addresses)
    }

    private func join(_ key: GroupKey, remembered: [Address] = []) -> Bool {
        guard Keychain.save(key.bytes) else {
            status = .failed("Couldn't securely save your group on this \(DeviceKind.name). Try again.")
            return false
        }
        if group != key {
            // Nothing about the old group goes to the new one: not its
            // devices, which a hello would list, nor its clips.
            stopSyncing()
            devices = []
            forgotten = [:]
            clearHistory()
        }
        group = key
        if needsOnboarding { defaults.set(true, forKey: "onboardingPending") }
        lastClipID = nil
        syncedSinceOpen = false
        addresses = remembered
        showSetupOnce()
        // Whatever is on the clipboard now predates joining, so don't send it.
        handledChangeCount = UIPasteboard.general.changeCount
        status = .idle
        // With the addresses the invite carried.
        stopWatching()
        startWatching()
        return true
    }

    /// Generate the group secret locally, just as desktop setup does.
    func createGroup() -> Bool {
        var bytes = Data(count: GroupKey.length)
        let result = bytes.withUnsafeMutableBytes { buffer in
            SecRandomCopyBytes(kSecRandomDefault, buffer.count, buffer.baseAddress!)
        }
        guard result == errSecSuccess else { return false }
        return join(GroupKey(bytes: bytes))
    }

    /// Checks the group's authenticated connection without touching clipboard data.
    func verifyGroupConnection() async throws -> [String] {
        guard let client else { return [] }
        verifyingGroupConnection = true
        defer { verifyingGroupConnection = false }
        do {
            let (seen, verified) = try await client.connect()
            remember(verified)
            saw(seen)
            return seen.reached
        } catch {
            localConnectionVerified = false
            throw error
        }
    }

    /// An explicit read test, never a silent probe. Discard the content and
    /// remember only whether this read succeeded, not the persistent iOS setting.
    func testPasteAccess() {
        let board = UIPasteboard.general
        checkingPaste = true
        defer { checkingPaste = false }
        pasteCheck = PasteAccessCheck.test(
            hasText: board.hasStrings,
            cameFromCarryover: defaults.object(forKey: "appWrittenChangeCount") as? Int == board.changeCount,
            canReadText: { board.string != nil }
        )
    }

    func resetPermissionChecks() {
        pasteCheck = .notChecked
        localConnectionVerified = false
    }

    private func markAppWrite() {
        defaults.set(UIPasteboard.general.changeCount, forKey: "appWrittenChangeCount")
    }

    func finishOnboarding() {
        guard group != nil else { return }
        defaults.set(true, forKey: "setupShown")
        defaults.set(true, forKey: "permissionChecklistShown")
        defaults.removeObject(forKey: "onboardingPending")
        needsOnboarding = false
        setupClosed()
    }

    func leave() {
        Keychain.delete()
        stopSyncing()
        group = nil
        lastClipID = nil
        needsOnboarding = true
        defaults.removeObject(forKey: "onboardingPending")
        addresses = []
        devices = []
        forgotten = [:]
        clearHistory()
        status = .idle
    }

    /// The link that adds a device to this group, as a QR code or pasted.
    var inviteLink: String? {
        group.map { key in
            let peers = addresses.filter { Address(inviteEndpoint: "\($0.host):\($0.port)") != nil }
                .prefix(16).map { "&peer=\($0.host):\($0.port)" }.joined()
            return "carryover://join?code=\(key.pairingCode)\(peers)"
        }
    }

    /// Abandons any sync in progress, which belongs to the group being left.
    private func stopSyncing() {
        generation += 1
        running?.cancel()
        running = nil
        sendsInFlight = 0
        stopWatching()
        online = nil
        localConnectionVerified = false
    }

    func forgetDevices(at offsets: IndexSet) {
        var book = DeviceBook(devices: devices, forgotten: forgotten)
        book.forget(at: offsets)
        apply(book)
    }

    private func apply(_ book: DeviceBook) {
        if book.devices != devices { devices = book.devices }
        if book.forgotten != forgotten { forgotten = book.forgotten }
    }

    private func record(_ direction: HistoryItem.Direction, _ content: Content, id: String, peers: [(device: String?, name: String)], peerNames: [String]? = nil) {
        let now = Date()
        var book = DeviceBook(devices: devices, forgotten: forgotten)
        book.recordDirect(peers, now: now)
        apply(book)
        let names = peerNames ?? peers.map(\.name)
        guard isValidClipID(id) else { return }
        var text: String?
        switch content {
        case let .text(value): text = value
        case let .image(png):
            guard let file = Self.imageFile(id) else { return }
            do { try png.write(to: file, options: .atomic) }
            catch { return }
        }
        // The same content is listed once, at its latest.
        let repeats = history.filter { $0.id != id && Self.holds($0, content) }
        repeats.forEach(removeFiles)
        var items = history.filter { item in item.id != id && !repeats.contains { $0.id == item.id } }
        items.insert(HistoryItem(id: id, date: now, direction: direction, peers: names, text: text), at: 0)
        retainRecent(items)
    }

    private static func holds(_ item: HistoryItem, _ content: Content) -> Bool {
        switch content {
        case let .text(text): return item.text == text
        case let .image(png):
            guard item.text == nil, let file = imageFile(item.id),
                  (try? file.resourceValues(forKeys: [.fileSizeKey]).fileSize) == png.count else { return false }
            return (try? Data(contentsOf: file)) == png
        }
    }

    private func retainRecent(_ items: [HistoryItem]) {
        var remaining = 256 * 1024 * 1024
        var kept: [HistoryItem] = []
        for item in items {
            let bytes: Int
            if let text = item.text {
                bytes = text.utf8.count
            } else {
                guard let file = Self.imageFile(item.id), let size = try? file.resourceValues(forKeys: [.fileSizeKey]).fileSize else { continue }
                bytes = size
            }
            if kept.count >= Self.historyLimit || bytes > remaining {
                removeFiles(of: item)
                remaining = 0
            } else {
                remaining -= bytes
                kept.append(item)
            }
        }
        if history != kept { history = kept }
    }

    private func removeFiles(of item: HistoryItem) {
        if let file = Self.imageFile(item.id) { try? FileManager.default.removeItem(at: file) }
        thumbnails[item.id] = nil
    }

    func delete(_ item: HistoryItem) {
        removeFiles(of: item)
        history.removeAll { $0.id == item.id }
    }

    func clearHistory() {
        history.forEach(removeFiles)
        history = []
    }

    /// A small copy of an image clip, or nil for text.
    func thumbnail(for item: HistoryItem) -> UIImage? {
        guard item.text == nil else { return nil }
        if let cached = thumbnails[item.id] { return cached }
        guard let file = Self.imageFile(item.id), let source = CGImageSourceCreateWithURL(file as CFURL, nil),
              let thumbnail = Self.downsample(source) else { return nil }
        thumbnails[item.id] = thumbnail
        return thumbnail
    }

    private static func downsample(_ source: CGImageSource) -> UIImage? {
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: 600,
            kCGImageSourceShouldCacheImmediately: true
        ]
        guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else { return nil }
        return UIImage(cgImage: image)
    }

    /// Puts a past clip back on the clipboard. Marked as handled, so opening
    /// the app doesn't send it out again.
    func copy(_ item: HistoryItem) {
        let board = UIPasteboard.general
        if let text = item.text {
            board.string = text
            lastContent = .text(text)
        } else if let file = Self.imageFile(item.id), let png = try? Data(contentsOf: file) {
            board.setItems([[UTType.png.identifier: png]])
            lastContent = .image(png)
        } else {
            return
        }
        handledChangeCount = board.changeCount
        tookClipboard()
        markAppWrite()
    }

    /// Copies text, such as the invite link, without sending it to the group.
    func copyWithoutSending(_ text: String) {
        UIPasteboard.general.string = text
        lastContent = .text(text)
        handledChangeCount = UIPasteboard.general.changeCount
        tookClipboard()
        markAppWrite()
    }

    func appClosed() {
        isOpen = false
        syncedSinceOpen = false
        stopWatching()
    }

    /// Stays connected to the computers while the app is open, so a copy
    /// made on one shows up here without opening the app again.
    private var watching: Task<Void, Never>?
    /// Changes when watching stops, so clips from before then are dropped.
    private var watchSession = 0
    private var isOpen = false
    /// Clips that arrived, applied one at a time after any sync in progress.
    private var applying: Task<Void, Never>?
    /// Counts clips as they come in, pushed or fetched, and sends as they
    /// start. Only something newer than what's on the clipboard replaces it.
    private var arrivals = 0
    private var onClipboard = 0
    /// Sends and copies made in the app, which a fetch started before them
    /// doesn't replace.
    private var localTakes = 0
    /// Sends for this group not finished yet. A clip that arrives during
    /// one is older than it, or is the send coming back.
    private var sendsInFlight = 0

    private func startWatching() {
        guard isOpen, watching == nil, group != nil, !needsOnboarding, !showingSetup, !permissionChecklistVisible, !checkingPaste else { return }
        let generation = self.generation
        let session = watchSession
        let opening = running
        watching = Task { [weak self] in
            // After the sync the app starts on opening, with the addresses it found.
            await opening?.value
            guard let client = self?.client, self?.generation == generation, !Task.isCancelled else { return }
            await client.watch { [weak self] clip in
                await self?.arrived(clip, session: session)
            }
        }
    }

    private func stopWatching() {
        watchSession += 1
        watching?.cancel()
        watching = nil
        applying = nil
    }

    /// A clip a computer passed on while the app was open. Returns right
    /// away, so the connection keeps being read while a sync runs.
    private func arrived(_ received: Received, session: Int) {
        // Computers pass this phone's own sends back, even one that failed
        // after a computer got it.
        guard session == watchSession, received.fromDevice != device else { return }
        arrivals += 1
        let order = arrivals
        let duringSend = sendsInFlight > 0
        let previous = applying
        applying = Task { [weak self] in
            await previous?.value
            // After any sync in progress, so this phone's own sends are known.
            while let running = self?.running { await running.value }
            guard let self, session == self.watchSession else { return }
            self.apply(received, order: order, newest: !duringSend && order > self.onClipboard)
        }
    }

    /// What Carryover last put on the clipboard or sent from it.
    private var lastContent: Content?

    /// Whether `content` is on the clipboard already. Universal Clipboard can
    /// make a computer share a clip again as its own; writing that here would
    /// set it off once more.
    private func isOnClipboard(_ content: Content) -> Bool {
        content == lastContent && UIPasteboard.general.changeCount == handledChangeCount
    }

    /// Something newer than any clip that arrived so far went on the clipboard.
    private func tookClipboard() {
        arrivals += 1
        onClipboard = arrivals
        localTakes += 1
    }

    private func apply(_ received: Received, order: Int, newest: Bool) {
        guard received.id != lastClipID, !history.contains(where: { $0.id == received.id }) else { return }
        if isOnClipboard(received.content) {
            lastClipID = received.id
            return
        }
        let board = UIPasteboard.general
        // A copy made here that isn't shared yet is newer, so it stays.
        let unshared = board.changeCount != handledChangeCount && (board.hasStrings || board.hasImages)
        guard newest, !unshared, !checkingPaste else {
            record(.received, received.content, id: received.id, peers: [(device: received.viaDevice, name: received.via)], peerNames: [received.from])
            if unshared {
                status = .failed("\(received.from) shared something, but you have a copy here that isn't shared yet, so it's in Recent instead of on your clipboard.")
            }
            return
        }
        status = write(received, order: order)
    }

    /// Puts a received clip on the clipboard. `order` is when it arrived.
    private func write(_ received: Received, order: Int) -> Status {
        let board = UIPasteboard.general
        switch received.content {
        case let .text(text): board.string = text
        case let .image(png): board.setItems([[UTType.png.identifier: png]])
        }
        lastClipID = received.id
        handledChangeCount = board.changeCount
        lastContent = received.content
        onClipboard = order
        markAppWrite()
        record(.received, received.content, id: received.id, peers: [(device: received.viaDevice, name: received.via)], peerNames: [received.from])
        return .received(Self.preview(received.content), from: received.from, device: received.fromDevice ?? received.from)
    }

    /// Sends the clipboard if it changed since last time, otherwise fetches the
    /// latest clip from the other devices.
    func appOpened() {
        isOpen = true
        guard !permissionChecklistVisible, !checkingPaste, !needsOnboarding, group != nil, !showingSetup else { return }
        // After the sync below has started, so it waits for it. Not if the
        // setup guide opens instead.
        defer { startWatching() }
        guard !syncedSinceOpen, running == nil else { return }
        syncedSinceOpen = true
        let board = UIPasteboard.general
        if board.changeCount != handledChangeCount, board.hasStrings || board.hasImages {
            // Neither sends nor fetches, so a copy the user hasn't shared isn't
            // overwritten. Send Clipboard and Get Latest still work.
            guard board.changeCount != refusedChangeCount else {
                log.info("paste was refused for this copy already, not asking again")
                return
            }
            log.info("clipboard changed since last sync, sending")
            // This read is what shows "Allow Paste" unless the user allowed it in Settings.
            guard let content = Self.read(board) else {
                log.info("paste was refused")
                refusedChangeCount = board.changeCount
                status = .failed("Carryover wasn't allowed to paste, so nothing was sent.")
                showingSetup = true
                return
            }
            send(content)
        } else {
            log.info("nothing new on this iPhone, fetching")
            fetch()
        }
    }

    /// Runs when the setup guide closes, so the first sync happens after it.
    func setupClosed() {
        showingSetup = false
        syncedSinceOpen = false
        appOpened()
    }

    /// Text wins when a copy has both, matching what a normal paste does.
    private static func read(_ board: UIPasteboard) -> Content? {
        if board.hasStrings {
            return board.string.map(Content.text)
        }
        // Checking the types doesn't read the clipboard, so a JPEG or HEIC copy
        // is read once, as an image, with one paste prompt rather than two.
        if board.contains(pasteboardTypes: [UTType.png.identifier]) {
            return board.data(forPasteboardType: UTType.png.identifier).map(Content.image)
        }
        return board.image?.pngData().map(Content.image)
    }

    /// `claimed` is set by the paste button, which counted the send when tapped.
    func send(_ content: Content, claimed: Bool = false) {
        let generation = self.generation
        let release = { @MainActor in if claimed, self.generation == generation { self.sendsInFlight -= 1 } }
        guard let client else { return release() }
        // Marked handled only once it's out, so if no computer could be
        // reached, opening the app again sends it instead of skipping it.
        let changeCount = UIPasteboard.general.changeCount
        if case let .text(text) = content, isInviteLink(text) {
            // Not offered again each time the app opens.
            handledChangeCount = changeCount
            status = .failed("Invite links hold your group's key, so Carryover doesn't send them. Scan the QR code in Add a Device instead.")
            return release()
        }
        if !claimed {
            // What's being sent is newer than anything that arrived before.
            tookClipboard()
            sendsInFlight += 1
        }
        run("Sending…", whenDone: { if self.generation == generation { self.sendsInFlight -= 1 } }) { stillCurrent in
            let (sent, addresses) = try await client.send(content)
            try stillCurrent()
            // Unless something else went on the clipboard meanwhile, which set it.
            if UIPasteboard.general.changeCount == changeCount {
                self.handledChangeCount = changeCount
                self.lastContent = content
            }
            self.remember(addresses)
            self.saw(sent.seen)
            self.lastClipID = sent.id
            let peers: [(device: String?, name: String)] = if !sent.seen.reachedDevices.isEmpty {
                sent.seen.reachedDevices.map { (device: $0.key, name: $0.value) }
            } else {
                sent.to.map { (device: sent.seen.reachedIDs[$0], name: $0) }
            }
            self.record(.sent, content, id: sent.id, peers: peers, peerNames: sent.to)
            return .sent(Self.preview(content), to: sent.to, devices: Set(peers.map { $0.device ?? $0.name }))
        }
    }

    /// For the paste button, which never shows the paste prompt.
    func send(pasted providers: [NSItemProvider]) {
        guard let provider = providers.first else { return }
        // Counted as a send from the tap, so nothing arriving while it loads
        // replaces it.
        tookClipboard()
        sendsInFlight += 1
        let generation = self.generation
        Task {
            let text = await Self.text(from: provider)
            let png = text == nil ? await Self.png(from: provider) : nil
            // A group joined or left meanwhile gets nothing from the old one,
            // and has already reset the count.
            guard self.generation == generation else { return }
            if let text {
                send(.text(text), claimed: true)
            } else if let png {
                send(.image(png), claimed: true)
            } else {
                sendsInFlight -= 1
                status = .failed("Carryover couldn't read what you pasted, so nothing was sent.")
            }
        }
    }

    private static func text(from provider: NSItemProvider) async -> String? {
        guard provider.canLoadObject(ofClass: NSString.self) else { return nil }
        return await withCheckedContinuation { done in
            _ = provider.loadObject(ofClass: NSString.self) { text, _ in
                done.resume(returning: text as? String)
            }
        }
    }

    private static func png(from provider: NSItemProvider) async -> Data? {
        if provider.hasItemConformingToTypeIdentifier(UTType.png.identifier) {
            return await withCheckedContinuation { done in
                _ = provider.loadDataRepresentation(for: .png) { data, _ in done.resume(returning: data) }
            }
        }
        guard provider.canLoadObject(ofClass: UIImage.self) else { return nil }
        return await withCheckedContinuation { done in
            _ = provider.loadObject(ofClass: UIImage.self) { image, _ in
                done.resume(returning: (image as? UIImage)?.pngData())
            }
        }
    }

    func fetch() {
        guard let client else { return }
        // A copy made while this runs, as in another app beside Carryover in
        // Split View, is newer than anything fetched and isn't replaced.
        let changeCount = UIPasteboard.general.changeCount
        // So is a send or copy made in the app meanwhile.
        let localTakes = self.localTakes
        run("Checking your devices…") { stillCurrent in
            let (latest, addresses, seen) = try await client.latest()
            try stillCurrent()
            self.remember(addresses)
            self.saw(seen)
            // A send waiting behind this shows its own status.
            guard let received = latest, received.id != self.lastClipID else {
                return self.sendsInFlight > 0 ? nil : .upToDate
            }
            if self.isOnClipboard(received.content) {
                self.lastClipID = received.id
                return self.sendsInFlight > 0 ? nil : .upToDate
            }
            let board = UIPasteboard.general
            // Presence is for the computer that answered. The history names
            // whoever copied it.
            let from = (device: received.viaDevice, name: received.via)
            self.arrivals += 1
            let order = self.arrivals
            // Carryover's own writes meanwhile, as by a fetch before this
            // one, are marked handled, so they don't count.
            let copiedElsewhere = board.changeCount != changeCount && board.changeCount != self.handledChangeCount
            let takenHere = self.localTakes != localTakes
            // A send in progress, as a paste still loading, is newer too.
            guard !copiedElsewhere, !takenHere, self.sendsInFlight == 0 else {
                // Kept in Recent, so it's a tap away.
                self.lastClipID = received.id
                self.record(.received, received.content, id: received.id, peers: [from], peerNames: [received.from])
                if self.sendsInFlight > 0 { return nil }
                return .failed("You copied something while this was arriving, so it's in Recent instead of on your clipboard.")
            }
            return self.write(received, order: order)
        }
    }

    private var client: SyncClient? {
        group.map { SyncClient(group: $0, device: device, name: UIDevice.current.name, remembered: addresses, known: known) }
    }

    /// The devices this iPhone knows about, as told to computers. It isn't
    /// connected to any of them between syncs.
    private var known: [Presence] {
        DeviceBook(devices: devices, forgotten: forgotten).presence
    }

    /// Updates who's online, and adds devices the computers know about that
    /// this iPhone hasn't synced with yet.
    private func saw(_ seen: Seen) {
        localConnectionVerified = !seen.reached.isEmpty
        var book = DeviceBook(devices: devices, forgotten: forgotten)
        online = book.merge(seen: seen, ownDevice: device)
        apply(book)
    }

    /// Runs one sync at a time: a tap during an automatic sync waits for it.
    /// `work` calls `stillCurrent` after each network step and stops if the
    /// group changed meanwhile.
    /// `work` returns nil to leave the status to the sync after it.
    private func run(_ message: String, whenDone: (@MainActor () -> Void)? = nil, _ work: @escaping @MainActor (_ stillCurrent: @MainActor () throws -> Void) async throws -> Status?) {
        status = .working(message)
        let generation = self.generation
        let previous = running
        runCount += 1
        let id = runCount
        let background = BackgroundTime()
        let stillCurrent = { @MainActor [weak self] in
            guard let self, self.generation == generation, !Task.isCancelled else { throw CancellationError() }
        }
        let task = Task {
            await previous?.value
            var outcome: Status?
            do {
                try stillCurrent()
                outcome = try await work(stillCurrent)
            } catch {
                // A sync for a group that was left says nothing about this one.
                if self.generation == generation {
                    outcome = status(for: error, cancelled: Task.isCancelled, expired: background.expired)
                }
            }
            if self.generation == generation, let outcome {
                status = outcome
                log.info("sync finished: \(String(describing: outcome), privacy: .private)")
            }
            if runCount == id { running = nil }
            whenDone?()
            background.end()
        }
        running = task
        // Gives the transfer time to finish if the user leaves the app right
        // away, and stops it cleanly if iOS won't give it any longer.
        background.begin { task.cancel() }
    }

    /// What to show for a failed sync, or nil to leave the status alone.
    private func status(for error: Error, cancelled: Bool, expired: Bool) -> Status? {
        if expired {
            return .failed("Carryover stopped syncing when it went to the background. Open it again to retry.")
        }
        if cancelled || error is CancellationError { return nil }
        switch error {
        case SyncError.noDevices:
            localConnectionVerified = false
            // Nothing answered, so nothing is known to be online.
            online = []
            return .failed("No devices found. Make sure Carryover is running on your computer and you're on the same Wi-Fi.")
        case SyncError.unreachable:
            localConnectionVerified = false
            online = []
            return .failed("Couldn't connect to your computer. Make sure Carryover is running on it.")
        case SyncError.wrongCode:
            online = []
            return .failed("Your computer rejected this \(DeviceKind.name). Leave the group and join again with the current pairing code.")
        case SyncError.rejectedAtSavedAddress:
            localConnectionVerified = false
            online = []
            return .failed("A computer this \(DeviceKind.name) synced with before didn't accept it. Check that you're on your usual Wi-Fi. If you started a new group on your computer, leave this one and join again.")
        case SyncError.tooLarge:
            return .failed("Share up to 1 MB of text or a 100 MB image. Older computers support images up to 16 MB.")
        case SyncError.transferFailed:
            return .failed("The transfer didn't finish. Please try again.")
        case SyncError.inviteLink:
            return .failed("Invite links hold your group's key, so Carryover doesn't send them. Scan the QR code in Add a Device instead.")
        default:
            return .failed(error.localizedDescription)
        }
    }

    private static func preview(_ content: Content) -> Preview {
        switch content {
        case let .text(text):
            let line = text.trimmingCharacters(in: .whitespacesAndNewlines)
            return .text(line.count > 120 ? String(line.prefix(120)) + "…" : line)
        case let .image(png):
            guard let source = CGImageSourceCreateWithData(png as CFData, nil) else { return .text("An image") }
            return downsample(source).map(Preview.image) ?? .text("An image")
        }
    }
}

/// Background time for one sync, ended exactly once.
@MainActor
private final class BackgroundTime {
    private var id = UIBackgroundTaskIdentifier.invalid
    private(set) var expired = false

    func begin(onExpiry: @escaping @MainActor () -> Void) {
        id = UIApplication.shared.beginBackgroundTask { [weak self] in
            MainActor.assumeIsolated {
                self?.expired = true
                onExpiry()
                self?.end()
            }
        }
    }

    func end() {
        guard id != .invalid else { return }
        UIApplication.shared.endBackgroundTask(id)
        id = .invalid
    }
}
