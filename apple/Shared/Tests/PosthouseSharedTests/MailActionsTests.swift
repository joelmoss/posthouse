import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

/// A signed-in session whose actions say what they announce, with one Thread of two Messages.
@MainActor
private struct Mail {
    let session: Session
    let engine: FakeEngine
    let older: Message
    let newest: Message
    let undo = UndoManager()
    let said = Said()

    final class Said { var lines: [String] = [] }

    init(older olderFlags: [Flag] = [], newest newestFlags: [Flag] = []) throws {
        (session, engine, _) = try aSignedInSession()
        let thread = UUID()
        older = aMessage(threadID: thread, receivedAt: .now - 3600, flags: olderFlags)
        newest = aMessage(threadID: thread, flags: newestFlags)
        engine.threadMessages[thread] = [older, newest]
        session.actions.announce = { [said] line, quietly in
            said.lines.append(quietly ? "\(line), quietly" : line)
        }
    }

    func mark(_ flag: MarkedFlag, set: Bool? = nil) async {
        session.actions.mark(
            flag, set: set, mailboxID: engine.mailbox.id, threadID: newest.threadId, undo: undo)
        await session.actions.finish()
    }

    /// The Flags on the older Message, then on the newest.
    var flags: [[Flag]] { engine.threadMessages[newest.threadId]!.map(\.flags) }
}

@MainActor
@Test func aThreadIsMarkedReadWholeAndUnreadByItsNewest() async throws {
    let mail = try Mail(older: [], newest: [.read])

    await mail.mark(.read)
    #expect(mail.flags == [[.read], [.read]])
    await mail.mark(.read)
    #expect(mail.flags == [[.read], []])
    #expect(mail.said.lines == ["Marked as read", "Marked as unread"])
}

@MainActor
@Test func aThreadIsStarredByItsNewestAndLosesEveryStar() async throws {
    let mail = try Mail(older: [.starred])

    await mail.mark(.starred)
    #expect(mail.flags == [[], []])
    await mail.mark(.starred)
    #expect(mail.flags == [[], [.starred]])
    #expect(mail.said.lines == ["Star removed", "Starred"])
}

@MainActor
@Test func undoPutsBackOnlyWhatChangedAndRedoDoesItAgain() async throws {
    let mail = try Mail(older: [.read], newest: [])
    await mail.mark(.read)
    #expect(mail.undo.undoActionName == "Mark as Read")

    mail.undo.undo()
    await mail.session.actions.finish()
    #expect(mail.flags == [[.read], []])
    #expect(mail.undo.redoActionName == "Mark as Read")

    mail.undo.redo()
    await mail.session.actions.finish()
    #expect(mail.flags == [[.read], [.read]])
    #expect(mail.undo.canUndo)
    #expect(mail.said.lines == ["Marked as read", "Marked as unread", "Marked as read"])
}

@MainActor
@Test func quickChangesEachBuildOnTheOneBefore() async throws {
    let mail = try Mail()
    let actions = mail.session.actions
    for _ in 0..<3 {
        actions.mark(
            .starred, set: nil, mailboxID: mail.engine.mailbox.id,
            threadID: mail.newest.threadId, undo: nil)
    }

    await actions.finish()

    #expect(mail.engine.flagChanges.map(\.set) == [true, false, true])
}

/// As from a menu that said "Mark as Read" and was open while the body became Read.
@MainActor
@Test func aCommandDoesWhatItSaidThoughTheThreadChanged() async throws {
    let mail = try Mail(older: [.read], newest: [.read])

    await mail.mark(.read, set: true)

    #expect(mail.flags == [[.read], [.read]])
    #expect(!mail.undo.canUndo)
    #expect(mail.said.lines.isEmpty)
}

@MainActor
@Test func aChangeThatCantBeKeptIsSaid() async throws {
    let mail = try Mail()
    var failures = 0
    mail.session.actions.onFailure = { failures += 1 }
    mail.engine.failNextFlag = true

    await mail.mark(.starred)

    #expect(failures == 1)
    #expect(!mail.undo.canUndo)
    #expect(mail.said.lines.isEmpty)
}

// MARK: - Archiving

/// A Thread with a Message in Inbox and a Label of the person's, one they sent, and one that was in
/// Inbox and Archive both.
@MainActor
private struct Archivable {
    let mail: Mail
    let archive = aLabel("Archive", .archive)
    let sent = UUID()
    let work = UUID()

    init() throws {
        mail = try Mail()
        let (inbox, thread) = (mail.engine.inboxLabel.id, mail.newest.threadId)
        mail.engine.moreLabels = [archive]
        mail.engine.threadMessages[thread] = [
            aMessage(threadID: thread, labels: [inbox, work]),
            aMessage(threadID: thread, labels: [sent]),
            aMessage(threadID: thread, labels: [archive.id, inbox]),
        ]
    }

    /// Each Message's Labels, oldest first.
    var labels: [Set<Uuid>] {
        mail.engine.threadMessages[mail.newest.threadId]!.map { Set($0.labels) }
    }

    var canArchive: Bool {
        mail.session.actions.canMove(
            .archive, mailboxID: mail.engine.mailbox.id, threadID: mail.newest.threadId)
    }

    func archiveThread() async {
        mail.session.actions.move(
            .archive, mailboxID: mail.engine.mailbox.id, threadID: mail.newest.threadId,
            undo: mail.undo)
        await mail.session.actions.finish()
    }
}

@MainActor
@Test func archivingTakesAThreadOutOfTheInboxAndUndoPutsItBackAsItWas() async throws {
    let thread = try Archivable()
    let mail = thread.mail
    let before = thread.labels
    let archived: [Set<Uuid>] = [
        [thread.archive.id, thread.work], [thread.sent], [thread.archive.id],
    ]
    #expect(thread.canArchive)

    await thread.archiveThread()
    #expect(thread.labels == archived)
    #expect(!thread.canArchive)
    #expect(mail.undo.undoActionName == "Archive")

    mail.undo.undo()
    await mail.session.actions.finish()
    #expect(thread.labels == before)
    #expect(mail.undo.redoActionName == "Archive")

    mail.undo.redo()
    // On its way out again, though the store has yet to hear.
    #expect(thread.labels == before)
    #expect(!thread.canArchive)
    await mail.session.actions.finish()
    #expect(thread.labels == archived)
    #expect(mail.said.lines == ["Archived", "Moved back to Inbox", "Archived"])
}

@MainActor
@Test func whatIsntInTheInboxCantBeArchived() async throws {
    let thread = try Archivable()
    let mail = thread.mail
    // One the person sent, and nobody has answered.
    let sent = aMessage(threadID: mail.newest.threadId, labels: [thread.sent])
    mail.engine.threadMessages[mail.newest.threadId] = [sent]
    #expect(!thread.canArchive)

    await thread.archiveThread()

    #expect(thread.labels == [[thread.sent]])
    #expect(!mail.undo.canUndo)
    #expect(mail.said.lines.isEmpty)
}

/// The store has it in the Inbox until the change is made.
@MainActor
@Test func aThreadBeingArchivedIsLeavingTheInboxUnlessThatFails() async throws {
    let thread = try Archivable()
    let (actions, mailbox) = (thread.mail.session.actions, thread.mail.engine.mailbox.id)
    let threadID = thread.mail.newest.threadId
    var isLeaving: Bool { actions.isLeaving(thread.mail.engine.inbox, threadID: threadID) }
    func archive() {
        actions.move(.archive, mailboxID: mailbox, threadID: threadID, undo: thread.mail.undo)
    }
    #expect(!isLeaving)

    thread.mail.engine.failNextFlag = true
    archive()
    #expect(isLeaving && !thread.canArchive)
    await actions.finish()
    #expect(!isLeaving && thread.canArchive)

    archive()
    await actions.finish()
    #expect(isLeaving && !thread.canArchive)

    thread.mail.undo.undo()
    await actions.finish()
    #expect(!isLeaving && thread.canArchive)
}

/// As on a server from before there was one.
@MainActor
@Test func nothingCanBeArchivedInAMailboxWithNoArchive() async throws {
    let thread = try Archivable()
    let before = thread.labels
    thread.mail.engine.moreLabels = []

    #expect(!thread.canArchive)
    await thread.archiveThread()

    #expect(thread.labels == before)
}

// MARK: - Deleting

/// The Thread of `Archivable`, in a Mailbox with a Trash.
@MainActor
private struct Deletable {
    let thread: Archivable
    let trash = aLabel("Trash", .trash)
    var mail: Mail { thread.mail }
    var messages: [Message] { mail.engine.threadMessages[mail.newest.threadId]! }

    init() throws {
        thread = try Archivable()
        thread.mail.engine.moreLabels.append(trash)
    }

    func canMove(_ move: MailMove, messageID: Uuid? = nil) -> Bool {
        mail.session.actions.canMove(
            move, mailboxID: mail.engine.mailbox.id, threadID: mail.newest.threadId,
            messageID: messageID)
    }

    /// Asks for it, and doesn't wait.
    func ask(_ move: MailMove, messageID: Uuid? = nil) {
        mail.session.actions.move(
            move, mailboxID: mail.engine.mailbox.id, threadID: mail.newest.threadId,
            messageID: messageID, undo: mail.undo)
    }

    func move(_ move: MailMove, messageID: Uuid? = nil) async {
        ask(move, messageID: messageID)
        await mail.session.actions.finish()
    }

    func undo() async {
        mail.undo.undo()
        await mail.session.actions.finish()
    }

    func redo() async {
        mail.undo.redo()
        await mail.session.actions.finish()
    }

    /// These Labels, with Trash on the Messages at `places` too.
    func trashed(_ labels: [Set<Uuid>], _ places: [Int]) -> [Set<Uuid>] {
        labels.enumerated().map { places.contains($0) ? $1.union([trash.id]) : $1 }
    }
}

@MainActor
@Test func deletingAThreadKeepsEveryLabelAndUndoPutsItBackAsItWas() async throws {
    let mail = try Deletable()
    let before = mail.thread.labels
    let deleted = mail.trashed(before, [0, 1, 2])

    await mail.move(.delete)
    #expect(mail.thread.labels == deleted)
    #expect(mail.mail.undo.undoActionName == "Delete")
    #expect(!mail.canMove(.archive))

    await mail.undo()
    #expect(mail.thread.labels == before)
    #expect(mail.mail.undo.redoActionName == "Delete")
    await mail.redo()
    #expect(mail.thread.labels == deleted)

    await mail.move(.takeOutOfTrash)
    #expect(mail.thread.labels == before)
    #expect(mail.mail.undo.undoActionName == "Move Out of Trash")
    await mail.undo()
    #expect(mail.thread.labels == deleted)
    #expect(
        mail.mail.said.lines == [
            "Moved to Trash", "Moved out of Trash", "Moved to Trash", "Moved out of Trash",
            "Moved to Trash",
        ])
}

@MainActor
@Test func deletingOneMessageLeavesTheRestAndDeletingThemThenUndoesInOrder() async throws {
    let mail = try Deletable()
    let before = mail.thread.labels
    let middle = mail.messages[1].id

    await mail.move(.delete, messageID: middle)
    #expect(mail.thread.labels == mail.trashed(before, [1]))
    #expect(mail.mail.undo.undoActionName == "Delete Message")
    await mail.move(.delete)
    #expect(mail.thread.labels == mail.trashed(before, [0, 1, 2]))

    // The one deleted before stays there.
    await mail.undo()
    #expect(mail.thread.labels == mail.trashed(before, [1]))
    await mail.undo()
    #expect(mail.thread.labels == before)

    await mail.move(.delete)
    await mail.move(.takeOutOfTrash, messageID: middle)
    #expect(mail.thread.labels == mail.trashed(before, [0, 2]))
    #expect(mail.mail.undo.undoActionName == "Move Message Out of Trash")
}

@MainActor
@Test func anArchiveThenADeleteAreUndoneInOrder() async throws {
    let mail = try Deletable()
    let before = mail.thread.labels
    // Before either is made, as quick keys do.
    mail.ask(.archive)
    mail.ask(.delete)
    await mail.mail.session.actions.finish()
    let archive = mail.thread.archive.id
    let archived: [Set<Uuid>] = [[archive, mail.thread.work], [mail.thread.sent], [archive]]
    #expect(mail.thread.labels == mail.trashed(archived, [0, 1, 2]))

    await mail.undo()
    #expect(mail.thread.labels == archived)
    await mail.undo()
    #expect(mail.thread.labels == before)
}

@MainActor
@Test func whatIsInTrashIsLeftAloneByEveryOtherCommand() async throws {
    let mail = try Deletable()
    let before = mail.thread.labels
    await mail.move(.delete, messageID: mail.messages[2].id)

    await mail.move(.archive)
    let archive = mail.thread.archive.id
    #expect(
        mail.thread.labels == [
            [archive, mail.thread.work], [mail.thread.sent], before[2].union([mail.trash.id]),
        ])
    #expect(!mail.canMove(.archive))

    // The newest of the rest is the one to star, and all of the rest become Read.
    await mail.mail.mark(.starred)
    await mail.mail.mark(.read)
    #expect(mail.mail.flags == [[.read], [.starred, .read], []])
    // And in the Trash View, only what is in Trash.
    mail.mail.session.actions.mark(
        .read, set: nil, mailboxID: mail.mail.engine.mailbox.id,
        threadID: mail.mail.newest.threadId, inTrash: true, undo: nil)
    await mail.mail.session.actions.finish()
    #expect(mail.mail.flags == [[.read], [.starred, .read], [.read]])
}

/// The store has the Thread where it was until the change is made.
@MainActor
@Test func aThreadBeingDeletedIsLeavingEveryViewButTrash() async throws {
    let mail = try Deletable()
    let (actions, engine) = (mail.mail.session.actions, mail.mail.engine)
    let thread = mail.mail.newest.threadId
    func isLeaving(_ label: Uuid) -> Bool {
        actions.isLeaving(MailView(mailboxId: engine.mailbox.id, labelId: label), threadID: thread)
    }
    let (archive, trash) = (mail.thread.archive.id, mail.trash.id)
    #expect(!isLeaving(archive) && !isLeaving(engine.inboxLabel.id))

    // One Message on its way takes only itself.
    mail.ask(.delete, messageID: mail.messages[1].id)
    #expect(!isLeaving(archive) && !mail.canMove(.delete, messageID: mail.messages[1].id))
    #expect(mail.canMove(.delete, messageID: mail.messages[0].id) && mail.canMove(.delete))

    mail.ask(.delete)
    #expect(isLeaving(archive) && isLeaving(engine.inboxLabel.id))
    #expect(!mail.canMove(.delete) && !mail.canMove(.archive))
    #expect(!mail.canMove(.delete, messageID: mail.messages[0].id))
    await actions.finish()
    #expect(isLeaving(archive) && !isLeaving(trash))

    // Undoing that leaves the Message deleted before it in Trash.
    mail.mail.undo.undo()
    #expect(!isLeaving(trash) && !isLeaving(archive))
    await actions.finish()
    #expect(!isLeaving(trash) && !isLeaving(archive))
    // And undoing the first leaves none there.
    mail.mail.undo.undo()
    #expect(isLeaving(trash))
    await actions.finish()
    #expect(isLeaving(trash))
}

/// It puts one Message back in Trash, though it undoes a move of the Thread.
@MainActor
@Test func anUndoThatLeavesMailWhereItIsStopsNothingElse() async throws {
    let mail = try Deletable()
    let (actions, engine) = (mail.mail.session.actions, mail.mail.engine)
    await mail.move(.delete, messageID: mail.messages[1].id)
    await mail.move(.takeOutOfTrash)

    mail.mail.undo.undo()

    #expect(!actions.isLeaving(engine.inbox, threadID: mail.mail.newest.threadId))
    #expect(mail.canMove(.archive) && mail.canMove(.delete))
    #expect(!mail.canMove(.delete, messageID: mail.messages[1].id))
    await actions.finish()
    #expect(mail.canMove(.archive))
}

/// As when the Label it had was deleted while it was in Trash.
@MainActor
@Test func aMessageWithNoOtherLabelComesOutOfTrashToTheInboxAndUndoPutsItBack() async throws {
    let mail = try Deletable()
    let (trash, inbox) = (mail.trash.id, mail.mail.engine.inboxLabel.id)
    let thread = mail.mail.newest.threadId
    // One in Trash alone, one there from Work, and one that isn't there, with no Label at all.
    let labels = [[trash], [mail.thread.work, trash], []]
    mail.mail.engine.threadMessages[thread] = labels.map { aMessage(threadID: thread, labels: $0) }
    let before = mail.thread.labels
    let after: [Set<Uuid>] = [[inbox], [mail.thread.work], []]

    await mail.move(.takeOutOfTrash)
    #expect(mail.thread.labels == after)
    await mail.undo()
    #expect(mail.thread.labels == before)
    await mail.redo()
    #expect(mail.thread.labels == after)
    await mail.undo()

    await mail.move(.takeOutOfTrash, messageID: mail.messages[0].id)
    #expect(mail.thread.labels == [after[0], before[1], before[2]])
}

@MainActor
@Test func whichMessagesCanBeMovedIsReadOnceHoweverManyThereAre() async throws {
    let mail = try Deletable()
    let engine = mail.mail.engine
    let messages = mail.messages
    mail.ask(.delete, messageID: messages[1].id)
    let reads = engine.labelReads

    let movable = mail.mail.session.actions.movable(
        messages, mailboxID: engine.mailbox.id, threadID: messages[0].threadId)

    #expect(movable == [messages[0].id, messages[2].id])
    #expect(engine.labelReads == reads + 1)
}

@MainActor
@Test func nothingCanBeDeletedInAMailboxWithNoTrash() async throws {
    let mail = try Deletable()
    let before = mail.thread.labels
    mail.mail.engine.moreLabels = [mail.thread.archive]
    #expect(!mail.canMove(.delete) && mail.canMove(.archive))

    await mail.move(.delete)

    #expect(mail.thread.labels == before)
    #expect(!mail.mail.undo.canUndo)
}

// MARK: - Changes given up

private func dropped(
    _ position: Int64 = 1, add: [Flag] = [.starred], remove: [Flag] = [], count: UInt32 = 1,
    subject: String? = "Lunch", reason: DropReason = .tooOld,
    addLabels: [MailLabel] = [], removeLabels: [MailLabel] = []
) -> DroppedAction {
    DroppedAction(
        position: position, add: add, remove: remove, addLabels: addLabels,
        removeLabels: removeLabels, messageCount: count, subject: subject, reason: reason)
}

@MainActor
@Test func aRejectionSaysWhatCouldntBeDoneAndWhy() {
    let title = "Too many messages to change at once"
    #expect(
        dropped(reason: .rejected(title: title)).explanation
            == "Posthouse couldn’t star “Lunch”. The server refused it: "
            + "Too many messages to change at once.")
    let others = [
        dropped(add: [], remove: [.starred], subject: ""),
        dropped(add: [.read], count: 12),
        dropped(add: [], remove: [.read], subject: nil, reason: .mailboxGone),
    ]
    #expect(
        others.map(\.explanation) == [
            "Posthouse couldn’t remove the star from “No Subject”. "
                + "It waited over 90 days to reach the server.",
            "Posthouse couldn’t mark 12 messages as read. "
                + "It waited over 90 days to reach the server.",
            "Posthouse couldn’t mark a message as unread. You can’t open its mailbox any more.",
        ])
}

@MainActor
@Test func aDroppedChangeOfLabelsSaysWhatItWouldHaveDone() {
    let (inbox, archive) = (aLabel("Inbox", .inbox), aLabel("Archive", .archive))
    let trash = aLabel("Trash", .trash)
    let changes = [
        dropped(add: [], addLabels: [trash]),
        dropped(add: [], count: 3, removeLabels: [trash]),
        dropped(add: [], addLabels: [archive], removeLabels: [inbox]),
        dropped(add: [], count: 3, addLabels: [inbox], removeLabels: [archive]),
        // It was in Archive already, so this only took it out of Inbox.
        dropped(add: [], removeLabels: [inbox]),
        // They had gone from the store.
        dropped(add: []),
    ]
    let why = "It waited over 90 days to reach the server."
    #expect(
        changes.map(\.explanation) == [
            "Posthouse couldn’t delete “Lunch”. \(why)",
            "Posthouse couldn’t move 3 messages out of Trash. \(why)",
            "Posthouse couldn’t archive “Lunch”. \(why)",
            "Posthouse couldn’t move 3 messages back to Inbox. \(why)",
            "Posthouse couldn’t archive “Lunch”. \(why)",
            "Posthouse couldn’t change the labels of “Lunch”. \(why)",
        ])
}

@MainActor
@Test func manyChangesGivenUpTakeThreeLines() {
    let three = (1...3).map { dropped($0, subject: "Mail \($0)") }
    let lines = DroppedActionsView.lines(for: three)
    #expect(lines.count == 3)
    #expect(lines[0].contains("Mail 3"))

    let many = (1...20).map { dropped($0, subject: "Mail \($0)") }
    let fewer = DroppedActionsView.lines(for: many)
    #expect(fewer.count == 3)
    #expect(fewer.last == "18 other changes couldn’t be made either.")
}

@MainActor
@Test func changesGivenUpAreKeptUntilTheyAreDismissed() async throws {
    let engines = FakeEngines()
    let (session, engine, events) = try aSignedInSession(engines: engines)
    #expect(session.droppedActions.isEmpty)

    engine.dropped = [dropped(1), dropped(2)]
    events.yield(.actionsDropped)
    await waitUntil { session.droppedActions.count == 2 }

    session.dismissDroppedActions()
    #expect(session.droppedActions.isEmpty)
    await waitUntil { engine.dropped.isEmpty }
}

@MainActor
@Test func changesGivenUpBeforeTheAppQuitShowAtLaunch() throws {
    let engines = FakeEngines()
    engines.onMake = { $0.dropped = [dropped()] }

    let (session, _, _) = try aSignedInSession(engines: engines)

    #expect(session.droppedActions == [dropped()])
}

@MainActor
@Test func aSessionCountsTheChangesTheServerHasntAnswered() throws {
    let (session, engine, _) = try aSignedInSession()
    engine.unsent = .success(3)
    #expect(session.unsentActions == 3)
    engine.unsent = .failure(.Bug(reason: "the store is busy"))
    #expect(session.unsentActions == nil)
    engine.unsent = .failure(.SignedOut)
    #expect(session.unsentActions == 0)
}

@MainActor
@Test func aDismissedChangeStaysGoneThoughAnotherIsGivenUpBeforeTheStoreForgetsIt() async throws {
    let engines = FakeEngines()
    let (session, engine, events) = try aSignedInSession(engines: engines)
    let forgetting = ReadingTime()
    engine.onForget = { try? await forgetting.wait() }
    engine.dropped = [dropped(1)]
    events.yield(.actionsDropped)
    await waitUntil { session.droppedActions.count == 1 }
    session.dismissDroppedActions()
    await waitUntil { forgetting.begun == 1 }

    engine.dropped = [dropped(1), dropped(2)]
    events.yield(.actionsDropped)
    await waitUntil { !session.droppedActions.isEmpty }

    #expect(session.droppedActions == [dropped(2)])
    forgetting.end()
}

@MainActor
@Test func whatWasDismissedInOneStoreHidesNothingInTheNext() async throws {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems())
    let engines = FakeEngines()
    engines.onMake = { $0.dropped = [dropped(5)] }
    let session = aSession(keychain: keychain, engines: engines)
    try await session.signIn(with: aPair())
    session.dismissDroppedActions()
    engines.opened?.events.yield(.signedOut(.signedOut))
    await waitUntil { session.engine == nil }

    engines.onMake = { $0.dropped = [dropped(1)] }
    try await session.signIn(with: aPair())

    #expect(session.droppedActions == [dropped(1)])
}

// MARK: - Signing out

@MainActor
@Test func noChangeIsTakenWhileSigningOutAndTheyAreAgainIfItFails() async throws {
    let mail = try Mail()
    await mail.mark(.starred)
    let asking = ReadingTime()
    mail.engine.onSignOut = { try? await asking.wait() }
    mail.engine.signOutError = .Offline
    let signOut = Task { try await mail.session.signOut(warnedOf: 0) }
    await waitUntil { asking.begun == 1 }

    await mail.mark(.read)
    mail.undo.undo()
    await mail.session.actions.finish()
    #expect(mail.engine.flagChanges.count == 1)
    #expect(!mail.session.takesChanges)

    asking.end()
    await #expect(throws: EngineError.Offline) { try await signOut.value }
    await mail.mark(.read)
    #expect(mail.engine.flagChanges.count == 2)
}

@MainActor
@Test func aSignOutWithMoreToLoseThanAgreedAsksAgain() async throws {
    let mail = try Mail()
    mail.engine.unsent = .success(1)
    // Taken, but not made yet, as the person agrees to lose nothing.
    mail.session.actions.mark(
        .starred, set: true, mailboxID: mail.engine.mailbox.id, threadID: mail.newest.threadId,
        undo: nil)

    #expect(try await mail.session.signOut(warnedOf: 0) == false)

    #expect(mail.engine.flagChanges.count == 1)
    #expect(mail.engine.signOutCalls == 0)
    #expect(mail.session.takesChanges)
    #expect(try await mail.session.signOut(warnedOf: 1))
    #expect(!mail.session.takesChanges)
}

@MainActor
@Test func signingOutAsksAgainOnlyWhenThereIsMoreToLose() {
    #expect(!Session.mustAskAgain(warnedOf: 2, now: 2))
    #expect(Session.mustAskAgain(warnedOf: 0, now: 1))
    #expect(Session.mustAskAgain(warnedOf: 0, now: nil))
    #expect(!Session.mustAskAgain(warnedOf: nil, now: 3))
    #expect(!Session.mustAskAgain(warnedOf: nil, now: nil))
}
