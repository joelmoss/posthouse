import AppKit
import Foundation
import PosthouseTestSupport
import SwiftUI
import Testing

@testable import PosthouseShared

// What the sign-in screen says of changes that went with the store when a sign-in ended.

/// A session signed in on its own disk and Keychain, so it can be launched again.
@MainActor
private struct Device {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    let home: URL

    init() throws {
        home = FileManager.default.temporaryDirectory
            .appending(path: "posthouse-lost-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
    }

    func launch() -> Session {
        let session = aSession(
            keychain: keychain, engines: engines, dataDirectory: home.appending(path: "Engine"))
        session.restore()
        return session
    }

    /// Signs in, then the server ends that.
    func revoked(lost: UInt32?) async throws -> Session {
        let session = launch()
        try await session.signIn(with: aPair())
        engines.opened?.events.yield(.signedOut(.deviceRevoked(lost: lost)))
        await waitUntil { session.engine == nil }
        return session
    }

    var files: [String] {
        get throws { try FileManager.default.contentsOfDirectory(atPath: home.path) }
    }
}

@MainActor
@Test func aRevokedDeviceSaysHowManyChangesWereLost() async throws {
    let device = try Device()
    defer { try? FileManager.default.removeItem(at: device.home) }
    let session = try await device.revoked(lost: 3)
    #expect(session.state == .signedOut(.deviceRevoked(lost: 3)))

    let what = [0, 1, 3, nil].map { SignedOutNotice.deviceRevoked(lost: $0).text }
    #expect(!what[0].contains("change"))
    #expect(what[1].contains("A change you made here hadn’t reached the server, and is lost."))
    #expect(what[2].contains("3 changes you made here hadn’t reached the server, and are lost."))
    #expect(what[3].contains("Some changes you made here may not have reached the server"))
}

@MainActor
@Test(arguments: [3, nil] as [UInt32?])
func aLossIsSaidAtEachLaunchUntilTheNextSignIn(lost: UInt32?) async throws {
    let device = try Device()
    defer { try? FileManager.default.removeItem(at: device.home) }
    _ = try await device.revoked(lost: lost)

    for _ in 0..<2 {
        #expect(device.launch().state == .signedOut(.deviceRevoked(lost: lost.map(Int.init))))
    }
    let file = try #require(try device.files.first)
    #expect(try device.files.count == 1)
    // All that is kept.
    let kept = try String(contentsOf: device.home.appending(path: file), encoding: .utf8)
    #expect(kept == lost.map(String.init) ?? "some")

    try await device.launch().signIn(with: aPair())
    #expect(try device.files.isEmpty)
}

@MainActor
@Test func nothingIsKeptWhenNothingWasLost() async throws {
    let device = try Device()
    defer { try? FileManager.default.removeItem(at: device.home) }
    _ = try await device.revoked(lost: 0)

    #expect(try device.files.isEmpty)
    #expect(device.launch().state == .signedOut(nil))
}

/// The server ends the sign-in while the person's own sign-out is on its way.
@MainActor
@Test(
    arguments: [(2, 2, 0), (0, 2, 2), (nil, 2, 0), (nil, nil, 0), (0, nil, nil)]
        as [(Int?, UInt32?, Int?)])
func someoneWhoSignedOutIsToldOnlyOfWhatTheyWerentWarnedOf(
    warnedOf: Int?, lost: UInt32?, told: Int?
) async throws {
    let (session, engine, events) = try aSignedInSession()
    let asking = ReadingTime()
    engine.onSignOut = { try? await asking.wait() }
    engine.signOutError = .SignedOut
    let signOut = Task { try await session.signOut(warnedOf: warnedOf) }
    await waitUntil { asking.begun == 1 }

    events.yield(.signedOut(.deviceRevoked(lost: lost)))
    await waitUntil { session.engine == nil }

    #expect(session.state == .signedOut(.deviceRevoked(lost: told)))
    asking.end()
    _ = try? await signOut.value
}

// MARK: - A change made as the sign-in ends

@MainActor
@Test func aChangeRefusedJustBeforeTheSignInEndsMayHaveBeenLost() async throws {
    for byPerson in [true, false] {
        let (session, engine, events) = try aSignedInSession()
        let message = aMessage()
        engine.threadMessages[message.threadId] = [message]
        engine.flagsRefused = true
        let mailbox = engine.mailbox.id
        if byPerson {
            session.actions.mark(
                .starred, set: true, mailboxID: mailbox, threadID: message.threadId, undo: nil)
            await session.actions.finish()
        } else {
            _ = await session.actions.markRead(mailboxID: mailbox, messageID: message.id)
        }

        events.yield(.signedOut(.deviceRevoked(lost: 0)))
        await waitUntil { session.engine == nil }

        #expect(session.state == .signedOut(.deviceRevoked(lost: byPerson ? nil : 0)))
    }
}

@MainActor
@Test func aChangeStillWaitingAsTheSignInEndsMayHaveBeenLost() async throws {
    let (session, engine, events) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    let keeping = ReadingTime()
    engine.onFlag = { try? await keeping.wait() }
    for flag in [MarkedFlag.starred, .read] {
        session.actions.mark(
            flag, set: true, mailboxID: engine.mailbox.id, threadID: message.threadId, undo: nil)
    }
    await waitUntil { keeping.begun == 1 }
    events.yield(.signedOut(.deviceRevoked(lost: 1)))
    await waitUntil { session.engine == nil }
    #expect(session.state == .signedOut(.deviceRevoked(lost: 1)))

    keeping.end()
    await session.actions.finish()

    #expect(session.state == .signedOut(.deviceRevoked(lost: nil)))
}

// MARK: - The screen

@MainActor
@Test func theSignInScreenGrowsToShowAllOfTheNotice() async throws {
    var heights: [CGFloat] = []
    for lost in [0, 12_345, nil] as [UInt32?] {
        let device = try Device()
        defer { try? FileManager.default.removeItem(at: device.home) }
        let session = try await device.revoked(lost: lost)
        let screen = SignInView(session: session, device: NewDevice(name: "Mac", platform: .mac))
        let view = NSHostingView(rootView: screen)
        heights.append(view.fittingSize.height)
    }
    // Two more lines at least, of about 15 points.
    #expect(heights[1] >= heights[0] + 30)
    #expect(heights[2] >= heights[0] + 30)
}
