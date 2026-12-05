import Foundation
import PosthouseEngine
import Security

/// Keeps the token pair in the Keychain, as one item that can be read
/// after the first unlock and never leaves this device (ADR 0023).
///
/// Every call names the same item, in the given keychain access group, so
/// the iPhone's notification extension can read the access token too. On
/// the Mac the item is in the data protection keychain.
///
/// A save updates the item in place, and adds it only when there is none:
/// it never deletes and adds again, which can fail while the device is
/// locked. With this class a call that fails means something is
/// misconfigured, so the app reports a `TokenKeychainError` as an error.
public struct TokenKeychain: Sendable {
    let accessGroup: String
    /// Names the item: one per server, so builds that use different servers
    /// never share a sign-in.
    let account: String
    let items: any SecItems

    /// The pair for `serverURL`. `accessGroup` is the full group, team prefix
    /// included, as the app's `keychain-access-groups` entitlement lists it.
    public init(accessGroup: String, serverURL: String) {
        self.init(
            accessGroup: accessGroup,
            account: "token-pair \(Posthouse.host(of: serverURL))",
            items: SystemSecItems()
        )
    }

    init(accessGroup: String, account: String = "token-pair", items: any SecItems) {
        self.accessGroup = accessGroup
        self.account = account
        self.items = items
    }

    /// The pair, or `nil` when there is none. An item that isn't a pair,
    /// such as one an older build wrote differently, can never be used, so
    /// it is removed and gives `nil` too. Any other failure throws, so a
    /// Keychain that can't be read never looks like no tokens.
    public func read() throws(TokenKeychainError) -> TokenPair? {
        var search = query
        search[kSecReturnData as String] = true
        search[kSecMatchLimit as String] = kSecMatchLimitOne
        let (status, data) = items.copyMatching(search)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else { throw .failed(.read, status) }
        guard let data, let stored = try? JSONDecoder().decode(StoredPair.self, from: data)
        else {
            try delete()
            return nil
        }
        return stored.pair
    }

    /// Keeps the pair before returning, or throws.
    public func save(_ tokens: TokenPair) throws(TokenKeychainError) {
        guard let data = try? JSONEncoder().encode(StoredPair(tokens)) else {
            throw .unencodable
        }
        let status = update(data)
        guard status == errSecItemNotFound else {
            guard status == errSecSuccess else { throw .failed(.update, status) }
            return
        }

        var attributes = query
        attributes[kSecValueData as String] = data
        attributes[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        switch items.add(attributes) {
        case errSecSuccess:
            return
        case errSecDuplicateItem:
            // Another save added it first: update that one.
            let status = update(data)
            guard status == errSecSuccess else { throw .failed(.update, status) }
        case let status:
            throw .failed(.add, status)
        }
    }

    /// Removes the item, as signing out does. With no item, there is
    /// nothing to do.
    public func delete() throws(TokenKeychainError) {
        let status = items.delete(query)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw .failed(.delete, status)
        }
    }

    private func update(_ data: Data) -> OSStatus {
        items.update(query, [kSecValueData as String: data])
    }

    /// Names the one item, in every call.
    private var query: [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "email.posthouse.tokens",
            kSecAttrAccount as String: account,
            kSecAttrAccessGroup as String: accessGroup,
            kSecUseDataProtectionKeychain as String: true,
        ]
    }
}

/// Why the Keychain couldn't read, keep or remove the token pair. Its
/// description names the call and the status, never a token.
public enum TokenKeychainError: Error, Equatable, CustomStringConvertible {
    public enum Call: String, Sendable {
        case read, add, update, delete
    }

    case failed(Call, OSStatus)
    /// The pair couldn't be encoded for the item.
    case unencodable

    public var description: String {
        switch self {
        case let .failed(call, status):
            let message = SecCopyErrorMessageString(status, nil) as String? ?? "unknown"
            return "Keychain \(call.rawValue) failed: \(status) (\(message))"
        case .unencodable:
            return "Keychain token pair couldn't be encoded"
        }
    }
}

/// The pair as the item holds it, apart from the generated `TokenPair`.
private struct StoredPair: Codable {
    let deviceId: UUID
    let accessToken: String
    let accessExpiresAt: String
    let refreshToken: String
    let refreshExpiresAt: String

    init(_ pair: TokenPair) {
        deviceId = pair.deviceId
        accessToken = pair.accessToken
        accessExpiresAt = pair.accessExpiresAt
        refreshToken = pair.refreshToken
        refreshExpiresAt = pair.refreshExpiresAt
    }

    var pair: TokenPair {
        TokenPair(
            deviceId: deviceId,
            accessToken: accessToken,
            accessExpiresAt: accessExpiresAt,
            refreshToken: refreshToken,
            refreshExpiresAt: refreshExpiresAt
        )
    }
}

/// The Security framework's item calls, as a seam the tests replace.
protocol SecItems: Sendable {
    func copyMatching(_ query: [String: Any]) -> (OSStatus, Data?)
    func update(_ query: [String: Any], _ attributes: [String: Any]) -> OSStatus
    func add(_ attributes: [String: Any]) -> OSStatus
    func delete(_ query: [String: Any]) -> OSStatus
}

struct SystemSecItems: SecItems {
    func copyMatching(_ query: [String: Any]) -> (OSStatus, Data?) {
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        return (status, result as? Data)
    }

    func update(_ query: [String: Any], _ attributes: [String: Any]) -> OSStatus {
        SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
    }

    func add(_ attributes: [String: Any]) -> OSStatus {
        SecItemAdd(attributes as CFDictionary, nil)
    }

    func delete(_ query: [String: Any]) -> OSStatus {
        SecItemDelete(query as CFDictionary)
    }
}
