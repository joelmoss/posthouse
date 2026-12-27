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
@Test func signingInKeepsThePairBeforeStartingTheEngine() async throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    var savedWhenStarted: TokenPair?
    engines.onStart = { savedWhenStarted = try? keychain.read() }
    let session = aSession(keychain: keychain, engines: engines)

    try await session.signIn(with: aPair())

    #expect(savedWhenStarted == aPair())
    // The engine checks the store is this User's as it opens.
    #expect(engines.opened?.config.signedIn == FakeAuth.signedIn)
    #expect(engines.opened?.engine.started == true)
    #expect(session.state == .signedIn)
}

@MainActor
@Test func aRefreshedPairIsKeptAndAFailedSaveIsReportedAsAnError() async throws {
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: items)
    let engines = FakeEngines()
    let reports = Reports()
    let session = aSession(keychain: keychain, engines: engines, reports: reports)
    try await session.signIn(with: aPair(refresh: "secret-refresh-1"))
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
    try await session.signIn(with: aPair())
    let events = try #require(engines.opened?.events)

    events.yield(.status(.syncing))
    await waitUntil { session.status == .syncing }

    events.yield(.signedOut(.deviceRevoked(lost: 0)))
    await waitUntil { session.state != .signedIn }

    #expect(session.state == .signedOut(.deviceRevoked(lost: 0)))
    #expect(session.engine == nil)
    #expect(try keychain.read() == nil)
}

@MainActor
@Test func signingOutOfflineThrowsAndStaysSignedIn() async throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let session = aSession(keychain: keychain, engines: engines)
    try await session.signIn(with: aPair())
    let engine = try #require(engines.opened?.engine)
    engine.signOutError = .Offline

    await #expect(throws: EngineError.Offline) { try await session.signOut(warnedOf: 0) }

    #expect(engine.signOutCalls == 1)
    #expect(session.state == .signedIn)
    #expect(try keychain.read() == aPair())
}

// MARK: - Mail that won't open at launch

/// The real engine, on a file that isn't a database. Its reason goes to Sentry.
@MainActor
@Test func atLaunchAStoreThatWontOpenIsKeptWithItsTokens() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    try Data("ada@example.org says hello".utf8).write(to: store)
    let before = try Data(contentsOf: store)
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    try keychain.save(aPair())
    let reports = Reports()
    let session = Session(
        settings: Session.Settings(
            dataDirectory: dataDirectory, serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")),
        keychain: keychain, report: reports.report, wakes: NotificationCenter())

    session.restore()
    #expect(session.state == .mailWontOpen)
    #expect(session.mailProblem == .wontOpen)
    #expect(session.lastFailedTry == nil)
    await session.openMailAgain()

    #expect(session.state == .mailWontOpen)
    #expect(session.lastFailedTry != nil)
    #expect(session.mailRepair == nil)
    #expect(try Data(contentsOf: store) == before)
    #expect(try keychain.read() == aPair())
    // One error, and a try again is only a breadcrumb.
    #expect(reports.entries.map { $0.prefix(5) } == ["error", "warn "])
    for entry in reports.entries {
        #expect(!entry.contains(dataDirectory.lastPathComponent) && !entry.contains("ada"))
    }
}

@MainActor
@Test func tryingAgainOpensTheMailWithTheSameTokensOnceItCan() async throws {
    let (session, engines, keychain, store) = try aSessionWhoseMailWontOpen()
    defer { try? FileManager.default.removeItem(at: store.deletingLastPathComponent()) }

    await session.openMailAgain()

    #expect(session.state == .signedIn)
    #expect(engines.opened?.tokens == aPair())
    #expect(engines.opened?.config.signedIn == nil)
    #expect(engines.opened?.engine.started == true)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
    #expect(try keychain.read() == aPair())
}

@MainActor
@Test func tryingAgainOnAStoreFromANewerVersionAsksForAnUpdate() async throws {
    let (session, engines, _, store) = try aSessionWhoseMailWontOpen()
    defer { try? FileManager.default.removeItem(at: store.deletingLastPathComponent()) }
    engines.openErrors = [.StoreTooNew]

    await session.openMailAgain()

    #expect(session.state == .needsUpdate)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
    // Nothing on the update screen can delete it.
    await session.deleteMailAndSyncAgain()
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

@MainActor
@Test func deletingMailThatWontOpenSyncsAfreshWithTheSameTokens() async throws {
    let (session, engines, keychain, store) = try aSessionWhoseMailWontOpen()
    let dataDirectory = store.deletingLastPathComponent()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    engines.openErrors = [.Bug(reason: "the store won't open")]
    var folderWhenOpened = true
    engines.onOpen = {
        folderWhenOpened = FileManager.default.fileExists(atPath: dataDirectory.path)
    }

    await session.deleteMailAndSyncAgain()

    #expect(!folderWhenOpened)
    #expect(try movedAside(from: dataDirectory).isEmpty)
    #expect(session.state == .signedIn)
    #expect(engines.opened?.tokens == aPair())
    #expect(engines.opened?.engine.started == true)
    #expect(try keychain.read() == aPair())
}

@MainActor
@Test func mailThatWontOpenOrDeleteIsAllKept() async throws {
    let (session, engines, keychain, store) = try aSessionWhoseMailWontOpen()
    let dataDirectory = store.deletingLastPathComponent()
    let manager = FileManager.default
    defer {
        try? manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: dataDirectory.path)
        try? manager.removeItem(at: dataDirectory)
    }
    // A body goes first or last, whichever the system picks: neither may go without the store.
    let body = dataDirectory.appending(path: "bodies/one")
    try manager.createDirectory(
        at: body.deletingLastPathComponent(), withIntermediateDirectories: true)
    try Data("a body".utf8).write(to: body)
    try manager.setAttributes([.posixPermissions: 0o555], ofItemAtPath: dataDirectory.path)
    engines.openErrors = [.Bug(reason: "the store won't open")]

    await session.deleteMailAndSyncAgain()

    #expect(session.state == .mailWontOpen)
    #expect(session.mailProblem == .wontDelete)
    #expect(session.lastFailedTry != nil)
    #expect(engines.opened == nil)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
    #expect(manager.fileExists(atPath: body.path))
    #expect(try keychain.read() == aPair())
}

@MainActor
@Test func aFreshStoreThatWontOpenEitherSaysTheOldMailIsGone() async throws {
    let reports = Reports()
    let (session, engines, keychain, store) = try aSessionWhoseMailWontOpen(reports: reports)
    defer { try? FileManager.default.removeItem(at: store.deletingLastPathComponent()) }
    engines.openErrors = Array(repeating: .Bug(reason: "the disk is full"), count: 3)

    await session.deleteMailAndSyncAgain()
    #expect(session.mailProblem == .wontStartAfresh)
    // An error of its own, which says that the old mail has gone.
    #expect(reports.entries.last?.hasPrefix("error deleted the mail kept here, then") == true)
    #expect(reports.entries.filter { $0.hasPrefix("error") }.count == 2)
    await session.openMailAgain()
    #expect(reports.entries.last?.hasPrefix("warn still couldn't open a new store") == true)

    #expect(session.state == .mailWontOpen)
    #expect(session.mailProblem == .wontStartAfresh)
    #expect(!FileManager.default.fileExists(atPath: store.path))
    #expect(try keychain.read() == aPair())
}

/// What stopped it opening passed after the person was asked, or before they answered.
@MainActor
@Test func deletingMailThatNowOpensUsesItAndDeletesNothing() async throws {
    let (session, engines, _, store) = try aSessionWhoseMailWontOpen()
    defer { try? FileManager.default.removeItem(at: store.deletingLastPathComponent()) }

    await session.deleteMailAndSyncAgain()

    #expect(session.state == .signedIn)
    #expect(engines.opened?.engine.started == true)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

@MainActor
@Test func deletingMailThatANewerVersionTurnsOutToHaveUsedAsksForAnUpdate() async throws {
    let (session, engines, keychain, store) = try aSessionWhoseMailWontOpen()
    defer { try? FileManager.default.removeItem(at: store.deletingLastPathComponent()) }
    engines.openErrors = [.StoreTooNew]

    await session.deleteMailAndSyncAgain()

    #expect(session.state == .needsUpdate)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
    #expect(try keychain.read() == aPair())
}

/// The store has gone, and a folder of bodies beside it won't.
@MainActor
@Test func whatAnEarlierDeleteLeftDoesntStopTheNext() async throws {
    let manager = FileManager.default
    var leftover = URL(fileURLWithPath: "/nonexistent")
    var bodies = leftover
    // Before the launch, whose clean-up looks for it.
    let (session, engines, _, store) = try aSessionWhoseMailWontOpen { dataDirectory in
        leftover = dataDirectory.appendingPathExtension("deleting")
        bodies = leftover.appending(path: "bodies")
        try manager.createDirectory(at: bodies, withIntermediateDirectories: true)
        try Data("a body".utf8).write(to: bodies.appending(path: "one"))
        try manager.setAttributes([.posixPermissions: 0o555], ofItemAtPath: bodies.path)
    }
    let dataDirectory = store.deletingLastPathComponent()
    defer {
        try? manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: bodies.path)
        try? manager.removeItem(at: leftover)
        try? manager.removeItem(at: dataDirectory)
    }
    engines.openErrors = [.Bug(reason: "the store won't open")]

    await session.deleteMailAndSyncAgain()

    #expect(session.state == .signedIn)
    #expect(!manager.fileExists(atPath: store.path))
}

/// The store won't delete, then its folder won't go back. The person is told that the mail is still
/// there, so it must be, however often the app is tried or opened before it can go back.
@MainActor
@Test(arguments: [true, false])
func mailThatWontDeleteOrGoBackIsPutBackOnceItCanBe(relaunching: Bool) async throws {
    let manager = FileManager.default
    let parent = manager.temporaryDirectory.appending(path: "posthouse-\(UUID().uuidString)")
    let (session, engines, keychain, store) = try aSessionWhoseMailWontOpen(in: parent)
    let dataDirectory = store.deletingLastPathComponent()
    defer {
        try? manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: parent.path)
        try? manager.removeItem(at: parent)
    }
    session.removeStore = { _ in
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o555], ofItemAtPath: parent.path)
        throw CocoaError(.fileWriteNoPermission)
    }
    engines.openErrors = [.Bug(reason: "the store won't open")]

    await session.deleteMailAndSyncAgain()

    #expect(session.state == .mailWontOpen)
    #expect(session.mailProblem == .wontPutBack)
    #expect(!manager.fileExists(atPath: dataDirectory.path))
    // Nothing opens a new store in its place.
    await session.openMailAgain()
    #expect(session.mailProblem == .wontPutBack)
    let blocked = aSession(keychain: keychain, engines: engines, dataDirectory: dataDirectory)
    blocked.restore()
    #expect(blocked.state == .mailWontOpen)
    #expect(blocked.mailProblem == .wontPutBack)
    #expect(engines.opened == nil)

    try manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: parent.path)
    if relaunching {
        let next = aSession(keychain: keychain, engines: engines, dataDirectory: dataDirectory)
        next.restore()
        #expect(next.state == .signedIn)
    } else {
        await session.openMailAgain()
        #expect(session.state == .signedIn)
    }

    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

/// The app quit before the store itself went. The mail can't be told from mail the person was told
/// is kept, so it goes back, over anything with no store in it.
@MainActor
@Test(arguments: [true, false])
func aSignInPutsBackMailWhoseDeleteNeverFinished(somethingInItsPlace: Bool) async throws {
    let (dataDirectory, store) = try aKeptStore()
    let manager = FileManager.default
    defer { try? manager.removeItem(at: dataDirectory) }
    try manager.moveItem(
        at: dataDirectory, to: dataDirectory.appendingPathExtension("deleting-1"))
    if somethingInItsPlace {
        try manager.createDirectory(
            at: dataDirectory.appending(path: "bodies"), withIntermediateDirectories: true)
    }
    let engines = FakeEngines()
    let session = aSession(
        keychain: TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems()),
        engines: engines, dataDirectory: dataDirectory)
    var storeWhenOpened = false
    engines.onOpen = { storeWhenOpened = manager.fileExists(atPath: store.path) }

    try await session.signIn(with: aPair())

    #expect(storeWhenOpened)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
    DataDirectory.finishDeleting(dataDirectory) { _, message in Issue.record("\(message)") }
    #expect(try movedAside(from: dataDirectory).isEmpty)
}

/// It fails rather than make a new store in the place of one that is still there.
@MainActor
@Test func aSignInFailsWhileMailMovedAsideWontGoBack() async throws {
    let manager = FileManager.default
    let parent = manager.temporaryDirectory.appending(path: "posthouse-\(UUID().uuidString)")
    let (dataDirectory, store) = try aKeptStore(in: parent)
    let aside = dataDirectory.appendingPathExtension("deleting-1")
    try manager.moveItem(at: dataDirectory, to: aside)
    try manager.setAttributes([.posixPermissions: 0o555], ofItemAtPath: parent.path)
    defer {
        try? manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: parent.path)
        try? manager.removeItem(at: parent)
    }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)

    await #expect(throws: DataDirectory.NotPutBack.self) {
        try await session.signIn(with: aPair())
    }
    await waitUntil { auth.signedOut == [aPair()] }

    #expect(session.state == .signedOut(nil))
    #expect(auth.checks == 0)
    #expect(engines.opened == nil)
    #expect(try keychain.read() == nil)
    #expect(!manager.fileExists(atPath: dataDirectory.path))
    #expect(manager.fileExists(atPath: aside.appending(path: store.lastPathComponent).path))
}

/// A launch opens a store without asking the server whose it is, so it never puts back one that
/// wasn't beside its own tokens.
@MainActor
@Test func aLaunchNeverOpensMailMovedAsideThatMayBeSomeoneElses() async throws {
    let (dataDirectory, store) = try aKeptStore()
    let manager = FileManager.default
    let aside = dataDirectory.appendingPathExtension("deleting-1")
    try manager.moveItem(at: dataDirectory, to: aside)
    defer { for folder in [dataDirectory, aside] { try? manager.removeItem(at: folder) } }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    try keychain.save(aPair())
    let session = aSession(
        keychain: keychain, engines: FakeEngines(), dataDirectory: dataDirectory)

    session.restore()

    #expect(session.state == .signedIn)
    #expect(!manager.fileExists(atPath: store.path))
    #expect(try Data(contentsOf: aside.appending(path: "store.sqlite")) == Data("kept".utf8))
}

/// One store in place, and another moved aside, which may be someone else's. Deleting the first
/// starts afresh, in that try or a later one.
@MainActor
@Test(arguments: ["", aPair().deviceId.uuidString + "-"])
func deletingMailNeverBringsOtherMailBack(device: String) async throws {
    let manager = FileManager.default
    var aside = URL(fileURLWithPath: "/nonexistent")
    let (session, engines, _, store) = try aSessionWhoseMailWontOpen { dataDirectory in
        aside = dataDirectory.appendingPathExtension("deleting-\(device)1")
        try manager.createDirectory(at: aside, withIntermediateDirectories: true)
        try Data("other".utf8).write(to: aside.appending(path: "store.sqlite"))
    }
    defer {
        for folder in [store.deletingLastPathComponent(), aside] {
            try? manager.removeItem(at: folder)
        }
    }
    engines.openErrors = Array(repeating: .Bug(reason: "it won't open"), count: 2)

    await session.deleteMailAndSyncAgain()
    #expect(session.mailProblem == .wontStartAfresh)
    #expect(!manager.fileExists(atPath: store.path))
    await session.openMailAgain()

    #expect(session.state == .signedIn)
    #expect(!manager.fileExists(atPath: store.path))
    #expect(try Data(contentsOf: aside.appending(path: "store.sqlite")) == Data("other".utf8))
}

/// The folder can't be listed, and this run has moved nothing aside, so nothing says there is mail
/// to put back.
@MainActor
@Test func aLaunchThatCantLookForMailMovedAsideReportsItAndGoesOn() throws {
    let manager = FileManager.default
    let parent = manager.temporaryDirectory.appending(path: "posthouse-\(UUID().uuidString)")
    try manager.createDirectory(at: parent, withIntermediateDirectories: true)
    try manager.setAttributes([.posixPermissions: 0o300], ofItemAtPath: parent.path)
    defer {
        try? manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: parent.path)
        try? manager.removeItem(at: parent)
    }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    try keychain.save(aPair())
    let reports = Reports()
    let session = aSession(
        keychain: keychain, engines: FakeEngines(), reports: reports,
        dataDirectory: parent.appending(path: "engine"))

    session.restore()

    #expect(session.state == .signedIn)
    #expect(
        reports.entries.contains {
            $0.hasPrefix("error couldn't look for a store that was moved aside")
        })
}

/// This run knows where the mail is, so it neither needs to list the folder nor goes on without it.
@MainActor
@Test func mailThisRunMovedAsideIsFoundWithoutLookingForIt() async throws {
    let manager = FileManager.default
    let parent = manager.temporaryDirectory.appending(path: "posthouse-\(UUID().uuidString)")
    let (session, engines, _, store) = try aSessionWhoseMailWontOpen(in: parent)
    let allow = { (mode: Int) in
        try manager.setAttributes([.posixPermissions: mode], ofItemAtPath: parent.path)
    }
    defer {
        try? allow(0o755)
        try? manager.removeItem(at: parent)
    }
    session.removeStore = { _ in
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o000], ofItemAtPath: parent.path)
        throw CocoaError(.fileWriteNoPermission)
    }
    engines.openErrors = [.Bug(reason: "the store won't open")]
    await session.deleteMailAndSyncAgain()
    #expect(session.mailProblem == .wontPutBack)

    await session.openMailAgain()
    #expect(session.mailProblem == .wontPutBack)
    #expect(engines.opened == nil)
    try allow(0o300)
    await session.openMailAgain()

    #expect(session.state == .signedIn)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

/// The database has gone, and its changes haven't. The engine won't open that, so it is mail to
/// keep, until the person has it deleted. What a delete leaves of a whole store isn't.
@MainActor
@Test func aWALWithNoDatabaseIsMailUntilItIsDeleted() async throws {
    let manager = FileManager.default
    let parent = manager.temporaryDirectory.appending(path: "posthouse-\(UUID().uuidString)")
    let (dataDirectory, store) = try aKeptStore(in: parent)
    let wal = dataDirectory.appending(path: "store.sqlite-wal")
    try manager.moveItem(at: store, to: wal)
    let left = dataDirectory.appendingPathExtension("deleting-1")
    try manager.createDirectory(at: left, withIntermediateDirectories: true)
    try Data("agreed".utf8).write(to: left.appending(path: "store.sqlite-wal"))
    defer {
        try? manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: parent.path)
        try? manager.removeItem(at: parent)
    }
    let ignore = { (_: LogLevel, _: String) in }

    // It won't delete, nor go back.
    #expect(throws: DataDirectory.NotPutBack.self) {
        try DataDirectory.delete(
            dataDirectory, device: nil,
            removeStore: { file in
                #expect(file.lastPathComponent == "store.sqlite-wal")
                try manager.setAttributes([.posixPermissions: 0o555], ofItemAtPath: parent.path)
                throw CocoaError(.fileWriteNoPermission)
            }, report: ignore)
    }
    try manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: parent.path)
    DataDirectory.finishDeleting(dataDirectory, report: ignore)
    #expect(!manager.fileExists(atPath: left.path))
    #expect(try DataDirectory.putBack(dataDirectory, device: nil, known: nil, report: ignore))
    #expect(try Data(contentsOf: wal) == Data("kept".utf8))

    try DataDirectory.delete(dataDirectory, device: nil, report: ignore)
    #expect(try manager.contentsOfDirectory(atPath: parent.path).isEmpty)
    #expect(try !DataDirectory.putBack(dataDirectory, device: nil, known: nil, report: ignore))
}

/// The app quit once the store had gone, so only bodies are left. A store is never cleared, even
/// one with another in its place.
@MainActor
@Test func aLaunchClearsWhatADeleteLeftButNeverAStore() async throws {
    let (dataDirectory, store) = try aKeptStore()
    let manager = FileManager.default
    let leftover = dataDirectory.appendingPathExtension("deleting-2")
    try manager.createDirectory(
        at: leftover.appending(path: "bodies"), withIntermediateDirectories: true)
    let other = dataDirectory.appendingPathExtension("deleting-1")
    try manager.createDirectory(at: other, withIntermediateDirectories: true)
    try Data("other".utf8).write(to: other.appending(path: "store.sqlite"))
    defer {
        for folder in [dataDirectory, leftover, other] { try? manager.removeItem(at: folder) }
    }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let session = aSession(
        keychain: keychain, engines: FakeEngines(), dataDirectory: dataDirectory)

    session.restore()
    await waitUntil { !manager.fileExists(atPath: leftover.path) }

    #expect(try Data(contentsOf: store) == Data("kept".utf8))
    #expect(try Data(contentsOf: other.appending(path: "store.sqlite")) == Data("other".utf8))
}

/// The launch's clean-up is held up as it reports a folder that won't delete.
@MainActor
@Test func aDeleteWaitsForTheLaunchsCleanUp() async throws {
    let (dataDirectory, store) = try aKeptStore()
    let manager = FileManager.default
    let leftover = dataDirectory.appendingPathExtension("deleting-1")
    let bodies = leftover.appending(path: "bodies")
    try manager.createDirectory(at: bodies, withIntermediateDirectories: true)
    try Data("a body".utf8).write(to: bodies.appending(path: "one"))
    try manager.setAttributes([.posixPermissions: 0o555], ofItemAtPath: bodies.path)
    defer {
        try? manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: bodies.path)
        try? manager.removeItem(at: leftover)
        try? manager.removeItem(at: dataDirectory)
    }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    try keychain.save(aPair())
    let engines = FakeEngines()
    engines.openErrors = Array(repeating: .Bug(reason: "the store won't open"), count: 2)
    let reports = Reports()
    let finish = DispatchSemaphore(value: 0)
    let session = Session(
        settings: Session.Settings(
            dataDirectory: dataDirectory, serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")),
        keychain: keychain,
        report: { level, message in
            reports.report(level, message)
            if message.contains("what is left") { finish.wait() }
        },
        wakes: NotificationCenter(), makeAuth: { _, _ in FakeAuth() }, open: engines.open)
    session.restore()
    await waitUntil { reports.entries.contains { $0.contains("what is left") } }

    let deleting = Task { await session.deleteMailAndSyncAgain() }
    await waitUntil { engines.openErrors.isEmpty }
    try await Task.sleep(for: .milliseconds(200))
    #expect(manager.fileExists(atPath: store.path))
    #expect(session.mailRepair == .deleting)

    finish.signal()
    await deleting.value
    #expect(session.state == .signedIn)
    #expect(!manager.fileExists(atPath: store.path))
}

/// The folders a delete moved aside, and hasn't deleted or put back.
private func movedAside(from dataDirectory: URL) throws -> [String] {
    try FileManager.default
        .contentsOfDirectory(atPath: dataDirectory.deletingLastPathComponent().path)
        .filter { $0.hasPrefix(dataDirectory.lastPathComponent + ".") }
}

/// A launch with a saved pair, whose engine wouldn't open the store.
@MainActor
private func aSessionWhoseMailWontOpen(
    in parent: URL = FileManager.default.temporaryDirectory, reports: Reports = Reports(),
    beforeLaunch: (_ dataDirectory: URL) throws -> Void = { _ in }
) throws -> (Session, FakeEngines, TokenKeychain, URL) {
    let (dataDirectory, store) = try aKeptStore(in: parent)
    try beforeLaunch(dataDirectory)
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    try keychain.save(aPair())
    let engines = FakeEngines()
    engines.openErrors = [.Bug(reason: "the store won't open")]
    let session = aSession(
        keychain: keychain, engines: engines, reports: reports, dataDirectory: dataDirectory)
    session.restore()
    #expect(session.state == .mailWontOpen)
    return (session, engines, keychain, store)
}

// MARK: - Mail an earlier sign-in kept

/// The server was restored from a backup and no longer knows the tokens.
@MainActor
@Test func beingToldToSignInAgainDeletesTheTokensAndKeepsTheMail() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let session = aSession(keychain: keychain, engines: engines, dataDirectory: dataDirectory)
    try await session.signIn(with: aPair())

    try #require(engines.opened?.events).yield(.signedOut(.signInAgain))
    await waitUntil { session.state != .signedIn }

    #expect(session.state == .signedOut(.signInAgain))
    #expect(session.engine == nil)
    #expect(try keychain.read() == nil)
    #expect(FileManager.default.fileExists(atPath: store.path))
}

/// Before the answer the pair isn't in the Keychain either: a launch would
/// open the other User's mail with it.
@MainActor
@Test func signingInAsSomeoneElseAsksBeforeDeletingTheirMail() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    auth.kept = .success(.someoneElses(signedIn: FakeAuth.signedIn, addresses: ["ada@example.org"]))
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)

    try await session.signIn(with: aPair())

    #expect(session.keptMail == .someoneElses(addresses: ["ada@example.org"]))
    #expect(session.keptMail?.text.contains("ada@example.org") == true)
    #expect(session.state == .signedOut(nil))
    #expect(engines.opened == nil)
    #expect(try keychain.read() == nil)
    #expect(FileManager.default.fileExists(atPath: store.path))
    // Signing out runs in a task of its own, so any is given time to run.
    try await Task.sleep(for: .milliseconds(100))
    #expect(auth.signedOut.isEmpty)

    var storeWhenOpened = true
    engines.onOpen = { storeWhenOpened = FileManager.default.fileExists(atPath: store.path) }
    engines.openErrors = [.StoreNotConfirmed]
    try await session.deleteKeptMailAndSignIn()

    #expect(session.keptMail == nil)
    #expect(session.state == .signedIn)
    #expect(!storeWhenOpened)
    #expect(engines.opened?.tokens == aPair())
    #expect(try keychain.read() == aPair())
}

@MainActor
@Test func cancellingKeepsTheOtherUsersMailAndSignsTheNewDeviceOut() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    auth.kept = .success(.someoneElses(signedIn: FakeAuth.signedIn, addresses: []))
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)
    try await session.signIn(with: aPair())

    session.cancelSignIn()
    await waitUntil { !auth.signedOut.isEmpty }

    #expect(auth.signedOut == [aPair()])
    #expect(session.keptMail == nil)
    #expect(session.state == .signedOut(nil))
    #expect(engines.opened == nil)
    #expect(try keychain.read() == nil)
    #expect(FileManager.default.fileExists(atPath: store.path))
    // A second answer to the same question does nothing.
    try await session.deleteKeptMailAndSignIn()
    #expect(FileManager.default.fileExists(atPath: store.path))
}

/// The other User's Mailboxes can have gone while a draft of theirs is still here.
@MainActor
@Test func theQuestionAboutKeptMailReadsWithNoAddressToName() {
    let text = KeptMail.someoneElses(addresses: []).text
    #expect(
        text.hasPrefix(
            "Mail or drafts from someone else’s sign-in are kept on this Mac. To sign in, "
                + "Posthouse has to delete them. Changes and drafts that haven’t reached the "
                + "server yet are lost for good."))
    #expect(!text.contains("  ") && !text.contains("for  "))
}

/// First it won't read, then it does: signing in again after Cancel is the
/// retry. Until the store is known to be theirs, the person sees none of it
/// and the pair isn't kept.
@MainActor
@Test(arguments: [true, false])
func aStoreThatFailsToReadHoldsTheSignInUntilItReads(sameUser: Bool) async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    auth.kept = .success(.unreadable(signedIn: FakeAuth.signedIn))
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)

    try await session.signIn(with: aPair())
    #expect(session.keptMail == .unreadable)
    #expect(session.keptMail?.text.contains("else") == false)
    #expect(try keychain.read() == nil)
    session.cancelSignIn()
    await waitUntil { auth.signedOut == [aPair()] }
    #expect(session.keptMail == nil)
    #expect(session.state == .signedOut(nil))

    if sameUser {
        auth.kept = .success(.usable(signedIn: FakeAuth.signedIn))
    } else {
        auth.kept = .success(
            .someoneElses(signedIn: FakeAuth.signedIn, addresses: ["ada@example.org"]))
    }
    try await session.signIn(with: aPair())

    #expect((session.state == .signedIn) == sameUser)
    #expect((engines.opened != nil) == sameUser)
    #expect(try keychain.read() == (sameUser ? aPair() : nil))
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

/// What the person is asked about can change before they answer: a newer version uses it, it reads
/// again and is theirs, or another copy of the app moves it aside and quits.
@MainActor
@Test(arguments: ["newer", "theirs", "moved"])
func deletingKeptMailLooksAtItOnceMoreFirst(change: String) async throws {
    let (dataDirectory, store) = try aKeptStore()
    let manager = FileManager.default
    defer { try? manager.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    auth.kept = .success(.unreadable(signedIn: FakeAuth.signedIn))
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)
    try await session.signIn(with: aPair())

    switch change {
    case "newer":
        engines.openErrors = [.StoreTooNew]
        try await session.deleteKeptMailAndSignIn()
        #expect(session.state == .needsUpdate)
        #expect(try keychain.read() == nil)
    case "theirs":
        try await session.deleteKeptMailAndSignIn()
        #expect(session.state == .signedIn)
        #expect(engines.opened?.config.signedIn == FakeAuth.signedIn)
        #expect(try keychain.read() == aPair())
    default:
        try manager.moveItem(
            at: dataDirectory, to: dataDirectory.appendingPathExtension("deleting-1"))
        await #expect(throws: DataDirectory.MovedAside.self) {
            try await session.deleteKeptMailAndSignIn()
        }
        #expect(session.state == .signedOut(nil))
        #expect(engines.opened == nil)
    }

    #expect(session.keptMail == nil)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

/// It is moved just as the delete begins.
@Test func aDeleteThatFindsNothingKeepsMailMovedAside() throws {
    let (dataDirectory, _) = try aKeptStore()
    let aside = dataDirectory.appendingPathExtension("deleting-1")
    try FileManager.default.moveItem(at: dataDirectory, to: aside)
    defer { try? FileManager.default.removeItem(at: aside) }

    #expect(throws: DataDirectory.MovedAside.self) {
        try DataDirectory.delete(dataDirectory, device: nil) { _, _ in }
    }

    let store = aside.appending(path: "store.sqlite")
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

@MainActor
@Test func anUnreadableStoreCanBeDeletedToSignIn() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    auth.kept = .success(.unreadable(signedIn: FakeAuth.signedIn))
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)
    try await session.signIn(with: aPair())
    engines.openErrors = [.StoreNotConfirmed]

    try await session.deleteKeptMailAndSignIn()

    #expect(session.state == .signedIn)
    #expect(session.keptMail == nil)
    #expect(!FileManager.default.fileExists(atPath: store.path))
    #expect(engines.opened?.config.signedIn == FakeAuth.signedIn)
    #expect(try keychain.read() == aPair())
}

/// The notice says the kept mail hasn't been deleted. Once it has been, a sign-in that then fails
/// must not leave it saying so.
@MainActor
@Test func aSignInThatFailsOnceTheKeptMailIsDeletedNoLongerSaysItIsKept() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)
    try await session.signIn(with: aPair())
    try #require(engines.opened?.events).yield(.signedOut(.signInAgain))
    await waitUntil { session.state != .signedIn }
    auth.kept = .success(.unreadable(signedIn: FakeAuth.signedIn))
    try await session.signIn(with: aPair())
    #expect(session.state == .signedOut(.signInAgain))

    engines.openErrors = [.StoreNotConfirmed, .Bug(reason: "the disk is full")]
    await #expect(throws: EngineError.self) { try await session.deleteKeptMailAndSignIn() }

    #expect(!FileManager.default.fileExists(atPath: store.path))
    #expect(session.state == .signedOut(nil))
}

/// Mail that won't delete is still there, and the notice still says so.
@MainActor
@Test func keptMailThatWontDeleteIsStillSaidToBeKept() async throws {
    let (dataDirectory, store) = try aKeptStore()
    let manager = FileManager.default
    defer {
        try? manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: dataDirectory.path)
        try? manager.removeItem(at: dataDirectory)
    }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)
    try await session.signIn(with: aPair())
    try #require(engines.opened?.events).yield(.signedOut(.signInAgain))
    await waitUntil { session.state != .signedIn }
    auth.kept = .success(.unreadable(signedIn: FakeAuth.signedIn))
    try await session.signIn(with: aPair())

    try manager.setAttributes([.posixPermissions: 0o555], ofItemAtPath: dataDirectory.path)
    engines.openErrors = [.StoreNotConfirmed]
    await #expect(throws: (any Error).self) { try await session.deleteKeptMailAndSignIn() }

    #expect(manager.fileExists(atPath: store.path))
    #expect(session.state == .signedOut(.signInAgain))
}

/// The check said it could be used, then it wouldn't open: launch's "delete
/// and start afresh" isn't for a sign-in.
@MainActor
@Test func aStoreThatFailsBetweenTheCheckAndTheOpenAsksToo() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    engines.openErrors = [.StoreNotConfirmed]
    let auth = FakeAuth()
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)

    try await session.signIn(with: aPair())

    #expect(session.keptMail == .unreadable)
    #expect(session.state == .signedOut(nil))
    #expect(session.engine == nil)
    #expect(engines.opened == nil)
    #expect(try keychain.read() == nil)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

/// Any other failure to open, such as a full disk, fails the sign-in and
/// deletes nothing.
@MainActor
@Test func aSignInWhoseEngineWontOpenFailsAndDeletesNothing() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    engines.openErrors = [.Bug(reason: "the disk is full")]
    let auth = FakeAuth()
    let session = aSession(
        keychain: keychain, engines: engines, dataDirectory: dataDirectory, auth: auth)

    await #expect(throws: EngineError.self) { try await session.signIn(with: aPair()) }
    await waitUntil { auth.signedOut == [aPair()] }

    #expect(engines.opened == nil)
    #expect(try keychain.read() == nil)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

/// A pair an earlier sign-out couldn't delete is from before this sign-in. Once the store has this
/// sign-in's History, a launch with that pair would be told its Device was revoked, and delete it.
@MainActor
@Test func anOldPairThatWontDeleteFailsTheSignInBeforeItLooksAtTheMail() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: items)
    try keychain.save(aPair(refresh: "secret-refresh-old"))
    let engines = FakeEngines()
    let reports = Reports()
    let auth = FakeAuth()
    let session = aSession(
        keychain: keychain, engines: engines, reports: reports, dataDirectory: dataDirectory,
        auth: auth)

    items.fail("delete", with: errSecInteractionNotAllowed)
    await #expect(throws: TokenKeychainError.self) { try await session.signIn(with: aPair()) }
    await waitUntil { auth.signedOut == [aPair()] }

    #expect(auth.checks == 0)
    #expect(engines.opened == nil)
    #expect(session.state == .signedOut(nil))
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
    #expect(reports.entries.count == 1)
    #expect(reports.entries.first?.hasPrefix("error Keychain delete failed") == true)
}

@MainActor
@Test func aSignInWhosePairWontSaveLeavesNoOldPairForTheNextLaunch() async throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }
    let items = FakeSecItems()
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: items)
    try keychain.save(aPair(refresh: "secret-refresh-old"))
    items.fail("update", with: errSecInteractionNotAllowed)
    items.fail("add", with: errSecInteractionNotAllowed)
    let session = aSession(
        keychain: keychain, engines: FakeEngines(), dataDirectory: dataDirectory)
    await #expect(throws: TokenKeychainError.self) { try await session.signIn(with: aPair()) }

    let engines = FakeEngines()
    let next = aSession(keychain: keychain, engines: engines, dataDirectory: dataDirectory)
    next.restore()

    #expect(next.state == .signedOut(nil))
    #expect(engines.opened == nil)
    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

/// Offline, nobody can say whose the kept mail is, so it stays shut.
@MainActor
@Test func aSignInThatCantCheckWhoseMailIsKeptFails() async throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    auth.kept = .failure(.Offline)
    let session = aSession(keychain: keychain, engines: engines, auth: auth)

    await #expect(throws: EngineError.Offline) { try await session.signIn(with: aPair()) }

    #expect(engines.opened == nil)
    #expect(try keychain.read() == nil)
}

@MainActor
@Test func signingInWhereANewerVersionLeftMailAsksForAnUpdate() async throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let auth = FakeAuth()
    auth.kept = .failure(.StoreTooNew)
    let session = aSession(keychain: keychain, engines: engines, auth: auth)

    try await session.signIn(with: aPair())

    #expect(session.state == .needsUpdate)
    #expect(engines.opened == nil)
    #expect(try keychain.read() == nil)
}

/// The real engine refuses a store that isn't known to be the User's, and
/// leaves it.
@Test func theRealEngineOpensOnlyAStoreKnownToBeTheUsers() throws {
    let (dataDirectory, store) = try aKeptStore()
    defer { try? FileManager.default.removeItem(at: dataDirectory) }

    #expect(throws: EngineError.StoreNotConfirmed) {
        _ = try Engine.open(
            config: EngineConfig(
                dataDir: dataDirectory.path, serverUrl: "https://posthouse.invalid",
                app: AppVersion(platform: .mac, version: "0.1.0", build: "1"),
                signedIn: SignedIn(userId: UUID(), history: UUID())),
            tokens: aPair(), saveTokens: { _ in }, log: { _, _ in })
    }

    #expect(try Data(contentsOf: store) == Data("kept".utf8))
}

/// A data directory with a file where the store is.
private func aKeptStore(
    in parent: URL = FileManager.default.temporaryDirectory
) throws -> (dataDirectory: URL, store: URL) {
    let dataDirectory = parent.appending(path: "posthouse-session-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: dataDirectory, withIntermediateDirectories: true)
    let store = dataDirectory.appending(path: "store.sqlite")
    try Data("kept".utf8).write(to: store)
    return (dataDirectory, store)
}

// MARK: - A store from a newer version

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
    _ = try await session.signOut(warnedOf: 0)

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
                app: AppVersion(platform: .mac, version: "0.1.0", build: "1"),
                signedIn: nil),
            tokens: aPair(), saveTokens: { _ in }, log: { _, _ in })
    }
    let file = try FileHandle(forUpdating: dataDirectory.appending(path: "store.sqlite"))
    try file.seek(toOffset: 60)
    try file.write(contentsOf: Data([0, 0, 0x03, 0xE7]))
    try file.close()
}

#if canImport(AppKit)
@MainActor
@Test func whenTheMacWakesTheEngineIsTold() async throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let wakes = NotificationCenter()
    let session = aSession(keychain: keychain, engines: engines, wakes: wakes)
    try await session.signIn(with: aPair())

    wakes.post(name: NSWorkspace.didWakeNotification, object: nil)

    #expect(engines.opened?.engine.wokeCalls == 1)
}
#endif
