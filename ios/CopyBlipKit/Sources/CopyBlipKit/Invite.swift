import Foundation

/// A `carryover://join?code=...` link, shown as a QR code by `copyblip invite`.
/// Also accepts `copyblip://` links from before the rename, and a bare
/// pairing code. Other parts of a link, like the relay older versions added,
/// are ignored.
public struct Invite: Sendable, Equatable {
    public let group: GroupKey
    public private(set) var addresses: [Address] = []

    public init?(_ text: String) {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if let group = GroupKey(pairingCode: text) {
            self.group = group
            return
        }
        guard let parts = URLComponents(string: text), ["carryover", "copyblip"].contains(parts.scheme), parts.host == "join",
              let code = parts.queryItems?.first(where: { $0.name == "code" })?.value,
              let group = GroupKey(pairingCode: code) else { return nil }
        self.group = group
        var peers: [Address] = []
        for item in parts.queryItems ?? [] where item.name == "peer" {
            // A repeated peer takes one slot, as on the desktop.
            if let address = item.value.flatMap(Address.init(inviteEndpoint:)), !peers.contains(address) {
                peers.append(address)
            }
        }
        addresses = Array(peers.prefix(16))
    }
}

/// Invite links carry the group key, so they're never synced or kept in
/// Recent. Matches `is_invite_link` in desktop/src/hub.rs.
public func isInviteLink(_ text: String) -> Bool {
    let text = text.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    return text.hasPrefix("carryover://join?") || text.hasPrefix("copyblip://join?")
}
