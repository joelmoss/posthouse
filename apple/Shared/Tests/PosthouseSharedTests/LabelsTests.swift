import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

// MARK: - The sidebar's rows

/// Each row on a line, indented by what it is nested under. One that no Label has is in brackets.
private func outline(_ nodes: [LabelNode], _ indent: String = "") -> [String] {
    nodes.flatMap { node in
        [indent + (node.label == nil ? "[\(node.name)]" : node.name)]
            + outline(node.children, indent + "  ")
    }
}

@Test func aSlashNestsALabelUnderAnother() {
    let rows = LabelNode.tree(of: [
        aLabel("work/clients/Acme"), aLabel("Work stuff"), aLabel("Travel/2026/Rome"),
        aLabel("Trash", .trash), aLabel("Work"), aLabel("Émile"), aLabel("Work/Admin"),
        aLabel("Inbox", .inbox), aLabel("inbox/Later"), aLabel("Travel/2026/10"),
        aLabel("Travel/2026/9"),
    ])

    #expect(
        outline(rows) == [
            "Inbox", "  Later", "Trash", "Émile", "[Travel]", "  [2026]", "    9", "    10",
            "    Rome", "Work", "  Admin", "  [clients]", "    Acme", "Work stuff",
        ])
    // The place of one that no Label has, for another to be made under it.
    #expect(rows[3].children[0].path == "Travel/2026")
    #expect(rows[4].children[1].children[0].path == "work/clients/Acme")
}

/// The server stores no such name, and refuses the second of two alike once it hears of it.
@Test func aNameThatIsOnlySlashesOrTakenTwiceStillHasARow() {
    let labels = [aLabel("//"), aLabel("Work"), aLabel("WORK"), aLabel("Work/A")]
    let rows = LabelNode.tree(of: labels)

    #expect(outline(rows).sorted() == ["  A", "//", "WORK", "Work"])
    #expect(Set(rows.compactMap(\.label?.id)) == Set(labels.dropLast().map(\.id)))
}

/// The server has `İ` alike with `i`, and Swift hasn't.
@Test func labelsNestByTheNamesTheServerCallsAlike() {
    let rows = LabelNode.tree(of: [aLabel("İzmir"), aLabel("izmir/Old")])

    #expect(outline(rows) == ["İzmir", "  Old"])
}

// MARK: - Choosing by typing

@Test func typingFindsLabelsByAnyPartOfTheirNames() {
    let names = ["Admin", "Café", "Homework", "Travel/Work trips", "Work", "Work/Admin"]
    let choices = names.map { LabelChoice(label: aLabel($0), carried: .none) }
    func matching(_ typed: String) -> [String] { choices.matching(typed).map(\.label.name) }

    #expect(matching("  ") == names)
    #expect(matching("work") == ["Work", "Travel/Work trips", "Work/Admin", "Homework"])
    #expect(matching("CAFE") == ["Café"])
    #expect(matching("ad wo") == ["Work/Admin"])
    #expect(matching("work/a") == ["Work/Admin"])
    #expect(matching("nothing").isEmpty)
    let accents = ["Resume", "Résumé", "Résumé/Old"].map {
        LabelChoice(label: aLabel($0), carried: .none)
    }
    #expect(accents.matching("RÉSUMÉ").map(\.label.name) == ["Résumé", "Resume", "Résumé/Old"])
}

@Test func aRefusalSaysWhy() {
    #expect(
        LabelRefusal.taken(name: "Work").explanation == "There’s already a label called “Work”.")
    #expect(LabelRefusal.empty.explanation == nil)
    #expect(LabelRefusal.gone.explanation == "This label has been deleted.")
    #expect(LabelRefusal.tooLong.explanation?.contains("255") == true)
    #expect(LabelRefusal.tooManyNested.explanation?.contains("nested") == true)
}

// MARK: - Putting Labels on mail

/// A Thread with a Message in the Inbox and Work, one sent, one in Trash and one in Junk.
@MainActor
private struct Labelled {
    let session: Session
    let engine: FakeEngine
    let thread = UUID()
    let work = aLabel("Work")
    let home = aLabel("home")
    let trash = aLabel("Trash", .trash)
    let junk = aLabel("Junk", .junk)
    let undo = UndoManager()
    let said = Said()

    final class Said { var lines: [String] = [] }

    init() throws {
        (session, engine, _) = try aSignedInSession()
        let sent = aLabel("Sent", .sent)
        engine.moreLabels = [work, sent, trash, junk, home]
        let labels = [
            [engine.inboxLabel.id, work.id], [sent.id], [work.id, trash.id], [junk.id],
        ]
        engine.threadMessages[thread] = labels.map { aMessage(threadID: thread, labels: $0) }
        session.actions.announce = { [said] line, _ in said.lines.append(line) }
    }

    var labels: [Set<Uuid>] { engine.threadMessages[thread]!.map { Set($0.labels) } }

    func choices(_ part: ThreadPart = .rest) -> [LabelChoice]? {
        session.actions.labelChoices(
            mailboxID: engine.mailbox.id, threadID: thread, part: part)
    }

    func ask(_ move: MailMove, part: ThreadPart = .rest) {
        session.actions.move(
            move, mailboxID: engine.mailbox.id, threadID: thread, part: part, undo: undo)
    }

    func can(_ move: MailMove, part: ThreadPart = .rest) -> Bool {
        session.actions.canMove(
            move, mailboxID: engine.mailbox.id, threadID: thread, part: part)
    }
}

@MainActor
@Test func aLabelGoesOnTheRestOfAThreadAndNotOnMailInTrashOrJunk() async throws {
    let mail = try Labelled()
    let before = mail.labels
    #expect(mail.choices()?.map(\.label) == [mail.home, mail.work])
    #expect(mail.choices()?.map(\.carried) == [LabelChoice.Carried.none, .some])
    let move = try #require(mail.choices()?[1].move)
    #expect(move == .label(mail.work.id, name: "Work", on: true))

    mail.ask(move)
    // At once, before the store has it.
    #expect(mail.choices()?[1].carried == .all)
    await mail.session.actions.finish()

    var after = before
    after[1].insert(mail.work.id)
    #expect(mail.labels == after)
    #expect(mail.undo.undoActionName == "Add Label “Work”")

    let off = try #require(mail.choices()?[1].move)
    #expect(off == .label(mail.work.id, name: "Work", on: false))
    mail.ask(off)
    await mail.session.actions.finish()
    after[0].remove(mail.work.id)
    after[1].remove(mail.work.id)
    #expect(mail.labels == after)

    // Each Message gets back only what it had.
    mail.undo.undo()
    mail.undo.undo()
    await mail.session.actions.finish()
    #expect(mail.labels == before)
    mail.undo.redo()
    await mail.session.actions.finish()
    #expect(
        mail.said.lines == [
            "Added label Work", "Removed label Work", "Added label Work", "Removed label Work",
            "Added label Work",
        ])
}

@MainActor
@Test func mailInTrashOrJunkTakesNoLabels() async throws {
    let mail = try Labelled()
    let before = mail.labels
    for part in [ThreadPart.trash, .junk] {
        #expect(mail.choices(part) == nil)
        for on in [true, false] {
            let move = MailMove.label(mail.work.id, name: "Work", on: on)
            #expect(!mail.can(move, part: part))
            mail.ask(move, part: part)
        }
    }
    await mail.session.actions.finish()
    #expect(mail.labels == before)
    #expect(!mail.undo.canUndo)

    // Nor has a Thread with nothing else.
    mail.engine.threadMessages[mail.thread] = [aMessage(labels: [mail.junk.id])]
    #expect(mail.choices() == nil)
}

@MainActor
@Test func aThreadLeavesALabelsViewAsItsLabelComesOffAndIsInTheInboxIfItHadNoOther() async throws {
    let mail = try Labelled()
    mail.engine.threadMessages[mail.thread] = [
        aMessage(threadID: mail.thread, labels: [mail.work.id])
    ]
    let actions = mail.session.actions
    func isLeaving(_ label: MailLabel) -> Bool {
        actions.isLeaving(
            MailView(mailboxId: mail.engine.mailbox.id, labelId: label.id), threadID: mail.thread)
    }

    mail.ask(.label(mail.work.id, name: "Work", on: false))
    // Before the store has it, and after.
    for _ in 0..<2 {
        #expect(isLeaving(mail.work))
        #expect(!isLeaving(mail.engine.inboxLabel))
        await actions.finish()
    }
    #expect(mail.labels == [[mail.engine.inboxLabel.id]])

    mail.undo.undo()
    await actions.finish()
    #expect(mail.labels == [[mail.work.id]])
}

/// The first time, it left the Message with nothing, so it went to the Inbox. Another Device has put
/// a Label on it since.
@MainActor
@Test(arguments: [false, true])
func redoingWhatTakesALabelOffLeavesTheInboxToTheRule(fromTrash: Bool) async throws {
    let mail = try Labelled()
    let label = fromTrash ? mail.trash : mail.work
    func put(_ labels: [Uuid]) { mail.engine.threadMessages[mail.thread]![0].labels = labels }
    mail.engine.threadMessages[mail.thread] = [aMessage(threadID: mail.thread, labels: [label.id])]
    let move = fromTrash ? .takeOutOfTrash : MailMove.label(label.id, name: "Work", on: false)
    mail.ask(move, part: fromTrash ? .trash : .rest)
    await mail.session.actions.finish()
    #expect(mail.labels == [[mail.engine.inboxLabel.id]])
    mail.undo.undo()
    await mail.session.actions.finish()
    put([label.id, mail.home.id])

    mail.undo.redo()
    await mail.session.actions.finish()

    #expect(mail.labels == [[mail.home.id]])
}

// MARK: - Making, renaming and deleting

@MainActor
@Test func aLabelJustMadeIsPutOnMailAfterIt() async throws {
    let mail = try Labelled()
    let actions = mail.session.actions

    actions.makeLabel(named: "Trips", in: mail.engine.mailbox.id) { label in
        mail.ask(.label(label.id, name: label.name, on: true))
    }
    await actions.finish()

    let made = try #require(mail.engine.moreLabels.last)
    #expect(made.name == "Trips")
    #expect(mail.labels.map { $0.contains(made.id) } == [true, true, false, false])
    actions.renameLabel(made.id, in: mail.engine.mailbox.id, to: "Travel")
    actions.deleteLabel(mail.home.id, in: mail.engine.mailbox.id)
    await actions.finish()
    #expect(mail.engine.labelEdits == ["make Trips", "rename to Travel", "delete home"])
    #expect(
        mail.said.lines == ["Label made", "Added label Trips", "Label renamed", "Label deleted"])
    // Only what was done to mail is undone.
    #expect(mail.undo.undoActionName == "Add Label “Trips”")
}

@MainActor
@Test func aLabelRefusedAfterAllIsSaidAndStopsNothingElse() async throws {
    let mail = try Labelled()
    let actions = mail.session.actions
    var (refused, failures): ([LabelRefusal], Int) = ([], 0)
    actions.onLabelRefused = { refused.append($0) }
    actions.onFailure = { failures += 1 }
    mail.engine.refuseNextLabel = .taken(name: "Trips")

    actions.makeLabel(named: "trips", in: mail.engine.mailbox.id) { _ in
        Issue.record("there is no Label to use")
    }
    actions.makeLabel(named: "Travel", in: mail.engine.mailbox.id)
    await actions.finish()
    mail.engine.failNextFlag = true
    actions.makeLabel(named: "More", in: mail.engine.mailbox.id)
    await actions.finish()

    #expect(refused == [.taken(name: "Trips")])
    #expect(mail.engine.labelEdits == ["make Travel"])
    #expect(failures == 1)
    #expect(mail.said.lines == ["Label made"])
}
