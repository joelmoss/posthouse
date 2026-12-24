import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

@MainActor
@Test func openingAThreadShowsItsMessagesWithTheNewestOpen() async throws {
    let (session, engine, _) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600)
    let newest = aMessage(threadID: thread)
    engine.threadMessages[thread] = [older, newest]
    engine.bodies[newest.id] = Body(html: "<p>Hi</p>", hasRemoteContent: false)
    let reader = Reader(session: session)

    reader.open(mailboxID: engine.mailbox.id, threadID: thread)

    #expect(reader.messages.map(\.id) == [older.id, newest.id])
    #expect(!reader.isOpen(older.id))
    #expect(reader.isOpen(newest.id))
    await waitUntil { reader.body(of: newest.id) != .loading }
    #expect(reader.body(of: newest.id) == .loaded(Body(html: "<p>Hi</p>", hasRemoteContent: false)))
    // A closed Message's body isn't asked for.
    #expect(engine.bodyRequests.map(\.messageID) == [newest.id])
}

@MainActor
@Test func clickingAnEarlierMessageOpensItAndAsksForItsBody() async throws {
    let (session, engine, _) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600)
    let newest = aMessage(threadID: thread)
    engine.threadMessages[thread] = [older, newest]
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    // Requests run off the main actor, so two at once could come in either order.
    await waitUntil { engine.bodyRequests.count == 1 }

    reader.toggle(older.id)

    #expect(reader.isOpen(older.id))
    #expect(reader.isOpen(newest.id))
    await waitUntil { engine.bodyRequests.count == 2 }
    #expect(engine.bodyRequests.last?.messageID == older.id)
}

@MainActor
@Test func loadImagesAsksForTheBodyAgainWithRemoteContentAllowed() async throws {
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    engine.bodies[message.id] = Body(html: "<img src=x>", hasRemoteContent: true)
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    await waitUntil { reader.body(of: message.id) != .loading }
    #expect(reader.hidesRemoteContent(of: message.id))

    reader.loadImages(of: message.id)

    #expect(!reader.hidesRemoteContent(of: message.id))
    await waitUntil { engine.bodyRequests.count == 2 }
    #expect(engine.bodyRequests.map(\.allowRemote) == [false, true])

    // Opening another Thread, then this one again, hides them again.
    reader.open(mailboxID: engine.mailbox.id, threadID: UUID())
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    await waitUntil { engine.bodyRequests.count == 3 }
    #expect(engine.bodyRequests.last?.allowRemote == false)
}

@MainActor
@Test func aThreadThatLeavesItsViewStaysAndNewMailInItAppearsOpen() async throws {
    let (session, engine, events) = try aSignedInSession()
    let first = aMessage()
    engine.inboxRows = []
    engine.threadMessages[first.threadId] = [first]
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: first.threadId)
    var reloads = 0
    reader.onReload = { reloads += 1 }

    let reply = aMessage(threadID: first.threadId)
    engine.threadMessages[first.threadId] = [first, reply]
    events.yield(.viewsChanged([engine.inbox]))
    await waitUntil { reloads == 1 }

    #expect(reader.shown?.threadID == first.threadId)
    #expect(reader.messages.map(\.id) == [first.id, reply.id])
    #expect(reader.isOpen(first.id))
    #expect(reader.isOpen(reply.id))
}

@MainActor
@Test func openingTheShownThreadAgainKeepsItAsItIs() async throws {
    let (session, engine, _) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600)
    let newest = aMessage(threadID: thread)
    engine.threadMessages[thread] = [older, newest]
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    reader.toggle(older.id)
    await waitUntil { engine.bodyRequests.count == 2 }

    reader.open(mailboxID: engine.mailbox.id, threadID: thread)

    #expect(reader.isOpen(older.id))
    #expect(engine.bodyRequests.count == 2)
}

@MainActor
@Test func theNewestOpensWhenTheOpenMessageGoes() async throws {
    let (session, engine, events) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600)
    let newest = aMessage(threadID: thread)
    engine.threadMessages[thread] = [older, newest]
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    var reloads = 0
    reader.onReload = { reloads += 1 }

    engine.threadMessages[thread] = [older]
    events.yield(.viewsChanged([engine.inbox]))
    await waitUntil { reloads == 1 }

    #expect(reader.isOpen(older.id))
}

@MainActor
@Test func aBodyThatCouldntDownloadTriesAgainOnceSynced() async throws {
    let (session, engine, events) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    await waitUntil { reader.body(of: message.id) == .failed(.offline) }

    engine.bodies[message.id] = Body(html: "<p>Hi</p>", hasRemoteContent: false)
    events.yield(.status(.idle))

    await waitUntil { reader.body(of: message.id) != .failed(.offline) }
    await waitUntil { reader.body(of: message.id) != .loading }
    #expect(
        reader.body(of: message.id) == .loaded(Body(html: "<p>Hi</p>", hasRemoteContent: false)))
}

// MARK: - Marking as Read

@MainActor
@Test func aBodyOnScreenForASecondBecomesRead() async throws {
    let (session, engine, _) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600)
    let newest = aMessage(threadID: thread)
    engine.threadMessages[thread] = [older, newest]
    let time = ReadingTime()
    let reader = Reader(session: session, readingTime: time.wait)
    reader.open(mailboxID: engine.mailbox.id, threadID: thread)

    reader.onScreen = [newest.id]
    await waitUntil { time.begun == 1 }
    await session.actions.finish()
    #expect(engine.flagChanges.isEmpty)
    time.end()

    await waitUntil { !engine.flagChanges.isEmpty }
    #expect(engine.flagChanges == [.init([newest.id], .read, true)])
}

@MainActor
@Test func aBodyThatLeavesWithinASecondStaysUnread() async throws {
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    let time = ReadingTime()
    let reader = Reader(session: session, readingTime: time.wait)
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    reader.onScreen = [message.id]
    await waitUntil { time.begun == 1 }

    // Another Thread opens in its place.
    reader.open(mailboxID: engine.mailbox.id, threadID: UUID())
    await waitUntil { time.cancelled == 1 }
    time.end()
    await session.actions.finish()
    #expect(engine.flagChanges.isEmpty)

    // Its second starts again from nothing.
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    reader.onScreen = [message.id]
    await waitUntil { time.begun == 2 }
}

@MainActor
@Test func aMessageMarkedUnreadWhileOnScreenStaysUnreadUntilOpenedAgain() async throws {
    let (session, engine, events) = try aSignedInSession()
    let message = aMessage()
    let thread = message.threadId
    engine.threadMessages[thread] = [message]
    let time = ReadingTime()
    let reader = Reader(session: session, readingTime: time.wait)
    reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    reader.onScreen = [message.id]
    await waitUntil { time.begun == 1 }

    // Marked as read, then unread, all within the second.
    for expected in [[Flag.read], []] {
        session.actions.mark(
            .read, set: nil, mailboxID: engine.mailbox.id, threadID: thread, undo: nil)
        await session.actions.finish()
        events.yield(.viewsChanged([]))
        await waitUntil { reader.messages[0].flags == expected }
    }
    // Scrolled away and back.
    reader.onScreen = []
    reader.onScreen = [message.id]
    #expect(time.cancelled == 1)
    #expect(time.begun == 1)

    reader.open(mailboxID: engine.mailbox.id, threadID: UUID())
    reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    reader.onScreen = [message.id]
    await waitUntil { time.begun == 2 }
}

/// Its body is loading, or below the fold.
@MainActor
@Test func aMessageMarkedUnreadBeforeItsBodyShowsStaysUnread() async throws {
    for readAsItOpens in [true, false] {
        let (session, engine, events) = try aSignedInSession()
        let thread = UUID()
        let older = aMessage(threadID: thread, receivedAt: .now - 3600)
        let newest = aMessage(threadID: thread, flags: readAsItOpens ? [.read] : [])
        engine.threadMessages[thread] = [older, newest]
        let time = ReadingTime()
        let reader = Reader(session: session, readingTime: time.wait)
        reader.open(mailboxID: engine.mailbox.id, threadID: thread)
        reader.toggle(older.id)
        for flags in readAsItOpens ? [[]] : [[Flag.read], []] {
            engine.threadMessages[thread]?[1].flags = flags
            events.yield(.viewsChanged([]))
            await waitUntil { reader.messages[1].flags == flags }
        }

        // A wait for the newest would begin, though cancelled, before the older's.
        reader.onScreen = [newest.id]
        reader.onScreen = [older.id]
        await waitUntil { time.begun >= 1 }
        time.end()
        await waitUntil { !engine.flagChanges.isEmpty }
        await session.actions.finish()

        #expect(time.begun == 1)
        #expect(engine.flagChanges == [.init([older.id], .read, true)])
    }
}

@MainActor
@Test func anAutomaticMarkThatFailsIsQuietAndTriedAgainOnceBackOnScreen() async throws {
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    engine.failNextFlag = true
    var failures = 0
    session.actions.onFailure = { failures += 1 }
    let time = ReadingTime()
    let reader = Reader(session: session, readingTime: time.wait)
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    reader.onScreen = [message.id]
    await waitUntil { time.begun == 1 }
    time.end()
    await waitUntil { !engine.failNextFlag }
    await session.actions.finish()
    // The reader hears that it failed next.
    for _ in 0..<10 { await Task.yield() }
    #expect(failures == 0)
    #expect(engine.flagChanges.isEmpty)

    reader.onScreen = []
    reader.onScreen = [message.id]
    await waitUntil { time.begun == 2 }
    time.end()

    await waitUntil { !engine.flagChanges.isEmpty }
    #expect(engine.flagChanges == [.init([message.id], .read, true)])
}

@MainActor
@Test func readingStopsWhileSigningOutAndStartsAgainIfItFails() async throws {
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    let time = ReadingTime()
    let reader = Reader(session: session, readingTime: time.wait)
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    reader.onScreen = [message.id]
    await waitUntil { time.begun == 1 }
    let asking = ReadingTime()
    engine.onSignOut = { try? await asking.wait() }
    engine.signOutError = .Offline

    let signOut = Task { try await session.signOut(warnedOf: 0) }
    await waitUntil { time.cancelled == 1 && asking.begun == 1 }
    asking.end()
    _ = try? await signOut.value

    await waitUntil { time.begun == 2 }
}
