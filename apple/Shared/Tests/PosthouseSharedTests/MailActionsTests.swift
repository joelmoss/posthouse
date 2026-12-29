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

/// `UndoManager` drops the oldest once there are too many, and all of them when it is told to.
@MainActor
@Test func aChangeIsForgottenWithItsPlaceInTheUndoStack() async throws {
    let mail = try Mail()
    mail.undo.levelsOfUndo = 2
    mail.undo.groupsByEvent = false
    for _ in 0..<5 {
        mail.undo.beginUndoGrouping()
        await mail.mark(.starred)
        mail.undo.endUndoGrouping()
    }
    #expect(mail.session.actions.undoable == 2)

    mail.undo.undo()
    await mail.session.actions.finish()
    // The one before, and the redo.
    #expect(mail.session.actions.undoable == 2)
    #expect(mail.flags == [[], []])

    mail.undo.removeAllActions()
    #expect(mail.session.actions.undoable == 0)
}

/// One in Trash stays though it was emptied, and so does what can be undone of it.
@MainActor
@Test(arguments: [false, true])
func anEmptiedDraftTakesWhatWasDoneToItOutOfTheUndoStack(stays: Bool) async throws {
    let mail = try Mail()
    let (engine, draft) = (mail.engine, UUID())
    let trash = MailLabel(id: UUID(), version: 1, name: "Trash", role: .trash)
    engine.moreLabels = [trash]
    engine.threadMessages[mail.newest.threadId] = [mail.newest]
    engine.draftStates[draft] = DraftState(
        messageId: mail.newest.id, place: .server, isListed: true, inTrash: stays)
    await mail.mark(.starred)
    if stays { engine.threadMessages[mail.newest.threadId]![0].labels = [trash.id] }

    let isDone = await mail.session.actions.deleteEmptied(
        draft: draft, mailboxID: engine.mailbox.id)

    #expect(isDone && engine.threadMessages[mail.newest.threadId]!.isEmpty != stays)
    #expect(mail.undo.canUndo == stays)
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
        threadID: mail.mail.newest.threadId, part: .trash, undo: nil)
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
        messages, mailboxID: engine.mailbox.id)

    #expect(movable == .init(trash: [messages[0].id, messages[2].id]))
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

// MARK: - Junk

/// A Mailbox with each System label and one of the person's, and one Message with these Labels.
@MainActor
private struct Junkable {
    let mail: Mail
    let archive = aLabel("Archive", .archive)
    let sent = aLabel("Sent", .sent)
    let junk = aLabel("Junk", .junk)
    let trash = aLabel("Trash", .trash)
    let work = aLabel("Work", nil)
    let thread = UUID()
    let message: Message
    var actions: MailActions { mail.session.actions }
    var mailbox: Uuid { mail.engine.mailbox.id }
    var inbox: Uuid { mail.engine.inboxLabel.id }

    init(_ labels: (Junkable) -> [Uuid]) throws {
        mail = try Mail()
        message = aMessage(threadID: thread)
        mail.engine.moreLabels = [archive, sent, junk, trash, work]
        mail.engine.threadMessages = [thread: [message]]
        mail.engine.threadMessages[thread]![0].labels = labels(self)
    }

    /// Wherever its Thread is now.
    var labels: Set<Uuid> {
        let all = mail.engine.threadMessages.values.joined()
        return Set(all.first { $0.id == message.id }!.labels)
    }

    func canMove(_ move: MailMove) -> Bool {
        actions.canMove(move, mailboxID: mailbox, threadID: thread, messageID: message.id)
    }

    func ask(_ move: MailMove) {
        actions.move(
            move, mailboxID: mailbox, threadID: thread, messageID: message.id, undo: mail.undo)
    }

    func move(_ move: MailMove) async {
        ask(move)
        await actions.finish()
    }

    /// As the server does once it hears: the Message goes alone to another Thread, which is given.
    func rethread() -> Uuid {
        let own = UUID()
        for (thread, messages) in mail.engine.threadMessages {
            guard let place = messages.firstIndex(where: { $0.id == message.id }) else { continue }
            mail.engine.threadMessages[own] = [messages[place]]
            mail.engine.threadMessages[thread]!.remove(at: place)
        }
        return own
    }
}

@MainActor
@Test func junkKeepsNoLabelButSentAndUndoPutsBackExactlyWhatItHad() async throws {
    let cases: [(from: (Junkable) -> [Uuid], to: (Junkable) -> Set<Uuid>)] = [
        ({ [$0.inbox] }, { [$0.junk.id] }),
        ({ [$0.archive.id] }, { [$0.junk.id] }),
        ({ [$0.work.id] }, { [$0.junk.id] }),
        ({ [$0.work.id, $0.inbox, $0.archive.id] }, { [$0.junk.id] }),
        ({ [$0.sent.id] }, { [$0.junk.id, $0.sent.id] }),
        ({ [$0.sent.id, $0.inbox] }, { [$0.junk.id, $0.sent.id] }),
    ]
    for (from, to) in cases {
        let mail = try Junkable(from)
        let before = mail.labels
        #expect(mail.canMove(.junk) && !mail.canMove(.notJunk))

        await mail.move(.junk)
        #expect(mail.labels == to(mail))
        #expect(mail.mail.undo.undoActionName == "Mark as Junk")
        #expect(!mail.canMove(.junk) && mail.canMove(.notJunk))

        mail.mail.undo.undo()
        await mail.actions.finish()
        #expect(mail.labels == before)
        mail.mail.undo.redo()
        await mail.actions.finish()
        #expect(mail.labels == to(mail))
        #expect(
            mail.mail.said.lines == ["Marked as junk", "Moved out of Junk", "Marked as junk"])

        // Out of it by hand, it is in the Inbox wherever it was.
        await mail.move(.notJunk)
        #expect(mail.labels == to(mail).subtracting([mail.junk.id]).union([mail.inbox]))
        #expect(mail.mail.undo.undoActionName == "Mark as Not Junk")
        mail.mail.undo.undo()
        await mail.actions.finish()
        #expect(mail.labels == to(mail))
        #expect(mail.mail.said.lines.suffix(2) == ["Marked as not junk", "Moved back to Junk"])
    }
}

/// Another Device archives it once it is out of Junk, before it goes back.
@MainActor
@Test func whateverPutsAMessageBackInJunkTakesItOutOfArchive() async throws {
    for (labels, move) in [(\Junkable.inbox, MailMove.junk), (\.junk.id, .notJunk)] {
        let mail = try Junkable { [$0[keyPath: labels]] }
        await mail.move(move)
        if move == .junk {
            mail.mail.undo.undo()
            await mail.actions.finish()
        }
        #expect(mail.labels == [mail.inbox])
        mail.mail.engine.threadMessages[mail.thread]![0].labels = [mail.archive.id]
        let archive = MailView(mailboxId: mail.mailbox, labelId: mail.archive.id)

        if move == .junk { mail.mail.undo.redo() } else { mail.mail.undo.undo() }
        #expect(mail.actions.isLeaving(archive, threadID: mail.thread))
        await mail.actions.finish()

        #expect(mail.labels == [mail.junk.id])
    }
}

/// A Message in Junk that the server has yet to hear of, between two in the Inbox, and one in
/// Trash.
@MainActor
@Test func aCommandOnAThreadIsForOnlyItsPart() async throws {
    let mail = try Junkable { [$0.junk.id] }
    let engine = mail.mail.engine
    let around = [mail.inbox, mail.inbox].map { aMessage(threadID: mail.thread, labels: [$0]) }
    let deleted = aMessage(threadID: mail.thread, labels: [mail.junk.id, mail.trash.id])
    engine.threadMessages[mail.thread] = [
        around[0], engine.threadMessages[mail.thread]![0], around[1], deleted,
    ]
    func part(_ role: LabelRole?) -> (part: ThreadPart, messages: [Message]?) {
        mail.actions.part(of: mail.thread, in: mail.mailbox, role: role)
    }
    #expect(part(.junk).part == .junk && part(.junk).messages?.map(\.id) == [mail.message.id])
    #expect(part(.inbox).part == .rest && part(.inbox).messages?.map(\.id) == around.map(\.id))
    #expect(part(.trash).part == .trash && part(.trash).messages == nil)
    func can(_ move: MailMove, _ part: ThreadPart) -> Bool {
        mail.actions.canMove(move, mailboxID: mail.mailbox, threadID: mail.thread, part: part)
    }
    #expect(!can(.archive, .junk) && can(.archive, .rest))

    for (part, places) in [(ThreadPart.junk, [1]), (.rest, [0, 2])] {
        let before = engine.threadMessages[mail.thread]!
        mail.actions.mark(
            .read, set: true, mailboxID: mail.mailbox, threadID: mail.thread, part: part,
            undo: nil)
        mail.actions.mark(
            .starred, set: true, mailboxID: mail.mailbox, threadID: mail.thread, part: part,
            undo: nil)
        mail.actions.move(
            .delete, mailboxID: mail.mailbox, threadID: mail.thread, part: part,
            undo: mail.mail.undo)
        await mail.actions.finish()

        let after = engine.threadMessages[mail.thread]!
        let changed = after.indices.filter { after[$0].labels != before[$0].labels }
        #expect(changed == places)
        #expect(after.indices.filter { after[$0].flags != before[$0].flags } == places)
        #expect(after.last { $0.flags.contains(.starred) }?.id == after[places.last!].id)
        mail.mail.undo.undo()
        await mail.actions.finish()
        let undone = engine.threadMessages[mail.thread]!
        #expect(undone.map { Set($0.labels) } == before.map { Set($0.labels) })
    }

    // With no other mail out of Trash, it is for what is in Junk from any View.
    engine.threadMessages[mail.thread]!.removeAll { message in
        around.contains { $0.id == message.id }
    }
    #expect(part(.sent).part == .junk && part(.sent).messages == nil)
    engine.threadMessages[mail.thread] = around
    #expect(part(.inbox).part == .rest && part(.inbox).messages == nil)
    // The Junk View may not know yet that the server has moved the last of its mail elsewhere.
    #expect(part(.junk).part == .junk)
}

/// Another Device may have archived it since, which this one hasn't heard.
@MainActor
@Test func markingAsJunkNamesInboxAndArchiveWhicheverItShows() async throws {
    let mail = try Junkable { [$0.inbox] }
    var asked: [LabelChange] = []
    mail.mail.engine.onLabels = { asked += $0 }

    await mail.move(.junk)

    #expect(asked.map { Set($0.remove) } == [[mail.inbox, mail.archive.id]])
    #expect(asked.map(\.add) == [[mail.junk.id]])
}

@MainActor
@Test func mailInTrashIsMarkedNeitherWayAndADeletedOneInJunkGoesBackThere() async throws {
    let mail = try Junkable { [$0.junk.id] }
    await mail.move(.delete)
    let both: Set<Uuid> = [mail.junk.id, mail.trash.id]
    #expect(mail.labels == both)
    #expect(!mail.canMove(.junk) && !mail.canMove(.notJunk))
    func isLeaving(_ label: Uuid) -> Bool {
        let view = MailView(mailboxId: mail.mailbox, labelId: label)
        return mail.actions.isLeaving(view, threadID: mail.thread)
    }
    #expect(isLeaving(mail.junk.id) && !isLeaving(mail.trash.id))

    await mail.move(.notJunk)
    #expect(mail.labels == both)
    await mail.move(.takeOutOfTrash)
    #expect(mail.labels == [mail.junk.id])

    let deleted = try Junkable { [$0.inbox, $0.trash.id] }
    #expect(!deleted.canMove(.junk) && !deleted.canMove(.notJunk))
    await deleted.move(.junk)
    #expect(deleted.labels == [deleted.inbox, deleted.trash.id])
}

/// The key is pressed before the change to Junk is made.
@MainActor
@Test func markingAThreadWhoseMessageIsOnItsWayToAnotherPartStillMarks() async throws {
    for (from, move, part) in [
        (\Junkable.inbox, MailMove.junk, ThreadPart.rest), (\.junk.id, .notJunk, .junk),
    ] {
        let mail = try Junkable { [$0[keyPath: from]] }
        func flags() -> [Flag] { mail.mail.engine.threadMessages[mail.thread]![0].flags }

        mail.ask(move)
        mail.actions.mark(
            .starred, set: nil, mailboxID: mail.mailbox, threadID: mail.thread, part: part,
            undo: mail.mail.undo)
        await mail.actions.finish()
        #expect(flags() == [.starred])
        #expect(mail.mail.undo.undoActionName == "Star")

        // Among others, it has left the part, and only the rest of that is marked.
        let other = aMessage(threadID: mail.thread, labels: [mail[keyPath: from]])
        mail.mail.engine.threadMessages[mail.thread]![0].labels = [mail[keyPath: from]]
        mail.mail.engine.threadMessages[mail.thread]!.append(other)
        mail.ask(move)
        mail.actions.mark(
            .read, set: true, mailboxID: mail.mailbox, threadID: mail.thread, part: part,
            undo: nil)
        await mail.actions.finish()
        #expect(
            mail.mail.engine.threadMessages[mail.thread]!.map(\.flags) == [[.starred], [.read]])
    }
}

@MainActor
@Test func nothingIsMarkedInAMailboxWithNoJunk() async throws {
    let mail = try Junkable { [$0.inbox] }
    mail.mail.engine.moreLabels = [mail.archive]

    #expect(!mail.canMove(.junk) && !mail.canMove(.notJunk))
    #expect(
        mail.actions.junkMessage(
            mailboxID: mail.mailbox, threadID: mail.thread, inJunk: false) == nil)
    await mail.move(.junk)

    #expect(mail.labels == [mail.inbox] && !mail.mail.undo.canUndo)
}

/// The server threads the Message again between the change and its undo.
@MainActor
@Test func anUndoFollowsTheMessageToItsNewThread() async throws {
    let mail = try Junkable { [$0.inbox] }
    await mail.move(.junk)
    let own = mail.rethread()
    let junk = MailView(mailboxId: mail.mailbox, labelId: mail.junk.id)
    #expect(!mail.actions.isLeaving(junk, threadID: own))

    mail.mail.undo.undo()

    // On its way out of Junk, though the store has yet to hear.
    #expect(mail.actions.isLeaving(junk, threadID: own))
    await mail.actions.finish()
    #expect(mail.labels == [mail.inbox])
}

/// The change waits for the one before it, and the server threads the Message again meanwhile.
@MainActor
@Test func aMessageThatHasChangedThreadsIsStillMoved() async throws {
    let mail = try Junkable { [$0.inbox] }

    mail.ask(.junk)
    _ = mail.rethread()
    await mail.actions.finish()

    #expect(mail.labels == [mail.junk.id])
}

/// Two of the Thread's Messages are in Junk until the server hears, and one in Trash never counts.
@MainActor
@Test func aThreadInTheListIsMarkedOnlyWhenItSaysWhichMessage() throws {
    let mail = try Junkable { [$0.inbox] }
    func marked(inJunk: Bool) -> [Bool]? {
        let found = mail.actions.junkMessage(
            mailboxID: mail.mailbox, threadID: mail.thread, inJunk: inJunk)
        return found.map { [$0.id == mail.message.id, $0.isJunk] }
    }
    func add(_ labels: [Uuid]) {
        let message = aMessage(threadID: mail.thread, labels: labels)
        mail.mail.engine.threadMessages[mail.thread]!.append(message)
    }
    #expect(marked(inJunk: false) == [true, false])
    add([mail.trash.id, mail.junk.id])
    #expect(marked(inJunk: false) == [true, false])
    #expect(marked(inJunk: true) == nil)

    add([mail.inbox])
    #expect(marked(inJunk: false) == nil)
    mail.mail.engine.threadMessages[mail.thread]![0].labels = [mail.junk.id]
    #expect(marked(inJunk: true) == [true, true])
    add([mail.junk.id])
    #expect(marked(inJunk: true) == nil)
}

@MainActor
@Test func theReadersJunkButtonsLeaveOutWhatIsMovingOrInTrash() throws {
    let mail = try Junkable { [$0.inbox] }
    let engine = mail.mail.engine
    let others = [mail.junk.id, mail.trash.id].map {
        aMessage(threadID: mail.thread, labels: [$0])
    }
    engine.threadMessages[mail.thread]! += others
    func movable() -> MailActions.Movable {
        mail.actions.movable(
            engine.threadMessages[mail.thread]!, mailboxID: mail.mailbox)
    }
    let all = Set([mail.message.id] + others.map(\.id))
    #expect(movable() == .init(trash: all, junk: [mail.message.id, others[0].id]))

    mail.ask(.junk)

    #expect(movable() == .init(trash: all, junk: [others[0].id]))
}

// MARK: - Changes given up

private func dropped(
    _ position: Int64 = 1, add: [Flag] = [.starred], remove: [Flag] = [], count: UInt32 = 1,
    subject: String? = "Lunch", reason: DropReason = .tooOld,
    addLabels: [MailLabel] = [], removeLabels: [MailLabel] = [],
    labelChange: DroppedLabelChange? = nil, savesDraft: Bool = false, deletesForever: Bool = false,
    in mailboxID: Uuid? = nil
) -> DroppedAction {
    DroppedAction(
        position: position, add: add, remove: remove, addLabels: addLabels,
        removeLabels: removeLabels, labelChange: labelChange, messageCount: count, subject: subject,
        savesDraft: savesDraft, deletesForever: deletesForever, reason: reason,
        mailboxId: mailboxID)
}

@MainActor
@Test func aRejectionSaysWhatCouldntBeDoneAndWhy() {
    let title = "Too many messages to change at once"
    #expect(
        dropped(reason: .rejected(title: title)).explanation()
            == "Posthouse couldn’t star “Lunch”. The server refused it: "
            + "Too many messages to change at once.")
    let others = [
        dropped(add: [], remove: [.starred], subject: ""),
        dropped(add: [.read], count: 12),
        dropped(add: [], remove: [.read], subject: nil, reason: .mailboxGone),
    ]
    #expect(
        others.map { $0.explanation() } == [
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
    let (trash, junk) = (aLabel("Trash", .trash), aLabel("Junk", .junk))
    let changes = [
        dropped(add: [], addLabels: [trash]),
        dropped(add: [], count: 3, removeLabels: [trash]),
        dropped(add: [], addLabels: [archive], removeLabels: [inbox]),
        dropped(add: [], count: 3, addLabels: [inbox], removeLabels: [archive]),
        // It was in Archive already, so this only took it out of Inbox.
        dropped(add: [], removeLabels: [inbox]),
        // They had gone from the store.
        dropped(add: []),
        dropped(add: [], addLabels: [junk], removeLabels: [inbox, archive]),
        dropped(add: [], addLabels: [inbox], removeLabels: [junk]),
        dropped(add: [], addLabels: [aLabel("Work")]),
        dropped(add: [], count: 3, removeLabels: [aLabel("Work")]),
        // As undoing that does, for a Message it left in the Inbox.
        dropped(add: [], addLabels: [aLabel("Work")], removeLabels: [inbox]),
        // It had no other, so it would have gone to the Inbox.
        dropped(add: [], addLabels: [inbox], removeLabels: [aLabel("Work")]),
        dropped(add: [], labelChange: .make(name: "Work")),
        dropped(add: [], labelChange: .rename(from: "Work", to: "Jobs")),
        dropped(add: [], labelChange: .rename(from: nil, to: "Jobs")),
        dropped(add: [], labelChange: .delete(name: "Work")),
        dropped(add: [], labelChange: .delete(name: nil)),
    ]
    let why = "It waited over 90 days to reach the server."
    #expect(
        changes.map { $0.explanation() } == [
            "Posthouse couldn’t delete “Lunch”. \(why)",
            "Posthouse couldn’t move 3 messages out of Trash. \(why)",
            "Posthouse couldn’t archive “Lunch”. \(why)",
            "Posthouse couldn’t move 3 messages back to Inbox. \(why)",
            "Posthouse couldn’t archive “Lunch”. \(why)",
            "Posthouse couldn’t change the labels of “Lunch”. \(why)",
            "Posthouse couldn’t mark “Lunch” as junk. \(why)",
            "Posthouse couldn’t mark “Lunch” as not junk. \(why)",
            "Posthouse couldn’t add the label “Work” to “Lunch”. \(why)",
            "Posthouse couldn’t take the label “Work” off 3 messages. \(why)",
            "Posthouse couldn’t add the label “Work” to “Lunch”. \(why)",
            "Posthouse couldn’t take the label “Work” off “Lunch”. \(why)",
            "Posthouse couldn’t make the label “Work”. \(why)",
            "Posthouse couldn’t rename the label “Work” to “Jobs”. \(why)",
            "Posthouse couldn’t rename a label to “Jobs”. \(why)",
            "Posthouse couldn’t delete the label “Work”. \(why)",
            "Posthouse couldn’t delete a label. \(why)",
        ])
    let taken = dropped(add: [], reason: .otherLabelUsed, labelChange: .make(name: "Work"))
    #expect(
        taken.explanation()
            == "Posthouse couldn’t make the label “Work”. Another device had already made one called "
            + "that. Mail you added to yours has that one instead.")
}

@MainActor
@Test func manyChangesGivenUpTakeTwoLines() {
    let two = (1...2).map { dropped($0, subject: "Mail \($0)") }
    let lines = DroppedActionsView.lines(for: two)
    #expect(lines.count == 2)
    #expect(lines[0].text.contains("Mail 2"))

    let many = (1...20).map { dropped($0, subject: "Mail \($0)") }
    let fewer = DroppedActionsView.lines(for: many)
    #expect(fewer.count == 2)
    #expect(fewer.last?.text == "19 other changes couldn’t be made either.")
}

/// Whoever sent the message chose its subject, which can be of any length.
@MainActor
@Test func aChangeGivenUpNamesNoMoreThanTheStartOfALongSubject() {
    let long = String(repeating: "A subject that goes on ", count: 40)
    for action in [dropped(subject: long), unsent(.tooOld, subject: long)] {
        let said = action.explanation()
        #expect(said.contains("“A subject that goes on "))
        #expect(said.contains("…”"))
        #expect(said.count < 200)
    }
}

private func unsent(
    _ why: UnsentReason, at position: Int64 = 1, subject: String? = "Lunch", hasDraft: Bool = true,
    in mailboxID: Uuid? = nil
) -> DroppedAction {
    let content = DraftContent(to: "ada@example.org", cc: "", bcc: "", subject: "", text: "Hi")
    let draft = StrandedDraft(mailboxId: UUID(), draft: OpenDraft(id: UUID(), content: content))
    return DroppedAction(
        position: position, add: [], remove: [], addLabels: [], removeLabels: [], labelChange: nil,
        messageCount: 1, subject: subject, savesDraft: false, reason: .tooOld,
        unsent: Unsent(why: why, draft: hasDraft ? draft : nil), mailboxId: mailboxID)
}

/// One Mailbox needs no name. One that has gone has none that anybody knows.
@MainActor
@Test func aChangeGivenUpNamesItsMailboxWhenThereAreTwo() throws {
    let (session, engine, _) = try aSignedInSession()
    let (second, first) = (SecondMailbox(), engine.mailbox.id)
    #expect(session.addressesToTellApart.isEmpty)
    second.join(engine)
    let addresses = session.addressesToTellApart
    func said(_ dropped: DroppedAction...) -> [String] {
        DroppedActionsView.lines(for: dropped, addresses: addresses).map(\.text)
    }

    let why = "It waited over 90 days to reach the server."
    #expect(
        said(dropped(1, in: first), dropped(2, in: second.mailbox.id)) == [
            "Posthouse couldn’t star “Lunch” in hello@posthouse.example. \(why)",
            "Posthouse couldn’t star “Lunch” in joel@example.com. \(why)",
        ])
    #expect(
        said(dropped(reason: .mailboxGone, in: UUID())) == [
            "Posthouse couldn’t star “Lunch”. You can’t open its mailbox any more."
        ])
    let unsent = said(
        unsent(.noRecipients, at: 1, in: first),
        unsent(.noRecipients, at: 2, in: second.mailbox.id),
        unsent(.noRecipients, at: 3, in: second.mailbox.id))
    #expect(unsent[0].hasPrefix("“Lunch” wasn’t sent from hello@posthouse.example. It isn’t to "))
    #expect(
        unsent[1]
            == "2 other messages weren’t sent either. Look in Drafts of hello@posthouse.example "
            + "and joel@example.com.")
}

/// Even when both have a Message of the one ID, as two drafts can.
@MainActor
@Test func deletingForGoodInOneMailboxLeavesTheOther() async throws {
    let mail = try Mail()
    let (engine, actions, second) = (mail.engine, mail.session.actions, SecondMailbox())
    let trash = aLabel("Trash", .trash)
    engine.moreLabels = [trash]
    second.join(engine)
    let ours = aMessage(labels: [trash.id])
    var theirs = ours
    theirs.labels = [second.trash.id]
    let (thread, key) = (ours.threadId, [second.mailbox.id, ours.threadId])
    engine.threadMessages[thread] = [ours]
    engine.moreThreads[key] = [theirs]

    let unwanted = actions.inTrash(mailboxID: second.mailbox.id, threadID: thread)
    #expect(unwanted == [theirs])
    actions.deleteForever(unwanted, mailboxID: second.mailbox.id, writing: [])
    await actions.finish()

    #expect(engine.moreThreads[key] == [])
    #expect(engine.threadMessages[thread] == [ours])
}

/// Both have the message, under IDs of their own, and either can be undone after the other.
@MainActor
@Test func whatIsDoneInOneMailboxIsUndoneThere() async throws {
    let mail = try Mail()
    let (engine, actions, second) = (mail.engine, mail.session.actions, SecondMailbox())
    let archive = aLabel("Archive", .archive)
    engine.moreLabels = [archive]
    second.join(engine)
    let (ours, theirs) = (
        aMessage(labels: [engine.inboxLabel.id]), aMessage(labels: [second.inbox.id])
    )
    engine.threadMessages[ours.threadId] = [ours]
    let key = [second.mailbox.id, theirs.threadId]
    engine.moreThreads[key] = [theirs]
    var labels: [[Uuid]?] {
        [engine.threadMessages[ours.threadId]?[0].labels, engine.moreThreads[key]?[0].labels]
    }

    actions.move(
        .archive, mailboxID: second.mailbox.id, threadID: theirs.threadId, undo: mail.undo)
    await actions.finish()
    #expect(labels == [[engine.inboxLabel.id], [second.archive.id]])
    // An undo group closes as the run loop turns.
    try await Task.sleep(for: .milliseconds(10))
    actions.move(
        .archive, mailboxID: engine.mailbox.id, threadID: ours.threadId, undo: mail.undo)
    await actions.finish()
    #expect(labels == [[archive.id], [second.archive.id]])
    try await Task.sleep(for: .milliseconds(10))

    mail.undo.undo()
    await actions.finish()
    #expect(labels == [[engine.inboxLabel.id], [second.archive.id]])
    mail.undo.undo()
    await actions.finish()
    #expect(labels == [[engine.inboxLabel.id], [second.inbox.id]])
}

/// Each says what happened and what to do about it, and no two say the same.
@MainActor
@Test func aMessageThatWasntSentSaysWhyAndWhatToDo() {
    let reasons: [UnsentReason] = [
        .alreadySent, .draftChanged, .draftInTrash, .sendingNotAllowed, .fromNotAllowed,
        .domainNotReady, .noRecipients, .badRecipients, .tooManyRecipients, .tooLarge, .mailboxGone,
        .tooOld, .other(title: "That address is blocked"),
        .suppressedAddresses(addresses: ["ann@example.org"]),
        .dailyLimit(retryAt: nil), .dailyLimit(retryAt: .distantPast),
        .dailyLimit(retryAt: .distantFuture), .domainInReview, .domainRefused, .repeatNotAgreed,
    ]
    let said = reasons.map { unsent($0).explanation() }
    #expect(Set(said).count == reasons.count)
    #expect(said.allSatisfy { $0.hasPrefix("“Lunch” wasn’t sent. ") })
    #expect(
        said[2]
            == "“Lunch” wasn’t sent. The draft was moved to Trash on another device. Find it in "
            + "Trash, choose Message > Move Out of Trash, then send it.")
    #expect(said[3].contains("Write to postmaster@posthouse.email"))
    #expect(said[12].contains("The server refused it: That address is blocked."))
    #expect(
        said[17]
            == "“Lunch” wasn’t sent. The domain it’s from is being looked at. The message is in "
            + "Drafts. You can send it again once that’s done. If it takes long, write to "
            + "postmaster@posthouse.email from another account.")
    #expect(
        said[18]
            == "“Lunch” wasn’t sent. The domain it’s from can’t send mail with Posthouse. The "
            + "message is in Drafts. Write to postmaster@posthouse.email from another account to "
            + "ask why.")
    #expect(unsent(.tooOld, subject: "").explanation().hasPrefix("“No Subject” wasn’t sent. "))
    #expect(unsent(.tooOld, subject: nil).explanation().hasPrefix("A message wasn’t sent. "))
}

/// The server's day is UTC's, and whoever reads this goes by their own clock. Once the time has
/// come, it isn't named as if it were still ahead.
@MainActor
@Test func aMessageOverTheDailyLimitSaysWhenItCanGo() throws {
    // Midnight UTC, as 30 December 2026 becomes the 31st.
    let midnight = Date(timeIntervalSince1970: 1_798_675_200)
    let reason = UnsentReason.dailyLimit(retryAt: midnight)
    func said(_ zone: String, now: Date) throws -> String {
        reason.explanation(
            now: now, timeZone: try #require(TimeZone(identifier: zone)),
            locale: Locale(identifier: "en_GB"))
    }
    let before = midnight - 1
    #expect(
        try said("Europe/London", now: before)
            == "It would have taken your workspace over the number of people it can send to in a "
            + "day. The message is in Drafts. You can send it again from 31 Dec 2026 at 0:00.")
    #expect(try said("America/New_York", now: before).hasSuffix("from 30 Dec 2026 at 19:00."))
    #expect(try said("Asia/Tokyo", now: before).hasSuffix("from 31 Dec 2026 at 9:00."))
    #expect(try said("Asia/Tokyo", now: midnight).hasSuffix("You can send it again now."))

    // The limit can rise at any second. The minute that begins before it would be too early.
    let rises = UnsentReason.dailyLimit(retryAt: midnight + 1)
    let london = try #require(TimeZone(identifier: "Europe/London"))
    let action = unsent(.dailyLimit(retryAt: midnight + 1))
    #expect(
        rises.explanation(now: midnight, timeZone: london, locale: Locale(identifier: "en_GB"))
            .hasSuffix("from 31 Dec 2026 at 0:01."))
    #expect(rises.explanation(now: midnight + 1).hasSuffix("You can send it again now."))

    // The notice's lines go by the time zone they are given.
    let tokyo = try #require(TimeZone(identifier: "Asia/Tokyo"))
    #expect(
        DroppedActionsView.lines(for: [action], now: before, timeZone: london)
            != DroppedActionsView.lines(for: [action], now: before, timeZone: tokyo))

    // No day has room for this one, so it names none.
    let never = UnsentReason.dailyLimit(retryAt: nil).explanation()
    #expect(never.hasSuffix("Take some of them out, then send it again."))
}

/// A time that passes changes what a notice says, and isn't news for VoiceOver by itself.
@MainActor
@Test func aNoticeOfTheDailyLimitGoesByTheClock() {
    let retryAt = Date(timeIntervalSince1970: 1_798_675_200)
    let (first, second) = (
        unsent(.dailyLimit(retryAt: retryAt), at: 1), unsent(.noRecipients, at: 2)
    )
    let hidden = [first, unsent(.draftInTrash, at: 3), unsent(.badRecipients, at: 4)]
    func isReady(at time: Date) -> [Bool?] {
        [
            DroppedActionsView.lines(for: [first], now: time)[0].text,
            DroppedActionsView.lines(for: hidden, now: time)[1].details,
        ].map { $0?.contains("You can send it again now.") }
    }
    #expect(isReady(at: retryAt - 1) == [false, false])
    #expect(isReady(at: retryAt) == [true, true])
    let news = DroppedActionsView.news(in: [first, second], after: [first], at: retryAt)
    #expect(news.map(\.text) == [second.explanation()])
}

/// It names them, as far as there is room, and says what to do about them.
@MainActor
@Test func aMessageToAddressesThatDontExistNamesThem() {
    func said(_ addresses: String...) -> String {
        unsent(.suppressedAddresses(addresses: addresses)).explanation()
    }
    #expect(
        said("Ann@example.org")
            == "“Lunch” wasn’t sent. Ann@example.org doesn’t exist, so the message wasn’t sent to "
            + "anybody. It’s in Drafts. Correct the address or take it out, then send it again. If "
            + "it does exist, write to postmaster@posthouse.email.")
    #expect(
        said("a@example.org", "b@example.org")
            == "“Lunch” wasn’t sent. a@example.org and b@example.org don’t exist, so the message "
            + "wasn’t sent to anybody. It’s in Drafts. Correct those addresses or take them out, "
            + "then send it again. If they do exist, write to postmaster@posthouse.email.")
    // How a list is joined goes by the Mac's region.
    for (count, others) in [(4, "and 1 other don’t exist"), (1000, "and 997 others don’t exist")] {
        let many = (1...count).map { "person\($0)@example.org" }
        let text = unsent(.suppressedAddresses(addresses: many)).explanation()
        #expect(text.contains("sent. person1@example.org, person2@example.org, person3@"))
        #expect(text.contains(others))
        #expect(!text.contains("person4"))
    }

    let long = String(repeating: "a", count: 300) + "@example.org"
    #expect(said(long).contains("aaa…"))
    #expect(said(long).contains("@example.org doesn’t exist"))
    // One of those is enough, since the tooltip has them all.
    #expect(said(long, long, long, long).contains("@example.org and 3 others don’t exist"))
}

/// Two long ones would leave no room for the list in the smallest window.
@MainActor
@Test func twoLongMessagesNotSentTakeOneLineAndACount() {
    let short = unsent(.suppressedAddresses(addresses: ["ann@example.org"]), at: 1)
    let many = (1...20).map { "person\($0)@example.org" }
    let long = unsent(.suppressedAddresses(addresses: many), at: 2)

    #expect(DroppedActionsView.lines(for: [short, short]).map(\.draft) == [1, 1])
    let lines = DroppedActionsView.lines(for: [long, long])
    #expect(lines.map(\.draft) == [2, nil])
    #expect(lines[1].text == "1 other message wasn’t sent either. Look in Drafts.")
    let inTrash = unsent(.draftInTrash, at: 1, subject: aLongSubject)
    let wide = (1...4).map { String(repeating: "a", count: 20) + "\($0)@example.org" }
    let longest = unsent(
        .suppressedAddresses(addresses: wide), at: 2, subject: aLongSubject)
    #expect(
        DroppedActionsView.lines(for: [inTrash, longest]).last?.text
            == "1 other message wasn’t sent either. Look in Trash.")
    // Nothing is counted when there is only one, however long.
    #expect(DroppedActionsView.lines(for: [long]).count == 1)
}

/// A message that somebody thinks has gone matters more than a star, however many of those came
/// after it.
@MainActor
@Test func messagesNotSentComeFirstAndOpenTheirDrafts() {
    let changes = (5...20).map { dropped($0) }
    let two = [unsent(.tooLarge, hasDraft: false), unsent(.draftChanged, at: 2)]
    #expect(DroppedActionsView.lines(for: two).map(\.draft) == [2, nil])
    let lines = DroppedActionsView.lines(for: two.suffix(1) + changes)
    #expect(lines.map(\.draft) == [2, nil])
    #expect(lines[1].text == "16 other changes couldn’t be made either.")

    let many = DroppedActionsView.lines(for: (1...5).map { unsent(.sendingNotAllowed, at: $0) })
    #expect(many.map(\.draft) == [5, nil])
    #expect(many[1].text == "4 other messages weren’t sent either. Look in Drafts.")
}

/// OK dismisses all of them, so the last line counts every one that has none of its own.
@MainActor
@Test func theLastLineCountsMessagesAndChangesAlike() {
    let messages = (1...3).map { unsent(.tooOld, at: $0) }
    let lines = DroppedActionsView.lines(for: messages + (4...8).map { dropped($0) })
    #expect(
        lines.last?.text
            == "2 other messages weren’t sent either. Look in Sent first, in case any went, then in "
            + "Drafts. 5 other changes couldn’t be made.")
    let one = DroppedActionsView.lines(for: messages.suffix(2) + [dropped(4)])
    #expect(
        one.last?.text
            == "1 other message wasn’t sent either. Look in Sent first, in case it went, then in "
            + "Drafts. 1 other change couldn’t be made.")
}

/// What the last line says of those it hides must be so of each. If one may have gone, or went from
/// another device, whoever sent it again from Drafts would send it twice.
@MainActor
@Test func theLastLineSaysOnlyWhatIsSoOfWhatItHides() {
    let either = "1 other message wasn’t sent either."
    let both = "2 other messages weren’t sent either."
    let here = "What you wrote is still on this Mac."
    let cases: [([UnsentReason], String)] = [
        ([.draftInTrash], "\(either) Look in Trash."),
        ([.tooOld], "\(either) Look in Sent first, in case it went, then in Drafts."),
        ([.alreadySent], "\(either) Look in Sent first, in case it went, then in Drafts."),
        ([.repeatNotAgreed], "\(either) Look in Sent first, in case it went, then in Drafts."),
        ([.tooLarge], "\(either) \(here)"),
        ([.mailboxGone], "\(either) \(here)"),
        ([.draftChanged, .other(title: "No")], "\(both) Look in Drafts."),
        ([.dailyLimit(retryAt: .distantFuture)], "\(either) Look in Drafts."),
        ([.domainInReview], "\(either) Look in Drafts."),
        ([.domainRefused], "\(either) Look in Drafts."),
        ([.dailyLimit(retryAt: nil), .draftInTrash], "\(both) Look in Drafts and Trash."),
        ([.draftInTrash, .noRecipients], "\(both) Look in Drafts and Trash."),
        (
            [.tooOld, .draftInTrash],
            "\(both) Look in Sent first, in case any went, then in Drafts and Trash."
        ),
        (
            [.tooLarge, .noRecipients],
            "\(both) Look in Drafts. What you wrote in one of them is still on this Mac."
        ),
    ]
    for (hidden, said) in cases {
        let hidden = hidden.enumerated().map { unsent($1, at: Int64($0) + 1) }
        #expect(DroppedActionsView.summary(of: hidden) == said)
        let shown = unsent(.suppressedAddresses(addresses: manyAddresses), at: 9)
        let lines = DroppedActionsView.lines(for: [hidden[0]] + hidden + [shown])
        #expect(lines.map(\.draft) == [9, nil])
    }
    // Its draft has gone since, so there is nowhere to look for that.
    let gone = unsent(.noRecipients, hasDraft: false)
    #expect(DroppedActionsView.summary(of: [gone]) == either)
    let old = unsent(.tooOld, hasDraft: false)
    #expect(DroppedActionsView.summary(of: [old]) == "\(either) Look in Sent, in case it went.")
}

private let aLongSubject = String(repeating: "A subject that goes on ", count: 9)
private let manyAddresses = (1...80).map { "person\($0)@example.org" }

/// What there is no room for is in the tooltip, which VoiceOver reads too.
@MainActor
@Test func whatALineLeavesOutIsInItsDetails() throws {
    func lines(_ dropped: DroppedAction...) -> [DroppedActionsView.Line] {
        DroppedActionsView.lines(for: dropped)
    }
    #expect(lines(unsent(.noRecipients), dropped(2)).allSatisfy { $0.details == nil })
    let three = Array(manyAddresses.prefix(3))
    #expect(lines(unsent(.suppressedAddresses(addresses: three)))[0].details == nil)

    let twenty = Array(manyAddresses.prefix(20))
    let details = try #require(lines(unsent(.suppressedAddresses(addresses: twenty)))[0].details)
    #expect(details == twenty.joined(separator: "\n"))
    let long = String(repeating: "a", count: 240) + "@example.org"
    #expect(lines(unsent(.suppressedAddresses(addresses: [long])))[0].details == long)

    // Up to a bound, each and all.
    let most = lines(unsent(.suppressedAddresses(addresses: manyAddresses)))[0].details
    #expect(most?.split(separator: "\n").count == 51)
    #expect(most?.hasSuffix("person50@example.org\nand 30 others") == true)
    let endless = String(repeating: "a", count: 9000)
    let bounded = lines(unsent(.suppressedAddresses(addresses: [endless])))[0].details
    #expect(try #require(bounded).count <= 320)

    // The last line's says all of what it hides.
    let hidden = [
        unsent(.suppressedAddresses(addresses: twenty), at: 1), unsent(.draftInTrash, at: 2),
        unsent(.tooOld, at: 3),
    ]
    let last = try #require(
        DroppedActionsView.lines(for: hidden + [unsent(.noRecipients, at: 4)]).last?.details)
    #expect(last.contains(hidden[1].explanation()))
    #expect(last.contains(hidden[2].explanation()))
    #expect(last.contains("person20@example.org"))
}

/// VoiceOver has read the others already. One read again as another goes would sound like news of
/// the message just sent.
@MainActor
@Test func onlyWhatWasJustGivenUpIsReadOut() {
    let (first, second) = (unsent(.tooOld, at: 1), unsent(.badRecipients, at: 2))
    let (third, change) = (unsent(.noRecipients, at: 3), dropped(4))
    func news(_ now: [DroppedAction], after before: [DroppedAction]) -> [String] {
        DroppedActionsView.news(in: now, after: before).map(\.text)
    }
    #expect(news([first, second], after: []) == [second.explanation(), first.explanation()])
    #expect(news([first, second], after: [first]) == [second.explanation()])
    // One sent again. The line for the next may never have shown, but isn't new.
    #expect(news([first], after: [first, second]).isEmpty)
    #expect(news([first, second], after: [first, second, third]).isEmpty)
    // One goes as another comes.
    #expect(news([first, change], after: [first, second]) == [change.explanation()])
}

/// A Thread of one draft that waits to be sent.
@MainActor
private struct Outgoing {
    let mail: Mail
    let message: Message
    let trash = aLabel("Trash", .trash)
    let work = aLabel("Work")
    var tooLate: Int { counted.count }
    private let counted = Counted()

    private final class Counted { var count = 0 }

    init() throws {
        mail = try Mail()
        let drafts = aLabel("Drafts", .drafts)
        mail.engine.moreLabels = [drafts, trash, work, aLabel("Archive", .archive)]
        var message = aMessage(labels: [drafts.id], flags: [.read])
        message.isSending = true
        self.message = message
        mail.engine.threadMessages[message.threadId] = [message]
        mail.session.actions.onTooLateToStop = { [counted] in counted.count += 1 }
    }

    func delete() async {
        mail.session.actions.move(
            .delete, mailboxID: mail.engine.mailbox.id, threadID: message.threadId, undo: mail.undo)
        await mail.session.actions.finish()
    }
}

@MainActor
@Test func deletingAMessageThatWaitsToBeSentSaysThatItWont() async throws {
    let outgoing = try Outgoing()
    await outgoing.delete()
    #expect(outgoing.mail.said.lines == ["Moved to Trash", "It won’t be sent, quietly"])
    #expect(outgoing.tooLate == 0)
}

@MainActor
@Test func aMessageThatMayHaveGoneIsSaidToBeTooLateToStop() async throws {
    let outgoing = try Outgoing()
    outgoing.mail.engine.tooLate = [outgoing.message.id]
    await outgoing.delete()
    #expect(outgoing.mail.said.lines.isEmpty)
    #expect(outgoing.tooLate == 1)
    #expect(!outgoing.mail.undo.canUndo)
}

@MainActor
@Test func aMessageThatWaitsToBeSentTakesNoLabel() throws {
    let outgoing = try Outgoing()
    let (actions, mailbox) = (outgoing.mail.session.actions, outgoing.mail.engine.mailbox.id)
    let thread = outgoing.message.threadId
    #expect(actions.labelChoices(mailboxID: mailbox, threadID: thread, part: .rest) == nil)
    let label = MailMove.label(outgoing.work.id, name: "Work", on: true)
    #expect(!actions.canMove(label, mailboxID: mailbox, threadID: thread, part: .rest))
    #expect(actions.canMove(.delete, mailboxID: mailbox, threadID: thread, part: .rest))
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

/// The app stays for one that waits, or it would go only once Posthouse was next opened.
@MainActor
@Test func aSessionKnowsWhetherAMessageWaitsToBeSent() async throws {
    let (session, engine, events) = try aSignedInSession()
    let drafts = aLabel("Drafts", .drafts)
    engine.moreLabels = [drafts]
    let view = MailView(mailboxId: engine.mailbox.id, labelId: drafts.id)
    func row(isSending: Bool) -> Row {
        Row(
            threadId: UUID(), sortedAt: .now, receivedAt: .now, subject: "", snippet: "",
            people: [], messageCount: 1, unread: false, starred: false, isSending: isSending)
    }
    engine.viewRows[view] = (1...60).map { _ in row(isSending: false) }
    #expect(!session.hasMessageWaiting)
    // Sending an old draft leaves it where it is in the list.
    engine.viewRows[view]?.append(row(isSending: true))
    #expect(session.hasMessageWaiting)
    engine.viewRows[view] = []
    engine.failNextRows = true
    #expect(session.hasMessageWaiting, "one may")

    events.yield(.signedOut(.signedOut))
    await waitUntil { session.engine == nil }
    #expect(!session.hasMessageWaiting)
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

/// Two Mailboxes can each have a Thread with one ID: a new draft's has the ID the app gave it.
@MainActor
@Test func aChangeStillBeingKeptIsOnlySeenInItsOwnMailbox() async throws {
    let mail = try Mail()
    let (engine, thread) = (mail.engine, mail.newest.threadId)
    let other = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "sales@example.com", version: 1)
    engine.moreLabels = [aLabel("Trash", .trash)]
    engine.moreMailboxes = [(other, [aLabel("Trash", .trash)])]
    engine.moreThreads[[other.id, thread]] = [mail.newest]
    let actions = mail.session.actions

    actions.move(.delete, mailboxID: engine.mailbox.id, threadID: thread, undo: mail.undo)

    let id = mail.newest.id
    func canDelete(in mailboxID: Uuid) -> Bool {
        actions.canMove(.delete, mailboxID: mailboxID, threadID: thread, messageID: id)
    }
    #expect(!canDelete(in: engine.mailbox.id))
    #expect(canDelete(in: other.id))
    await actions.finish()
}

@MainActor
@Test func aDraftIsNeitherArchivedNorJunkButCanBeDeletedStarredAndMarked() async throws {
    let mail = try Mail()
    let (engine, actions) = (mail.engine, mail.session.actions)
    let drafts = aLabel("Drafts", .drafts)
    let trash = aLabel("Trash", .trash)
    engine.moreLabels = [aLabel("Archive", .archive), aLabel("Junk", .junk), drafts, trash]
    let draft = aMessage(labels: [drafts.id], flags: [.read])
    engine.threadMessages[draft.threadId] = [draft]
    let (mailbox, thread) = (engine.mailbox.id, draft.threadId)

    #expect(!actions.canMove(.archive, mailboxID: mailbox, threadID: thread))
    #expect(!actions.canMove(.junk, mailboxID: mailbox, threadID: thread, messageID: draft.id))
    #expect(actions.canMove(.delete, mailboxID: mailbox, threadID: thread))
    let movable = actions.movable([draft], mailboxID: mailbox)
    #expect(movable == .init(trash: [draft.id]))

    actions.move(.junk, mailboxID: mailbox, threadID: thread, undo: mail.undo)
    await actions.finish()
    #expect(engine.threadMessages[thread]?[0].labels == [drafts.id])

    actions.mark(.starred, set: true, mailboxID: mailbox, threadID: thread, undo: mail.undo)
    actions.move(.delete, mailboxID: mailbox, threadID: thread, undo: mail.undo)
    await actions.finish()
    let after = try #require(engine.threadMessages[thread]?[0])
    #expect(after.labels.contains(trash.id))
    #expect(after.flags.contains(.starred))
}

@MainActor
@Test func aSaveThatCouldntReachTheServerSaysItsTextIsKept() {
    let said = dropped(add: [], savesDraft: true).explanation()
    #expect(said.hasSuffix("Its text is still on this Mac."))
    #expect(said.contains("save the draft"))
}

@MainActor
@Test func aDeleteForeverThatWasGivenUpIsTold() {
    let explanation = dropped(add: [], count: 3, deletesForever: true).explanation()
    #expect(explanation.hasPrefix("Posthouse couldn’t delete 3 messages forever."))
}

// MARK: - A draft the server kept as another

/// A draft beside another Message of its Thread, which another Mac has gone on with too. The server
/// has yet to say that it kept what this Mac saved as another Message.
@MainActor
private struct TornDraft {
    enum Way: CaseIterable { case window, list, star }

    let mail: Mail
    let drafts = aLabel("Drafts", .drafts)
    let trash = aLabel("Trash", .trash)
    let draft: Message
    let thread: Uuid
    /// What its window calls it.
    let id = UUID()
    var engine: FakeEngine { mail.engine }
    var actions: MailActions { mail.session.actions }

    init() throws {
        mail = try Mail()
        thread = mail.newest.threadId
        draft = aMessage(threadID: thread, labels: [drafts.id], flags: [.read])
        mail.engine.moreLabels = [drafts, trash]
        mail.engine.threadMessages[thread] = [draft]
        mail.engine.draftStates[id] = DraftState(
            messageId: draft.id, place: .waiting, isListed: true, inTrash: false)
    }

    func act(_ way: Way) async {
        let mailbox = engine.mailbox.id
        switch way {
        case .window: actions.trash(draft: id, mailboxID: mailbox, undo: mail.undo)
        case .list: actions.move(.delete, mailboxID: mailbox, threadID: thread, undo: mail.undo)
        case .star:
            actions.mark(.starred, set: true, mailboxID: mailbox, threadID: thread, undo: mail.undo)
        }
        await actions.finish()
        engine.draftStates[id] = nil
    }

    func undo() async {
        mail.undo.undo()
        await actions.finish()
    }

    func redo() async {
        mail.undo.redo()
        await actions.finish()
    }

    /// Whether what was done shows on the Message.
    func isDone(_ message: Uuid) -> Bool {
        let found = engine.threadMessages.values.joined().first { $0.id == message }
        return found.map { $0.labels.contains(trash.id) || $0.flags.contains(.starred) } ?? false
    }

    /// The other Mac's, as it left it.
    var isTheirsUntouched: Bool {
        let theirs = engine.threadMessages[thread]?.first { $0.id == draft.id }
        return theirs?.labels == [drafts.id] && theirs?.flags == [.read]
    }
}

@MainActor
@Test(arguments: TornDraft.Way.allCases)
private func undoAndRedoFollowADraftKeptAsAnother(way: TornDraft.Way) async throws {
    let torn = try TornDraft()
    await torn.act(way)
    let ours = torn.engine.keepAsAnother(torn.draft.id, theirs: [torn.drafts.id])
    #expect(torn.isDone(ours) && torn.isTheirsUntouched)

    for _ in 0..<2 {
        await torn.undo()
        #expect(!torn.isDone(ours) && torn.isTheirsUntouched)
        await torn.redo()
        #expect(torn.isDone(ours) && torn.isTheirsUntouched)
    }
}

@MainActor
@Test(arguments: TornDraft.Way.allCases)
private func aRedoFollowsADraftKeptAsAnotherSinceTheUndo(way: TornDraft.Way) async throws {
    let torn = try TornDraft()
    await torn.act(way)
    await torn.undo()
    let ours = torn.engine.keepAsAnother(torn.draft.id, theirs: [torn.drafts.id])

    await torn.redo()

    #expect(torn.isDone(ours) && torn.isTheirsUntouched)
}

/// The undo waits for a change before it. Until it is made, what is shown says where it will leave
/// each.
@MainActor
@Test func anUndoThatWaitsFollowsADraftKeptAsAnotherMeanwhile() async throws {
    let torn = try TornDraft()
    await torn.act(.list)
    let gate = ManualPause()
    torn.engine.onFlag = { try? await gate.wait() }
    let mailbox = torn.engine.mailbox.id
    torn.actions.mark(.read, set: false, mailboxID: mailbox, threadID: torn.thread, undo: nil)
    await waitUntil { gate.count == 1 }
    torn.mail.undo.undo()

    let ours = torn.engine.keepAsAnother(torn.draft.id, theirs: [torn.drafts.id])

    let inTrash = MailView(mailboxId: mailbox, labelId: torn.trash.id)
    #expect(torn.actions.isLeaving(inTrash, threadID: ours))
    func canMove(_ move: MailMove, _ message: Uuid, of thread: Uuid) -> Bool {
        torn.actions.canMove(move, mailboxID: mailbox, threadID: thread, messageID: message)
    }
    #expect(canMove(.delete, ours, of: ours) && !canMove(.takeOutOfTrash, ours, of: ours))
    #expect(canMove(.delete, torn.draft.id, of: torn.thread))
    gate.end()
    await torn.actions.finish()
    #expect(!torn.isDone(ours))
}

/// Another Mac replaces the draft, all of it saved before, once its delete has been asked for.
@MainActor
@Test func aDeleteOfADraftReplacedMeanwhileDoesNothing() async throws {
    let torn = try TornDraft()
    torn.engine.draftStates[torn.id]?.place = .server
    let gate = ManualPause()
    torn.engine.onFlag = { try? await gate.wait() }
    let mailbox = torn.engine.mailbox.id
    torn.actions.mark(.read, set: true, mailboxID: mailbox, threadID: torn.thread, undo: nil)
    await waitUntil { gate.count == 1 }
    func canDelete() -> Bool {
        torn.actions.canMove(
            .delete, mailboxID: mailbox, threadID: torn.thread, messageID: torn.draft.id)
    }
    let drafts = MailView(mailboxId: mailbox, labelId: torn.drafts.id)
    torn.actions.trash(draft: torn.id, mailboxID: mailbox, undo: torn.mail.undo)
    #expect(!canDelete() && torn.actions.isLeaving(drafts, threadID: torn.thread))

    torn.engine.draftStates[torn.id]?.place = .replaced

    #expect(canDelete() && !torn.actions.isLeaving(drafts, threadID: torn.thread))
    gate.end()
    await torn.actions.finish()
    #expect(torn.isTheirsUntouched)
    #expect(!torn.mail.undo.canUndo)
    #expect(!torn.mail.said.lines.contains("Moved to Trash"))
}

extension TornDraft {
    /// Asks for it and doesn't wait, as from the list, or for the draft alone, as from the reader.
    enum Command: CaseIterable { case thread, message, star, unread }

    func ask(_ command: Command) {
        let mailbox = engine.mailbox.id
        switch command {
        case .thread: actions.move(.delete, mailboxID: mailbox, threadID: thread, undo: mail.undo)
        case .message:
            actions.move(
                .delete, mailboxID: mailbox, threadID: thread, messageID: draft.id, undo: mail.undo)
        case .star:
            actions.mark(.starred, set: nil, mailboxID: mailbox, threadID: thread, undo: mail.undo)
        case .unread:
            actions.mark(.read, set: false, mailboxID: mailbox, threadID: thread, undo: mail.undo)
        }
    }

    func isDone(_ command: Command, _ message: Uuid) -> Bool {
        let found = engine.threadMessages.values.joined().first { $0.id == message }
        guard let found else { return false }
        return switch command {
        case .thread, .message: found.labels.contains(trash.id)
        case .star: found.flags.contains(.starred)
        case .unread: !found.flags.contains(.read)
        }
    }

    /// Holds every change behind one to another Thread, until it is ended.
    func hold() async -> ManualPause {
        let gate = ManualPause()
        engine.onFlag = { try? await gate.wait() }
        let other = aMessage(labels: [engine.inboxLabel.id])
        engine.threadMessages[other.threadId] = [other]
        actions.mark(
            .starred, set: true, mailboxID: engine.mailbox.id, threadID: other.threadId, undo: nil)
        await waitUntil { gate.count == 1 }
        engine.onFlag = {}
        return gate
    }
}

/// The server answers while the command waits for a change before it.
@MainActor
@Test(arguments: TornDraft.Command.allCases)
private func aCommandThatWaitsFollowsADraftKeptAsAnother(command: TornDraft.Command) async throws {
    let torn = try TornDraft()
    let beside = aMessage(threadID: torn.thread, labels: [torn.engine.inboxLabel.id])
    torn.engine.threadMessages[torn.thread] = [beside, torn.draft]
    let gate = await torn.hold()
    torn.ask(command)

    let ours = torn.engine.keepAsAnother(torn.draft.id, theirs: [torn.drafts.id])

    if command == .thread || command == .message {
        let drafts = MailView(mailboxId: torn.engine.mailbox.id, labelId: torn.drafts.id)
        #expect(torn.actions.isLeaving(drafts, threadID: ours))
        #expect(!torn.actions.isLeaving(drafts, threadID: torn.thread))
    }
    gate.end()
    await torn.actions.finish()
    #expect(torn.isDone(command, ours) && torn.isTheirsUntouched)
    // The rest of the Thread goes with it, if it was for all of that.
    #expect(torn.isDone(.thread, beside.id) == (command == .thread))
    await torn.undo()
    #expect(!torn.isDone(command, ours) && torn.isTheirsUntouched)
    await torn.redo()
    #expect(torn.isDone(command, ours) && torn.isTheirsUntouched)
}

@MainActor
@Test(arguments: TornDraft.Command.allCases)
private func aCommandOnTheOtherMacsDraftIsForThatOne(command: TornDraft.Command) async throws {
    let torn = try TornDraft()
    let ours = torn.engine.keepAsAnother(torn.draft.id, theirs: [torn.drafts.id])
    let gate = await torn.hold()

    torn.ask(command)

    gate.end()
    await torn.actions.finish()
    #expect(torn.isDone(command, torn.draft.id) && !torn.isDone(command, ours))
    await torn.undo()
    #expect(torn.isTheirsUntouched && !torn.isDone(command, ours))
    await torn.redo()
    #expect(torn.isDone(command, torn.draft.id) && !torn.isDone(command, ours))
}

/// New mail comes to the Thread while a command on all of it waits.
@MainActor
@Test func aCommandThatWaitsIsForWhatComesToTheThreadMeanwhile() async throws {
    let torn = try TornDraft()
    let gate = await torn.hold()
    torn.ask(.thread)
    let new = aMessage(threadID: torn.thread, labels: [torn.engine.inboxLabel.id])
    torn.engine.threadMessages[torn.thread]?.append(new)

    let inbox = torn.engine.inbox
    #expect(torn.actions.isLeaving(inbox, threadID: torn.thread))
    gate.end()
    await torn.actions.finish()

    #expect(torn.isDone(.thread, new.id) && torn.isDone(.thread, torn.draft.id))
}

/// Too much has happened since for the engine to say which Message it is for.
@MainActor
@Test(arguments: TornDraft.Way.allCases)
private func anUndoOfWhatIsForgottenDoesNothingAndSaysNothing(way: TornDraft.Way) async throws {
    let torn = try TornDraft()
    await torn.act(way)
    let ours = torn.engine.keepAsAnother(torn.draft.id, theirs: [torn.drafts.id])
    torn.engine.forgetsKept = true
    let said = torn.mail.said.lines

    await torn.undo()
    #expect(torn.isDone(ours) && torn.isTheirsUntouched)
    await torn.redo()
    #expect(torn.isDone(ours) && torn.isTheirsUntouched)
    #expect(torn.mail.said.lines == said)
}

// MARK: - Deleting for good

extension Deletable {
    /// The places of these among the Messages the Thread had.
    func deleteForever(
        _ messages: [Message], then: @escaping @MainActor (Int) -> Void = { _ in }
    ) {
        mail.session.actions.deleteForever(
            messages, mailboxID: mail.engine.mailbox.id, writing: [], then: then)
    }

    func inTrash(_ messageID: Uuid? = nil) -> [Uuid] {
        mail.session.actions.inTrash(
            mailboxID: mail.engine.mailbox.id, threadID: mail.newest.threadId, messageID: messageID
        ).map(\.id)
    }
}

/// The star is on one that stays, and can still be undone.
@MainActor
@Test func deletingForGoodTakesNothingButTrashAndLeavesNoUndoOfItsOwn() async throws {
    let mail = try Deletable()
    let all = mail.messages
    let actions = mail.mail.session.actions
    actions.mark(
        .starred, set: true, mailboxID: mail.mail.engine.mailbox.id,
        threadID: all[0].threadId, undo: mail.mail.undo)
    await mail.move(.delete, messageID: all[1].id)
    #expect(mail.mail.undo.undoActionName == "Delete Message")
    #expect(mail.inTrash() == [all[1].id] && mail.inTrash(all[0].id) == [])

    var gone: [Int] = []
    mail.deleteForever(all) { gone.append($0) }
    // At once, before the engine has it.
    #expect(mail.inTrash() == [] && !mail.canMove(.takeOutOfTrash, messageID: all[1].id))
    await actions.finish()

    #expect(gone == [1] && mail.mail.engine.deletions == [[all[1].id]])
    #expect(mail.messages.map(\.id) == [all[0].id, all[2].id])
    #expect(mail.mail.said.lines.last == "Deleted forever")
    #expect(mail.mail.undo.undoActionName == "Star" && mail.mail.undo.canUndo)
    await mail.undo()
    #expect(mail.messages.allSatisfy { $0.flags.isEmpty })
    #expect(!mail.mail.undo.canUndo)
}

/// Undone, it would be redone to what has gone.
@MainActor
@Test func whatWasDoneToMailDeletedForGoodIsNeitherUndoneNorRedone() async throws {
    let mail = try Deletable()
    await mail.move(.delete)
    await mail.undo()
    await mail.move(.delete)
    mail.mail.session.actions.mark(
        .read, set: true, mailboxID: mail.mail.engine.mailbox.id,
        threadID: mail.mail.newest.threadId, part: .trash, undo: mail.mail.undo)
    await mail.mail.session.actions.finish()
    await mail.undo()
    #expect(mail.mail.undo.canRedo && mail.mail.undo.canUndo)

    mail.deleteForever(mail.messages)
    await mail.mail.session.actions.finish()

    #expect(!mail.mail.undo.canRedo && !mail.mail.undo.canUndo)
}

@MainActor
@Test func aDeleteForGoodThatCantBeKeptChangesNothing() async throws {
    let mail = try Deletable()
    await mail.move(.delete)
    let before = mail.messages
    var failures = 0
    mail.mail.session.actions.onFailure = { failures += 1 }
    mail.mail.engine.failNextFlag = true

    mail.deleteForever(before) { _ in Issue.record("nothing went") }
    await mail.mail.session.actions.finish()

    #expect(failures == 1 && mail.messages == before && mail.mail.undo.canUndo)
    #expect(mail.inTrash() == before.map(\.id))
}

/// While the person is asked, a sync takes one out of Trash and brings a draft's newer text.
@MainActor
@Test func onlyWhatIsAsThePersonSawItIsStillToBeDeleted() async throws {
    let mail = try Deletable()
    await mail.move(.delete)
    let seen = mail.messages
    let (engine, thread) = (mail.mail.engine, mail.mail.newest.threadId)
    let still = {
        mail.mail.session.actions.stillInTrash(seen, mailboxID: engine.mailbox.id).map(\.id)
    }
    #expect(still() == seen.map(\.id))

    engine.threadMessages[thread]![0].labels.removeAll { $0 == mail.trash.id }
    engine.threadMessages[thread]![1].raw = "theirs"
    engine.threadMessages[thread]![2].flags = [.starred]

    #expect(still() == [seen[2].id])
}

// MARK: - Replying

@MainActor
@Test func onlyMailThatIsNeitherADraftNorInTrashCanBeRepliedTo() async throws {
    let (session, engine, _) = try aSignedInSession()
    let (drafts, trash, junk) = (
        aLabel("Drafts", .drafts), aLabel("Trash", .trash), aLabel("Junk", .junk)
    )
    engine.moreLabels = [drafts, trash, junk]
    let thread = UUID()
    let inbox = engine.inboxLabel.id
    var sending = aMessage(threadID: thread, labels: [drafts.id])
    sending.isSending = true
    let messages = [
        aMessage(threadID: thread, labels: [inbox]),
        aMessage(threadID: thread, labels: [junk.id]),
        aMessage(threadID: thread, labels: [inbox, trash.id]),
        aMessage(threadID: thread, labels: [drafts.id]), sending,
    ]
    engine.threadMessages[thread] = messages
    let mailbox = engine.mailbox.id
    let actions = session.actions

    #expect(actions.answerable(messages, in: mailbox).map(\.id) == messages.prefix(2).map(\.id))
    #expect(actions.newestAnswerable(ofThread: thread, in: mailbox)?.id == messages[1].id)

    // At once, though the engine has yet to take it there.
    actions.move(
        .delete, mailboxID: mailbox, threadID: thread, messageID: messages[1].id, undo: nil)
    #expect(actions.newestAnswerable(ofThread: thread, in: mailbox)?.id == messages[0].id)
    await actions.finish()
}
