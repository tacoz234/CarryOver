import Foundation
import Security

/// Stores the group key and this device's persistent ID in Keychain.
/// Both use `ThisDeviceOnly`, so they survive uninstall/reinstall on this
/// device without migrating to a different phone via backup or iCloud.
enum Keychain {
    private static let groupKeyAccount = "group-key"
    private static let deviceIDAccount = "device-id"

    private static func query(account: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "com.coledeterman.CopyBlip",
            kSecAttrAccount as String: account,
        ]
    }

    static func save(_ data: Data) -> Bool {
        save(data, account: groupKeyAccount)
    }

    static func load() -> Data? {
        load(account: groupKeyAccount)
    }

    /// Removes only the group key; the device ID stays stable across rejoins.
    static func delete() {
        SecItemDelete(query(account: groupKeyAccount) as CFDictionary)
    }

    static func saveDeviceID(_ id: String) -> Bool {
        save(Data(id.utf8), account: deviceIDAccount)
    }

    static func loadDeviceID() -> String? {
        load(account: deviceIDAccount).flatMap { String(data: $0, encoding: .utf8) }
    }

    private static func save(_ data: Data, account: String) -> Bool {
        let base = query(account: account)
        let attributes: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
        ]
        let status = SecItemUpdate(base as CFDictionary, attributes as CFDictionary)
        guard status == errSecItemNotFound else { return status == errSecSuccess }
        var item = base
        for (key, value) in attributes { item[key] = value }
        return SecItemAdd(item as CFDictionary, nil) == errSecSuccess
    }

    private static func load(account: String) -> Data? {
        var search = query(account: account)
        search[kSecReturnData as String] = true
        var result: AnyObject?
        guard SecItemCopyMatching(search as CFDictionary, &result) == errSecSuccess else { return nil }
        return result as? Data
    }
}
