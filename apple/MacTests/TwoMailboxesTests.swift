import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// A User with a Mailbox in each of two Workspaces. Both have the message that `ours` and `theirs`
// are copies of.

/// The main window's parts, with nothing shown. The first Mailbox is on show, as at a launch.
@MainActor
private final class TwoMailboxes {
    let office: Office
    let second = SecondMailbox()
    let archive = aLabel("Archive", .archive)
    let work = aLabel("Work")
    let ours, theirs: Message
    let main: MainWindowController

    var engine: FakeEngine { office.engine }
    var list: ThreadList { main.listController.list }
    var table: ThreadTableView { main.listController.tableView }
    var reader: Reader { main.readerController.reader }
    var outline: NSOutlineView { main.sidebarController.outlineView }
    var secondInbox: MailView { second.view(of: second.inbox) }

    /// With only the first Mailbox if the second is to come later.
    init(hasSecond: Bool = true) async throws {
        office = try Office()
        let engine = office.engine
        engine.moreLabels += [archive, work]
        ours = aMessage(labels: [engine.inboxLabel.id], flags: [.read])
        theirs = aMessage(labels: [second.inbox.id], flags: [.read])
        engine.threadMessages[ours.threadId] = [ours]
        engine.moreThreads[[second.mailbox.id, theirs.threadId]] = [theirs]
        engine.inboxRows = [aRow(ours)]
        engine.viewRows[second.view(of: second.inbox)] = [aRow(theirs)]
        main = try #require(office.windows.main)
        main.present = { alert, _, _ in Issue.record("said: \(alert.messageText)") }
        if hasSecond { second.join(engine, more: [aLabel("Work")]) }
        office.events.yield(.viewsChanged([engine.inbox]))
        try await until { self.list.count == 1 && self.headings.count == (hasSecond ? 2 : 1) }
    }

    /// What each row of the sidebar says.
    var titles: [String] {
        (0..<outline.numberOfRows).map { row in
            title(of: outline.view(atColumn: 0, row: row, makeIfNecessary: true)) ?? ""
        }
    }
    var headings: [String] { titles.filter { $0.contains("@") } }

    /// Picks this row in the sidebar, counting from the second Mailbox's heading.
    func pickInSecond(_ title: String) throws {
        let start = try #require(titles.firstIndex(of: "hello@posthouse.example"))
        let row = try #require(titles[start...].firstIndex(of: title))
        outline.selectRowIndexes([row], byExtendingSelection: false)
    }

    /// The Labels on each copy.
    var labels: [[Uuid]?] {
        [
            engine.threadMessages[ours.threadId]?[0].labels,
            engine.moreThreads[[second.mailbox.id, theirs.threadId]]?[0].labels,
        ]
    }
}

/// What a row of the sidebar says.
@MainActor
func title(of cell: NSView?) -> String? {
    if let heading = cell as? HeadingCell { return heading.label.stringValue }
    return (cell as? NSTableCellView)?.textField?.stringValue
}

private func aRow(_ message: Message) -> Row {
    Row(
        threadId: message.threadId, sortedAt: .now, receivedAt: .now, subject: message.subject,
        snippet: "", people: message.from, messageCount: 1, unread: false, starred: false)
}

@MainActor
@Test func theArrowsGoFromOneMailboxsLabelsToTheNexts() async throws {
    let two = try await TwoMailboxes()
    defer { two.main.close() }
    #expect(two.headings == ["joel@example.com", "hello@posthouse.example"])
    let last = try #require(two.titles.firstIndex(of: "Work"))
    two.outline.selectRowIndexes([last], byExtendingSelection: false)
    #expect(two.list.view == MailView(mailboxId: two.engine.mailbox.id, labelId: two.work.id))

    // Over the heading.
    two.outline.keyDown(with: try key("\u{F701}", code: 125))
    #expect(two.list.view == two.secondInbox)
    #expect(two.list.primaryAddress == "hello@posthouse.example")
    #expect(!two.list.isGettingMail)

    two.outline.keyDown(with: try key("\u{F700}", code: 126))
    #expect(two.outline.selectedRow == last)
}

@MainActor
@Test func aNewMessageIsFromTheMailboxOnShowAndStaysSo() async throws {
    let two = try await TwoMailboxes()
    defer { two.main.close() }
    let composers = two.office.composers
    func from() -> [String] { composers.windows.map(\.composer.from.stringValue) }

    try two.pickInSecond("Inbox")
    two.main.newMessage(nil)
    #expect(from() == ["hello@posthouse.example"])

    // Looking at the other changes nothing for the one being written.
    two.list.show(two.engine.inbox)
    let first = try #require(composers.windows.first)
    typeIn("ada@example.org", into: first.composer.to.textView)
    typeIn("Hello", into: first.composer.subject.textView)
    #expect(await first.send()?.value == true)
    #expect(first.keeper.mailboxID == two.second.mailbox.id)
    let kept = try two.engine.draftState(mailboxId: two.second.mailbox.id, id: first.keeper.id)
    #expect(kept?.place == .waiting)
    #expect(two.engine.drafts.isEmpty, "none in the other")

    two.main.newMessage(nil)
    #expect(from() == ["joel@example.com"])
    // Begun from a draft's window, it is from the same as that.
    try two.pickInSecond("Drafts")
    composers.windows[0].newMessage(nil)
    #expect(from() == ["joel@example.com", "joel@example.com"])
}

/// The menu still begins a message with the main window closed, and nobody has seen the first
/// Mailbox since.
@MainActor
@Test func withTheMainWindowClosedANewMessageIsFromTheMailboxLastOnShow() async throws {
    let two = try await TwoMailboxes()
    try two.pickInSecond("Archive")
    two.main.close()

    #expect(two.office.windows.canCompose)
    two.office.windows.newMessage()

    let window = try #require(two.office.composers.windows.first)
    #expect(window.composer.from.stringValue == "hello@posthouse.example")
}

@MainActor
@Test func aKeyChangesMailOnlyInTheMailboxOnShowAndUndoFindsItsWayBack() async throws {
    let two = try await TwoMailboxes()
    defer { two.main.close() }
    let inboxes = [[two.engine.inboxLabel.id], [two.second.inbox.id]]
    two.table.selectRowIndexes([0], byExtendingSelection: false)
    two.main.listController.openSelected()
    #expect(two.reader.shown?.mailboxID == two.engine.mailbox.id)

    // The reader would say nothing of which Mailbox its Thread is in.
    try two.pickInSecond("Inbox")
    #expect(two.reader.shown == nil)
    var beeps = 0
    two.main.beep = { beeps += 1 }
    two.table.keyDown(with: try key("e", code: 14))
    await two.office.session.actions.finish()
    #expect(two.labels == inboxes)
    #expect(beeps == 1, "there is nothing to archive")

    two.table.selectRowIndexes([0], byExtendingSelection: false)
    two.table.keyDown(with: try key("e", code: 14))
    await two.office.session.actions.finish()
    #expect(two.labels == [inboxes[0], [two.second.archive.id]])

    two.list.show(two.engine.inbox)
    try #require(two.main.window?.undoManager).undo()
    await two.office.session.actions.finish()
    #expect(two.labels == inboxes)
    #expect(two.list.view == two.engine.inbox)
}

@MainActor
@Test func theLabelsToChooseFromAreTheMailboxsOwn() async throws {
    let two = try await TwoMailboxes()
    defer { two.main.close() }
    var pickers: [LabelPicker] = []
    two.main.showPicker = { pickers.append($0) }
    try two.pickInSecond("Inbox")
    two.table.selectRowIndexes([0], byExtendingSelection: false)

    let menu = NSMenu()
    two.main.fillLabels(menu)
    #expect(menu.items.map(\.title) == ["Work"])
    let choice = try #require(menu.items.first)
    _ = choice.target?.perform(choice.action, with: choice)
    await two.office.session.actions.finish()

    let theirWork = try #require(two.engine.moreMailboxes[0].1.last)
    #expect(two.labels[1] == [two.second.inbox.id, theirWork.id])
    #expect(two.labels[0] == [two.engine.inboxLabel.id])
}

/// Each can have a Label of the same name, and the sidebar's button says nothing of whose it makes.
@MainActor
@Test func theQuestionForANewLabelsNameSaysWhichMailboxItIsFor() async throws {
    let two = try await TwoMailboxes()
    defer { two.main.close() }
    var asked: [String] = []
    two.main.ask = { alert, _, answered in
        asked.append(alert.messageText)
        answered(.alertSecondButtonReturn)
    }

    try two.pickInSecond("Inbox")
    two.main.newLabel(nil)
    // From the menu of the other's heading.
    two.main.sidebarController.onNewLabel(two.engine.mailbox.id, nil)

    #expect(asked == ["New Label in hello@posthouse.example", "New Label in joel@example.com"])
}

@MainActor
@Test func aSecondMailboxComesAndGoesWhileTheAppRuns() async throws {
    let two = try await TwoMailboxes(hasSecond: false)
    defer { two.main.close() }
    two.table.selectRowIndexes([0], byExtendingSelection: false)

    two.second.join(two.engine)
    two.office.events.yield(.status(.idle))
    try await until { two.headings.count == 2 }
    #expect(two.list.selectedThreadID == two.ours.threadId, "what is being read stays")

    try two.pickInSecond("Inbox")
    two.table.selectRowIndexes([0], byExtendingSelection: false)
    two.main.listController.openSelected()
    two.main.newMessage(nil)
    let draft = try #require(two.office.composers.windows.first)
    typeIn("Hello", into: draft.composer.textView)
    #expect(two.reader.shown?.threadID == two.theirs.threadId)

    two.engine.moreMailboxes = []
    two.engine.moreThreads = [:]
    two.office.events.yield(.viewsChanged([two.secondInbox]))
    try await until { two.headings == ["joel@example.com"] && two.list.view == two.engine.inbox }
    #expect(two.reader.shown == nil)
    #expect(two.titles[two.outline.selectedRow] == "Inbox")
    #expect(two.office.composers.windows.count == 1)
    #expect(draft.composer.textView.string == "Hello", "nothing typed is lost")
}

/// Two addresses that are alike but for their middle can be told apart, at any size of text.
@MainActor
@Test(arguments: [11, 20])
func aHeadingTakesASecondLineWhereOneIsTooNarrow(size: CGFloat) throws {
    _ = NSApplication.shared
    let (session, engine, _) = try aSignedInSession()
    let second = SecondMailbox("accounts.payable@southern-office.example")
    second.join(engine)
    let sidebar = SidebarViewController(
        session: session, list: ThreadList(session: session),
        headingFont: .systemFont(ofSize: size, weight: .bold))
    let outline = sidebar.outlineView
    /// How tall the second heading's row is, once all of its text is in it.
    func height(width: CGFloat) throws -> CGFloat {
        sidebar.view.frame = NSRect(x: 0, y: 0, width: width, height: 600)
        sidebar.view.layoutSubtreeIfNeeded()
        let headings = (0..<outline.numberOfRows).filter {
            outline.view(atColumn: 0, row: $0, makeIfNecessary: true) is HeadingCell
        }
        #expect(headings.count == 2)
        let cell = outline.view(atColumn: 0, row: headings[1], makeIfNecessary: true)
        let heading = try #require(cell as? HeadingCell)
        heading.layoutSubtreeIfNeeded()
        #expect(heading.bounds.contains(heading.label.frame))
        return outline.rect(ofRow: headings[1]).height
    }

    let wide = try height(width: 700)
    if size == 11 { #expect(wide == 19, "as tall as AppKit's own") }
    #expect(try height(width: 180) > wide + size)
    #expect(try height(width: 700) == wide)
}

/// AppKit draws a heading's `textField` too faint to read easily. VoiceOver needs none: it reads
/// the text in the cell.
@MainActor
@Test func aHeadingIsAsDarkAsTheLabelsAndIsReadAsText() async throws {
    let two = try await TwoMailboxes()
    defer { two.main.close() }
    let cell = two.outline.view(atColumn: 0, row: 0, makeIfNecessary: true)
    let heading = try #require(cell as? HeadingCell)

    #expect(heading.textField == nil)
    #expect(heading.label.textColor == .labelColor)
    let read = try #require(heading.accessibilityChildren()?.first as? any NSAccessibilityProtocol)
    #expect(heading.accessibilityChildren()?.count == 1)
    #expect(read.isAccessibilityElement())
    #expect(read.accessibilityRole() == .staticText)
    #expect(read.accessibilityValue() as? String == "joel@example.com")
}

/// The sidebar at its narrowest, with an address that fits on a line and one that doesn't, beside
/// the list in the smallest window as it says what was given up in each Mailbox.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func twoMailboxesLookRight(appearance: NSAppearance.Name) async throws {
    _ = NSApplication.shared
    let (session, engine, events) = try aSignedInSession()
    engine.moreLabels = [
        aLabel("Archive", .archive), aLabel("Sent", .sent), aLabel("Drafts", .drafts),
        aLabel("Junk", .junk), aLabel("Trash", .trash), aLabel("Receipts"),
    ]
    let second = SecondMailbox("somebody.else@a-long-domain.example")
    second.join(engine, more: [aLabel("Receipts")])
    func dropped(_ position: Int64, _ mailboxID: Uuid, unsent: Bool) -> DroppedAction {
        DroppedAction(
            position: position, add: [.starred], remove: [], addLabels: [], removeLabels: [],
            labelChange: nil, messageCount: 1, subject: "Lunch on Thursday?", savesDraft: false,
            reason: .tooOld, unsent: unsent ? Unsent(why: .noRecipients, draft: nil) : nil,
            mailboxId: mailboxID)
    }
    engine.dropped = [
        dropped(1, engine.mailbox.id, unsent: false), dropped(2, second.mailbox.id, unsent: true),
    ]
    // Another's list, so no row is selected: a selection isn't drawn right offscreen.
    let elsewhere = ThreadList(session: try aSignedInSession().0)
    let sidebar = SidebarViewController(session: session, list: elsewhere)
    let list = ThreadListViewController(session: session)
    let both = NSView(frame: NSRect(x: 0, y: 0, width: 470, height: 480))
    both.addSubview(backdrop(sidebar.view, NSSize(width: 180, height: 480), appearance))
    // A source list's background is translucent, and its shade depends on the Mac.
    sidebar.outlineView.backgroundColor = .clear
    let right = backdrop(list.view, NSSize(width: 280, height: 480), appearance)
    right.frame.origin.x = 190
    both.addSubview(right)
    events.yield(.actionsDropped)
    try await until {
        both.layoutSubtreeIfNeeded()
        return session.droppedActions.count == 2 && list.scrollView.frame.height < 400
    }

    expectLooksRight(both, in: appearance, testName: "twoMailboxesLookRight")
}
