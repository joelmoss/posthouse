import Foundation
import Testing

@testable import PosthouseShared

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
    engines.failures = 1
    let reports = Reports()
    let session = aSession(
        keychain: keychain, engines: engines, reports: reports, dataDirectory: dataDirectory)

    try session.signIn(with: aPair())

    #expect(session.state == .signedIn)
    #expect(!FileManager.default.fileExists(atPath: leftover.path))
    #expect(reports.entries.count == 1)
}

// MARK: - Fakes

/// Lets the session's event loop run until `condition` holds, or fails
/// the test after a second.
@MainActor
private func waitUntil(_ condition: () -> Bool) async {
    let deadline = ContinuousClock.now + .seconds(1)
    while !condition() {
        guard ContinuousClock.now < deadline else {
            Issue.record("timed out waiting")
            return
        }
        await Task.yield()
    }
}

private func aPair(refresh: String = "secret-refresh-1") -> TokenPair {
    TokenPair(
        deviceId: UUID(uuidString: "6F9619FF-8B86-D011-B42D-00C04FC964FF")!,
        accessToken: "secret-access-1",
        accessExpiresAt: "2026-12-05T12:00:00Z",
        refreshToken: refresh,
        refreshExpiresAt: "2027-01-05T12:00:00Z"
    )
}

@MainActor
private func aSession(
    keychain: TokenKeychain,
    engines: FakeEngines,
    reports: Reports = Reports(),
    dataDirectory: URL = URL(fileURLWithPath: "/nonexistent/Engine")
) -> Session {
    Session(
        settings: Session.Settings(
            dataDirectory: dataDirectory,
            serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")
        ),
        keychain: keychain,
        report: reports.report,
        open: engines.open
    )
}

/// What `Session` reported, as level and message.
final class Reports: @unchecked Sendable {
    private let lock = NSLock()
    private var _entries: [String] = []

    var entries: [String] { lock.withLock { _entries } }

    var report: @Sendable (LogLevel, String) -> Void {
        { level, message in self.lock.withLock { self._entries.append("\(level) \(message)") } }
    }
}

/// Opens a `FakeEngine` in place of the real one, and keeps what it was
/// opened with, so a test can save tokens and send events through it.
final class FakeEngines: @unchecked Sendable {
    struct Opened {
        let config: EngineConfig
        let tokens: TokenPair
        let saveTokens: @Sendable (TokenPair) throws -> Void
        let events: AsyncStream<EngineEvent>.Continuation
        let engine: FakeEngine
    }

    private(set) var opened: Opened?
    /// Runs as the engine opens, before it returns.
    var onOpen: () -> Void = {}
    /// How many opens fail, as a store that won't open does, before one works.
    var failures = 0

    var open: Session.OpenEngine {
        { config, tokens, saveTokens, _ in
            self.onOpen()
            if self.failures > 0 {
                self.failures -= 1
                throw EngineError.Bug(reason: "the store won't open")
            }
            let engine = FakeEngine()
            let (events, continuation) = AsyncStream.makeStream(of: EngineEvent.self)
            self.opened = Opened(
                config: config, tokens: tokens, saveTokens: saveTokens,
                events: continuation, engine: engine)
            return (engine, events)
        }
    }
}

final class FakeEngine: Engine, @unchecked Sendable {
    private(set) var started = false
    var signOutError: EngineError?
    private(set) var signOutCalls = 0

    init() {
        super.init(noHandle: NoHandle())
    }

    required init(unsafeFromHandle handle: UInt64) {
        fatalError("a fake has no handle")
    }

    override func start() {
        started = true
    }

    override func stop() async {}

    override func signOut() async throws {
        signOutCalls += 1
        if let signOutError { throw signOutError }
    }
}
