#if canImport(AppKit)
import AppKit
#endif
import Foundation
import Testing

@testable import PosthouseShared
import PosthouseTestSupport

// The app's wiring to the engine: one test per point where `Session` uses
// it. The engine is a fake, and the Keychain is the real `TokenKeychain`
// over the fake Security calls.

@MainActor
@Test func launchingWithASavedPairOpensAndStartsTheEngine() throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    try keychain.save(aPair())
    let engines = FakeEngines()
    let session = aSession(keychain: keychain, engines: engines)

    session.restore()

    #expect(session.state == .signedIn)
    #expect(engines.opened?.tokens == aPair())
    #expect(engines.opened?.engine.started == true)
}

@MainActor
@Test func launchingWithNoSavedPairShowsSignIn() {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let session = aSession(keychain: keychain, engines: engines)

    session.restore()

    #expect(session.state == .signedOut(nil))
    #expect(engines.opened == nil)
}

@MainActor
@Test func signingInKeepsThePairBeforeOpeningTheEngine() throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    var savedWhenOpened: TokenPair?
    engines.onOpen = { savedWhenOpened = try? keychain.read() }
    let session = aSession(keychain: keychain, engines: engines)

    try session.signIn(with: aPair())

    #expect(savedWhenOpened == aPair())
    #expect(engines.opened?.engine.started == true)
    #expect(session.state == .signedIn)
}

@MainActor
@Test func aRefreshedPairIsKeptAndAFailedSaveIsReportedAsAnError() throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: items)
    let engines = FakeEngines()
    let reports = Reports()
    let session = aSession(keychain: keychain, engines: engines, reports: reports)
    try session.signIn(with: aPair(refresh: "secret-refresh-1"))
    let saveTokens = try #require(engines.opened?.saveTokens)

    try saveTokens(aPair(refresh: "secret-refresh-2"))
    #expect(try keychain.read()?.refreshToken == "secret-refresh-2")

    items.fail("update", with: errSecInteractionNotAllowed)
    #expect(throws: TokenKeychainError.self) {
        try saveTokens(aPair(refresh: "secret-refresh-3"))
    }
    #expect(reports.entries.count == 1)
    #expect(reports.entries.first?.hasPrefix("error Keychain update failed") == true)
    #expect(reports.entries.first?.contains("secret") == false)
}

@MainActor
@Test func theEnginesStatusShowsAndARevokedDeviceReturnsToSignIn() async throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let session = aSession(keychain: keychain, engines: engines)
    try session.signIn(with: aPair())
    let events = try #require(engines.opened?.events)

    events.yield(.status(.syncing))
    await waitUntil { session.status == .syncing }

    events.yield(.signedOut(.deviceRevoked))
    await waitUntil { session.state != .signedIn }

    #expect(session.state == .signedOut(.deviceRevoked))
    #expect(session.engine == nil)
    #expect(try keychain.read() == nil)
}

@MainActor
@Test func signingOutOfflineThrowsAndStaysSignedIn() async throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let session = aSession(keychain: keychain, engines: engines)
    try session.signIn(with: aPair())
    let engine = try #require(engines.opened?.engine)
    engine.signOutError = .Offline

    await #expect(throws: EngineError.Offline) { try await session.signOut() }

    #expect(engine.signOutCalls == 1)
    #expect(session.state == .signedIn)
    #expect(try keychain.read() == aPair())
}

@MainActor
@Test func aStoreThatWontOpenIsDeletedAndOpenedAfresh() throws {
    let dataDirectory = FileManager.default.temporaryDirectory
        .appending(path: "posthouse-session-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: dataDirectory, withIntermediateDirectories: true)
    let leftover = dataDirectory.appending(path: "store.sqlite")
    try Data("not a database".utf8).write(to: leftover)
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    engines.openErrors = [.Bug(reason: "the store won't open")]
    let reports = Reports()
    let session = aSession(
        keychain: keychain, engines: engines, reports: reports, dataDirectory: dataDirectory)

    try session.signIn(with: aPair())

    #expect(session.state == .signedIn)
    #expect(!FileManager.default.fileExists(atPath: leftover.path))
    #expect(reports.entries.count == 1)
}

/// The real engine, on a store marked as a later version's.
@MainActor
@Test func aStoreFromANewerVersionAsksForAnUpdateAndIsKept() async throws {
    let dataDirectory = FileManager.default.temporaryDirectory
        .appending(path: "posthouse-session-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    try makeStoreFromANewerVersion(in: dataDirectory)
    let store = dataDirectory.appending(path: "store.sqlite")
    let before = try Data(contentsOf: store)
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    try keychain.save(aPair())
    let session = Session(
        settings: Session.Settings(
            dataDirectory: dataDirectory, serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")),
        keychain: keychain, report: { _, _ in }, wakes: NotificationCenter())

    session.restore()
    #expect(session.state == .needsUpdate)
    #expect(session.engine == nil)
    // The menu's Sign Out is off then, and does nothing if it is called.
    #expect(!session.canSignOut)
    try await session.signOut()

    #expect(session.state == .needsUpdate)
    #expect(try Data(contentsOf: store) == before)
    #expect(try keychain.read() == aPair())
}

/// A store as a later version leaves it: SQLite keeps `user_version` as four
/// big-endian bytes at offset 60 of the file.
private func makeStoreFromANewerVersion(in dataDirectory: URL) throws {
    do {
        _ = try Engine.open(
            config: EngineConfig(
                dataDir: dataDirectory.path, serverUrl: "https://posthouse.invalid",
                app: AppVersion(platform: .mac, version: "0.1.0", build: "1")),
            tokens: aPair(), saveTokens: { _ in }, log: { _, _ in })
    }
    let file = try FileHandle(forUpdating: dataDirectory.appending(path: "store.sqlite"))
    try file.seek(toOffset: 60)
    try file.write(contentsOf: Data([0, 0, 0x03, 0xE7]))
    try file.close()
}

#if canImport(AppKit)
@MainActor
@Test func whenTheMacWakesTheEngineIsTold() throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let wakes = NotificationCenter()
    let session = aSession(keychain: keychain, engines: engines, wakes: wakes)
    try session.signIn(with: aPair())

    wakes.post(name: NSWorkspace.didWakeNotification, object: nil)

    #expect(engines.opened?.engine.wokeCalls == 1)
}
#endif
