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

/// A draft that can't be saved keeps no mail from being read.
@MainActor
@Test(arguments: [SyncStatus.idle, .connecting, .draftsWaiting(retryAt: .now)])
func aBodyThatCouldntDownloadTriesAgainOnceSynced(status: SyncStatus) async throws {
    let (session, engine, events) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    await waitUntil { reader.body(of: message.id) == .failed(.offline) }

    engine.bodies[message.id] = Body(html: "<p>Hi</p>", hasRemoteContent: false)
    events.yield(.status(status))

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

// MARK: - Mail in Trash

/// A reader, and a Thread of Messages an hour apart, those at `trashed` in Trash.
@MainActor
private struct PartlyInTrash {
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let reader: Reader
    let trash = aLabel("Trash", .trash)
    let thread = UUID()
    let messages: [Message]

    init(_ count: Int, trashed: [Int]) throws {
        (session, engine, events) = try aSignedInSession()
        engine.moreLabels = [trash]
        let (thread, trash, inbox) = (thread, trash.id, engine.inboxLabel.id)
        messages = (0..<count).map { n in
            aMessage(
                threadID: thread, receivedAt: .now - Double(count - n) * 3600,
                subject: "Mail \(n)", labels: trashed.contains(n) ? [inbox, trash] : [inbox])
        }
        engine.threadMessages[thread] = messages
        reader = Reader(session: session)
    }

    func open(_ role: LabelRole? = .inbox) {
        reader.open(mailboxID: engine.mailbox.id, threadID: thread, role: role)
    }

    /// Puts these Messages in Trash and takes the rest out, and lets the reader hear.
    func put(inTrash places: [Int]) async {
        for index in engine.threadMessages[thread]!.indices {
            var labels = engine.threadMessages[thread]![index].labels.filter { $0 != trash.id }
            if places.contains(index) { labels.append(trash.id) }
            engine.threadMessages[thread]![index].labels = labels
        }
        await reloaded()
    }

    func reloaded() async {
        var reloads = 0
        reader.onReload = { reloads += 1 }
        events.yield(.viewsChanged([]))
        await waitUntil { reloads == 1 }
    }

    /// Where each Message on show is in the Thread, and which of them are open.
    var shown: [Int] { places(of: reader.messages.map(\.id)) }
    var open: [Int] { places(of: reader.messages.map(\.id).filter(reader.isOpen)) }

    private func places(of ids: [Uuid]) -> [Int] {
        let all = engine.threadMessages[thread]!.map(\.id)
        return ids.map { all.firstIndex(of: $0)! }
    }
}

@MainActor
@Test func aThreadPartlyInTrashShowsTheRestAndOneLineThatShowsWhatIsThere() throws {
    let mail = try PartlyInTrash(4, trashed: [0, 1, 3])
    mail.open()
    #expect(mail.shown == [2] && mail.open == [2])
    #expect(mail.reader.othersText == "3 messages in Trash")
    #expect(mail.reader.subject == "Mail 2")
    #expect(!mail.reader.inTrash)

    mail.reader.toggleOthers()
    #expect(mail.shown == [0, 1, 2, 3] && mail.open == [2])
    // What a command on the Thread is for, and what it is called, stay the same.
    #expect(mail.reader.partMessages.map(\.id) == [mail.messages[2].id])
    #expect(mail.reader.subject == "Mail 2")
    #expect(mail.reader.messages.map(mail.reader.isInTrash) == [true, true, false, true])

    // Closed while the others were on show, it can't be left closed alone.
    mail.reader.toggle(mail.messages[2].id)
    #expect(mail.open.isEmpty)
    mail.reader.toggleOthers()
    #expect(mail.shown == [2] && mail.open == [2])
}

@MainActor
@Test func aThreadOpenedFromTrashShowsWhatIsThereAndALineForTheRest() throws {
    let mail = try PartlyInTrash(3, trashed: [0, 1])
    mail.open(.trash)
    #expect(mail.shown == [0, 1] && mail.open == [1])
    #expect(mail.reader.inTrash)
    #expect(mail.reader.othersText == "1 message not in Trash")

    // Opened from another View, it is shown for the rest.
    mail.open()
    #expect(mail.shown == [2] && !mail.reader.inTrash)
}

@MainActor
@Test func aThreadWhoseFirstReadCameBackEmptyOpensAsItWouldHave() async throws {
    let mail = try PartlyInTrash(4, trashed: [0, 1])
    mail.engine.threadMessages[mail.thread] = []
    mail.open(.trash)
    #expect(mail.reader.messages.isEmpty)

    mail.engine.threadMessages[mail.thread] = mail.messages
    await mail.reloaded()

    #expect(mail.shown == [0, 1] && mail.open == [1])
    #expect(!mail.reader.showsOthers && mail.reader.othersText == "2 messages not in Trash")
}

@MainActor
@Test func aMessageDeletedLeavesTheReaderAndComesBackAsItWas() async throws {
    let mail = try PartlyInTrash(3, trashed: [])
    mail.open()
    #expect(mail.reader.othersText == nil)

    await mail.put(inTrash: [2])
    #expect(mail.shown == [0, 1] && mail.open == [1])
    #expect(mail.reader.othersText == "1 message in Trash")
    await mail.put(inTrash: [0, 2])
    #expect(mail.shown == [1])

    // The oldest was closed, and the newest open.
    await mail.put(inTrash: [])
    #expect(mail.shown == [0, 1, 2] && mail.open == [1, 2])
    #expect(mail.reader.othersText == nil)
}

/// The rest of the Thread stays where it is.
@MainActor
@Test func aReplyToADeletedThreadShowsAloneWithALineForTheRest() async throws {
    let mail = try PartlyInTrash(2, trashed: [0, 1])
    let reply = aMessage(threadID: mail.thread, labels: [mail.engine.inboxLabel.id])
    mail.engine.threadMessages[mail.thread]!.append(reply)

    mail.open()

    #expect(mail.shown == [2] && mail.open == [2])
    #expect(mail.reader.othersText == "2 messages in Trash")
}

/// As when another Device deletes it.
@MainActor
@Test func aThreadDeletedWhileItIsReadStaysAndAReplyTakesNothingOffTheScreen() async throws {
    let mail = try PartlyInTrash(2, trashed: [])
    mail.open()
    await mail.put(inTrash: [0, 1])
    #expect(mail.shown == [0, 1] && mail.reader.inTrash)
    #expect(mail.reader.othersText == nil)

    let reply = aMessage(threadID: mail.thread, labels: [mail.engine.inboxLabel.id])
    mail.engine.threadMessages[mail.thread]!.append(reply)
    await mail.reloaded()

    #expect(mail.shown == [0, 1, 2] && mail.open == [1, 2])
    #expect(!mail.reader.inTrash)
    #expect(mail.reader.othersText == "2 messages in Trash" && mail.reader.showsOthers)
}

@MainActor
@Test func aMailboxWithNoTrashShowsEveryMessage() throws {
    let mail = try PartlyInTrash(2, trashed: [])
    mail.engine.moreLabels = []
    mail.open()
    #expect(mail.shown == [0, 1] && mail.reader.othersText == nil && !mail.reader.inTrash)
}

// MARK: - Following a Message to another Thread

/// A reader on a Thread, whose Mailbox has a Junk.
@MainActor
private struct Reading {
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let reader: Reader
    let junk = MailLabel(id: UUID(), version: 1, name: "Junk", role: .junk)
    let thread = UUID()

    init(_ count: Int) throws {
        let (session, engine, events) = try aSignedInSession()
        (self.engine, self.events) = (engine, events)
        engine.moreLabels = [junk]
        engine.threadMessages[thread] = (0..<count).map { [thread] n in
            aMessage(threadID: thread, receivedAt: .now - Double(count - n) * 60)
        }
        for message in engine.threadMessages[thread]! {
            engine.bodies[message.id] = Body(html: "<img src=x>", hasRemoteContent: true)
        }
        reader = Reader(session: session)
        reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    }

    var messages: [Message] { engine.threadMessages[thread]! }

    /// Lets the reader hear of the Threads now.
    func hear() async {
        var reloads = 0
        reader.onReload = { reloads += 1 }
        events.yield(.viewsChanged([engine.inbox]))
        await waitUntil { reloads > 0 }
    }
}

/// As once the server has heard of a Message marked as Junk offline, and then of its undo.
@MainActor
@Test func theReaderFollowsItsOnlyMessageToAnotherThreadAsItWas() async throws {
    let reading = try Reading(1)
    let (engine, reader) = (reading.engine, reading.reader)
    var message = reading.messages[0]
    await waitUntil { reader.hidesRemoteContent(of: message.id) }
    reader.loadImages(of: message.id)
    await waitUntil { engine.bodyRequests.count == 2 }

    let own = UUID()
    message.labels = [reading.junk.id]
    engine.threadMessages = [own: [message]]
    await reading.hear()

    #expect(reader.shown?.threadID == own)
    #expect(reader.messages == [message] && reader.isInJunk(message))
    #expect(reader.isOpen(message.id) && !reader.hidesRemoteContent(of: message.id))

    // It rejoins a Thread, whose other Messages stay closed though they are new here.
    let others = (0..<2).map { aMessage(threadID: UUID(), receivedAt: .now + Double($0) * 60) }
    let joined = UUID()
    message.labels = []
    engine.threadMessages = [joined: [message] + others]
    await reading.hear()

    #expect(reader.shown?.threadID == joined)
    #expect(reader.messages.map(\.id) == [message.id] + others.map(\.id))
    #expect(reader.messages.map { reader.isOpen($0.id) } == [true, false, false])
    #expect(engine.bodyRequests.count == 2)
}

@MainActor
@Test func theReaderStaysOnAThreadThatAMessageLeaves() async throws {
    let reading = try Reading(2)
    let (first, newest) = (reading.messages[0], reading.messages[1])

    reading.engine.threadMessages = [reading.thread: [first], UUID(): [newest]]
    await reading.hear()

    #expect(reading.reader.shown?.threadID == reading.thread)
    #expect(reading.reader.messages == [first] && reading.reader.isOpen(first.id))
}

@MainActor
@Test func aThreadWhoseMessagesAreGoneLeavesTheReaderEmpty() async throws {
    let reading = try Reading(1)

    reading.engine.threadMessages = [reading.thread: [], UUID(): [aMessage()]]
    await reading.hear()

    #expect(reading.reader.messages.isEmpty)
    #expect(reading.reader.shown?.threadID == reading.thread)
}

/// As while the server has yet to hear that one was marked.
@MainActor
@Test func aCommandInTheReaderIsForThePartItsThreadWasOpenedFor() async throws {
    let reading = try Reading(3)
    let (engine, reader) = (reading.engine, reading.reader)
    #expect(reader.part == .rest && reader.partMessages == reading.messages)
    engine.threadMessages[reading.thread]![1].labels = [reading.junk.id]
    await reading.hear()
    let (all, junk) = (reading.messages, reading.messages[1])
    #expect(reader.part == .rest && reader.partMessages == [all[0], all[2]])
    reader.toggle(all[0].id)

    // From the Junk View it is the same Thread, as it was.
    var reloads = 0
    reader.onReload = { reloads += 1 }
    reader.open(mailboxID: engine.mailbox.id, threadID: reading.thread, role: .junk)
    #expect(reader.part == .junk && reader.partMessages == [junk])
    #expect(reader.messages == all && reader.isOpen(all[0].id) && reloads == 1)

    // All of it in Junk is for all of it, from any View.
    for index in all.indices {
        engine.threadMessages[reading.thread]![index].labels = [reading.junk.id]
    }
    await reading.hear()
    reader.open(mailboxID: engine.mailbox.id, threadID: reading.thread, role: .inbox)
    #expect(reader.part == .junk && reader.partMessages == reading.messages)
}

@MainActor
@Test func aDraftSavedAgainIsReadAgain() async throws {
    let (session, engine, events) = try aSignedInSession()
    var draft = aMessage(raw: "first")
    engine.threadMessages[draft.threadId] = [draft]
    engine.bodies[draft.id] = Body(html: "first", hasRemoteContent: false)
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: draft.threadId)
    await waitUntil { reader.body(of: draft.id) != .loading }

    draft.raw = "second"
    engine.threadMessages[draft.threadId] = [draft]
    engine.bodies[draft.id] = Body(html: "second", hasRemoteContent: false)
    events.yield(.viewsChanged([engine.inbox]))

    let second = Reader.BodyState.loaded(Body(html: "second", hasRemoteContent: false))
    await waitUntil { reader.body(of: draft.id) == second }
    #expect(engine.bodyRequests.count == 2)
}

@MainActor
@Test func twoMailboxesCanHaveADraftWithOneIDAndEachIsReadFromItsOwn() async throws {
    let (session, engine, _) = try aSignedInSession()
    let other = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "sales@example.com", version: 1)
    engine.moreMailboxes = [(other, [])]
    let draft = aMessage()
    engine.threadMessages[draft.threadId] = [draft]
    engine.moreThreads[[other.id, draft.threadId]] = [draft]
    engine.bodies[draft.id] = Body(html: "mine", hasRemoteContent: false)
    engine.moreBodies[[other.id, draft.id]] = Body(html: "theirs", hasRemoteContent: false)
    let reader = Reader(session: session)

    reader.open(mailboxID: engine.mailbox.id, threadID: draft.threadId)
    await waitUntil { reader.body(of: draft.id) != .loading }
    #expect(reader.body(of: draft.id) == .loaded(Body(html: "mine", hasRemoteContent: false)))
    #expect(reader.primaryAddress == "joel@example.com")
    reader.open(mailboxID: other.id, threadID: draft.threadId)
    #expect(reader.primaryAddress == "sales@example.com", "whom its headers call me")
    await waitUntil { reader.body(of: draft.id) != .loading }
    #expect(reader.body(of: draft.id) == .loaded(Body(html: "theirs", hasRemoteContent: false)))
}

/// A draft saved again, whose new text can't be downloaded, doesn't go on showing the old as if it
/// were that.
@MainActor
@Test func aDraftSavedAgainWhoseTextWontComeSaysSoAndTriesAgain() async throws {
    let (session, engine, events) = try aSignedInSession()
    var draft = aMessage(raw: "first")
    engine.threadMessages[draft.threadId] = [draft]
    engine.bodies[draft.id] = Body(html: "first", hasRemoteContent: false)
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: draft.threadId)
    await waitUntil { reader.body(of: draft.id) != .loading }

    draft.raw = "second"
    engine.threadMessages[draft.threadId] = [draft]
    engine.bodies[draft.id] = nil
    events.yield(.viewsChanged([engine.inbox]))
    await waitUntil { reader.body(of: draft.id) == .failed(.offline) }

    let second = Body(html: "second", hasRemoteContent: false)
    engine.bodies[draft.id] = second
    events.yield(.status(.syncing))
    events.yield(.status(.idle))
    await waitUntil { reader.body(of: draft.id) == .loaded(second) }
}

@MainActor
@Test func aLateDownloadOfOldTextIsNotKeptForAClosedMessage() async throws {
    let (session, engine, events) = try aSignedInSession()
    let thread = UUID()
    var draft = aMessage(threadID: thread, receivedAt: .now - 3600, raw: "first")
    let newest = aMessage(threadID: thread)
    engine.threadMessages[thread] = [draft, newest]
    engine.bodies[draft.id] = Body(html: "first", hasRemoteContent: false)
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    await waitUntil { reader.body(of: newest.id) == .failed(.offline) }
    let slow = ManualPause()
    engine.onBody = { try? await slow.wait() }
    reader.toggle(draft.id)
    await waitUntil { slow.count == 1 }
    reader.toggle(draft.id)

    draft.raw = "second"
    engine.threadMessages[thread] = [draft, newest]
    let reloads = Counter()
    reader.onReload = { reloads.count += 1 }
    events.yield(.viewsChanged([engine.inbox]))
    await waitUntil { reloads.count > 0 }
    slow.end()
    for _ in 0..<50 { await Task.yield() }
    #expect(reader.body(of: draft.id) == nil)

    engine.onBody = {}
    let second = Body(html: "second", hasRemoteContent: false)
    engine.bodies[draft.id] = second
    reader.toggle(draft.id)
    await waitUntil { reader.body(of: draft.id) == .loaded(second) }
}

@MainActor
private final class Counter { var count = 0 }

@MainActor
@Test func aMessageThatWaitsToBeSentIsReadAndNotWritten() async throws {
    let (session, engine, events) = try aSignedInSession()
    let drafts = aLabel("Drafts", .drafts)
    engine.moreLabels = [drafts]
    var message = aMessage(labels: [drafts.id], flags: [.read])
    message.isSending = true
    engine.threadMessages[message.threadId] = [message]
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)

    #expect(!reader.isDraft(message))
    #expect(reader.sendingText(of: message) == "Waiting to send")
    // What it says goes by whether there is a network.
    var changed: [Uuid] = []
    reader.onMessageChange = { changed.append($0) }
    events.yield(.status(.offline(retryAt: .now + 600)))
    await waitUntil { changed.contains(message.id) }
    #expect(
        reader.sendingText(of: message)
            == "Waiting to send. It goes once you’re back online. To stop it, delete it.")
    // Nor is it on its way while the server fails, or takes nothing from this version.
    let stuck: [(SyncStatus, String)] = [
        (.failing(reason: "a 500"), "Posthouse can’t send it right now."),
        (.draftsWaiting(retryAt: .now + 600), "Posthouse can’t send it right now."),
        (.upgradeRequired, "It goes once you update Posthouse."),
    ]
    for (status, why) in stuck {
        events.yield(.status(status))
        await waitUntil { session.status == status }
        #expect(
            reader.sendingText(of: message) == "Waiting to send. \(why) To stop it, delete it.")
    }
    events.yield(.status(.syncing))
    await waitUntil { session.status == .syncing }
    #expect(reader.sendingText(of: message) == "Waiting to send")

    message.isSending = false
    engine.threadMessages[message.threadId] = [message]
    events.yield(.viewsChanged([engine.inbox]))
    await waitUntil { reader.messages.first?.isSending == false }
    #expect(reader.isDraft(message))
    #expect(reader.sendingText(of: message) == nil)
}
