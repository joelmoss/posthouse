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

// MARK: - Changes given up

private func dropped(
    _ position: Int64 = 1, add: [Flag] = [.starred], remove: [Flag] = [], count: UInt32 = 1,
    subject: String? = "Lunch", reason: DropReason = .tooOld
) -> DroppedAction {
    DroppedAction(
        position: position, add: add, remove: remove, messageCount: count, subject: subject,
        reason: reason)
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
