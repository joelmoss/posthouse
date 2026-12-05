import Foundation
import Security
import Testing

@testable import PosthouseShared

private let group = "TEAMID.email.posthouse.shared"

private func aPair(refresh: String = "secret-refresh-1") -> TokenPair {
    TokenPair(
        deviceId: UUID(uuidString: "6F9619FF-8B86-D011-B42D-00C04FC964FF")!,
        accessToken: "secret-access-1",
        accessExpiresAt: "2026-12-05T12:00:00Z",
        refreshToken: refresh,
        refreshExpiresAt: "2027-01-05T12:00:00Z"
    )
}

@Test func theFirstSaveAddsTheItemAfterFirstUnlockOnThisDeviceOnly() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: group, items: items)

    try keychain.save(aPair())

    #expect(items.calls == ["update", "add"])
    let added = try #require(items.added.first)
    #expect(added[kSecClass as String] as? String == kSecClassGenericPassword as String)
    #expect(
        added[kSecAttrAccessible as String] as? String
            == kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly as String)
    #expect(added[kSecUseDataProtectionKeychain as String] as? Bool == true)
    #expect(added[kSecAttrAccessGroup as String] as? String == group)
}

@Test func aLaterSaveUpdatesTheItemInPlace() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: group, items: items)
    try keychain.save(aPair(refresh: "secret-refresh-1"))

    try keychain.save(aPair(refresh: "secret-refresh-2"))

    #expect(items.calls == ["update", "add", "update"])
    #expect(try keychain.read()?.refreshToken == "secret-refresh-2")
}

@Test func readGivesBackTheSavedPair() throws {
    let keychain = TokenKeychain(accessGroup: group, items: FakeSecItems())
    try keychain.save(aPair())

    let read = try #require(try keychain.read())

    #expect(read.deviceId.uuidString == "6F9619FF-8B86-D011-B42D-00C04FC964FF")
    #expect(read.accessToken == "secret-access-1")
    #expect(read.accessExpiresAt == "2026-12-05T12:00:00Z")
    #expect(read.refreshToken == "secret-refresh-1")
    #expect(read.refreshExpiresAt == "2027-01-05T12:00:00Z")
}

@Test func readFindsNothingBeforeTheFirstSave() throws {
    let keychain = TokenKeychain(accessGroup: group, items: FakeSecItems())

    #expect(try keychain.read() == nil)
}

@Test func aSaveTheKeychainRefusesThrowsWithoutTheTokens() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: group, items: items)
    try keychain.save(aPair())
    items.fail("update", with: errSecInteractionNotAllowed)

    let error = #expect(throws: TokenKeychainError.self) {
        try keychain.save(aPair(refresh: "secret-refresh-2"))
    }

    #expect(items.calls == ["update", "add", "update"])
    let described = String(describing: try #require(error))
    #expect(described.contains("update"), "\(described)")
    #expect(described.contains("-25308"), "\(described)")
    #expect(!described.contains("secret"), "\(described)")
}

@Test func aFirstSaveTheKeychainRefusesThrows() throws {
    let items = FakeSecItems()
    items.fail("add", with: errSecMissingEntitlement)
    let keychain = TokenKeychain(accessGroup: group, items: items)

    let error = #expect(throws: TokenKeychainError.self) { try keychain.save(aPair()) }

    let described = String(describing: try #require(error))
    #expect(described.contains("add"), "\(described)")
    #expect(described.contains("-34018"), "\(described)")
    #expect(!described.contains("secret"), "\(described)")
}

/// A read that fails isn't "no tokens": at launch that would remove the
/// engine's data and ask to sign in again (#64).
@Test func aReadTheKeychainRefusesThrows() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: group, items: items)
    try keychain.save(aPair())
    items.fail("copyMatching", with: errSecInteractionNotAllowed)

    #expect(throws: TokenKeychainError.self) { try keychain.read() }
}

/// An item that isn't a pair can never be used, and would fail every
/// launch: it goes, and the app shows sign-in.
@Test func readRemovesAnItemThatIsNotAPair() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: group, items: items)
    try keychain.save(aPair())
    items.corrupt()

    #expect(try keychain.read() == nil)

    #expect(items.calls.suffix(2) == ["copyMatching", "delete"])
    #expect(try keychain.read() == nil)
}

/// Two first saves at once: the one whose add finds the other's item
/// updates that item instead.
@Test func aFirstSaveThatLosesARaceUpdatesTheOtherItem() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: group, items: items)
    items.loseNextAdd()

    try keychain.save(aPair(refresh: "secret-refresh-2"))

    #expect(items.calls == ["update", "add", "update"])
    #expect(try keychain.read()?.refreshToken == "secret-refresh-2")
}

@Test func deleteRemovesTheItem() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: group, items: items)
    try keychain.save(aPair())

    try keychain.delete()

    #expect(try keychain.read() == nil)
}

@Test func deleteWithNoItemIsDone() throws {
    let keychain = TokenKeychain(accessGroup: group, items: FakeSecItems())

    try keychain.delete()
}

@Test func aDeleteTheKeychainRefusesThrows() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: group, items: items)
    try keychain.save(aPair())
    items.fail("delete", with: errSecInteractionNotAllowed)

    #expect(throws: TokenKeychainError.self) { try keychain.delete() }
}

/// The Security framework's four item calls, kept in memory. It records
/// each call, and holds at most the one item the store keeps.
final class FakeSecItems: SecItems, @unchecked Sendable {
    private let lock = NSLock()
    private var _calls: [String] = []
    private var _added: [[String: Any]] = []
    private var stored: Data?
    private var storedAs: String?
    private var failing: [String: OSStatus] = [:]
    private var losing = false

    var calls: [String] { lock.withLock { _calls } }
    var added: [[String: Any]] { lock.withLock { _added } }

    /// Makes `call` return `status` from now on.
    func fail(_ call: String, with status: OSStatus) {
        lock.withLock { failing[call] = status }
    }

    /// Replaces the item's data with something that isn't a pair.
    func corrupt() {
        lock.withLock { stored = Data("not a pair".utf8) }
    }

    /// Makes the next add find an item another save has just added.
    func loseNextAdd() {
        lock.withLock { losing = true }
    }

    func copyMatching(_ query: [String: Any]) -> (OSStatus, Data?) {
        lock.withLock {
            _calls.append("copyMatching")
            if let status = failing["copyMatching"] { return (status, nil) }
            guard let stored, storedAs == identity(query) else {
                return (errSecItemNotFound, nil)
            }
            #expect(query[kSecReturnData as String] as? Bool == true)
            return (errSecSuccess, stored)
        }
    }

    func update(_ query: [String: Any], _ attributes: [String: Any]) -> OSStatus {
        lock.withLock {
            _calls.append("update")
            if let status = failing["update"] { return status }
            guard stored != nil, storedAs == identity(query) else { return errSecItemNotFound }
            stored = attributes[kSecValueData as String] as? Data
            return errSecSuccess
        }
    }

    func add(_ attributes: [String: Any]) -> OSStatus {
        lock.withLock {
            _calls.append("add")
            if let status = failing["add"] { return status }
            if losing {
                losing = false
                stored = Data("the other save's pair".utf8)
                storedAs = identity(attributes)
                return errSecDuplicateItem
            }
            guard stored == nil else { return errSecDuplicateItem }
            _added.append(attributes)
            stored = attributes[kSecValueData as String] as? Data
            storedAs = identity(attributes)
            return errSecSuccess
        }
    }

    func delete(_ query: [String: Any]) -> OSStatus {
        lock.withLock {
            _calls.append("delete")
            if let status = failing["delete"] { return status }
            guard stored != nil, storedAs == identity(query) else { return errSecItemNotFound }
            stored = nil
            storedAs = nil
            return errSecSuccess
        }
    }

    /// Which item a query names: a call with any of these different misses.
    private func identity(_ query: [String: Any]) -> String {
        [kSecClass, kSecAttrService, kSecAttrAccount, kSecAttrAccessGroup,
         kSecUseDataProtectionKeychain]
            .map { "\(query[$0 as String] ?? "-")" }
            .joined(separator: "|")
    }
}
