import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// The window's wiring: the sidebar picks what the Thread list shows, and
// Tab moves between them. The window is never shown.

@MainActor
@Test func pickingALabelInTheSidebarShowsItsView() throws {
    let (session, engine, _) = try aSignedInSession()
    let junk = MailLabel(id: UUID(), version: 1, name: "Junk", role: .junk)
    engine.moreLabels = [junk]
    let junkView = MailView(mailboxId: engine.mailbox.id, labelId: junk.id)
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    let outline = controller.sidebarController.outlineView

    let row = try #require(
        (0..<outline.numberOfRows).first { row in
            (outline.view(atColumn: 0, row: row, makeIfNecessary: true) as? NSTableCellView)?
                .textField?.stringValue == "Junk"
        })
    outline.selectRowIndexes([row], byExtendingSelection: false)

    #expect(controller.listController.list.view == junkView)
}

@MainActor
@Test func aPickedViewOpensAtItsTop() throws {
    let (session, engine, _) = try aSignedInSession()
    let junk = MailLabel(id: UUID(), version: 1, name: "Junk", role: .junk)
    engine.moreLabels = [junk]
    let junkView = MailView(mailboxId: engine.mailbox.id, labelId: junk.id)
    engine.inboxRows = (0..<40).map { _ in aRow() }
    engine.viewRows[junkView] = (0..<40).map { _ in aRow() }
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    controller.window?.setContentSize(NSSize(width: 1100, height: 600))
    controller.window?.layoutIfNeeded()
    let list = controller.listController
    let clip = list.scrollView.contentView
    let top = clip.bounds.minY
    clip.scroll(to: NSPoint(x: 0, y: list.tableView.rect(ofRow: 20).minY))
    list.scrollView.reflectScrolledClipView(clip)

    list.list.show(junkView)

    #expect(clip.bounds.minY == top)
}

@MainActor
@Test func theSidebarKeepsTheShownViewSelected() throws {
    let (session, _, _) = try aSignedInSession()
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    let outline = controller.sidebarController.outlineView
    let selected = outline.selectedRow
    #expect(selected >= 0)

    // As a ⌘-click on the selected row does.
    outline.deselectAll(nil)

    #expect(outline.selectedRow == selected)
}

@MainActor
@Test func aCollapsedMailboxStaysCollapsedThroughASync() async throws {
    let (session, engine, events) = try aSignedInSession()
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    let outline = controller.sidebarController.outlineView
    outline.collapseItem(outline.item(atRow: 0))

    engine.moreLabels = [MailLabel(id: UUID(), version: 1, name: "Travel", role: nil)]
    events.yield(.status(.idle))
    for _ in 0..<100 where controller.sidebarController.reloads == 0 {
        try await Task.sleep(for: .milliseconds(10))
    }

    #expect(controller.sidebarController.reloads > 0)
    #expect(!outline.isItemExpanded(outline.item(atRow: 0)))
}

private func aRow() -> Row {
    Row(
        threadId: UUID(), sortedAt: .now, receivedAt: .now, subject: "Hello", snippet: "",
        people: [Person(name: "Ada Lovelace", address: "ada@example.org")], messageCount: 1,
        unread: false, starred: false)
}

@MainActor
@Test func tabMovesBetweenTheSidebarAndTheThreadList() throws {
    let (session, _, _) = try aSignedInSession()
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    let window = try #require(controller.window)
    let outline = controller.sidebarController.outlineView
    let table = controller.listController.tableView
    window.makeFirstResponder(outline)

    window.selectNextKeyView(nil)
    #expect(window.firstResponder === table)
    window.selectNextKeyView(nil)
    #expect(window.firstResponder === outline)
}

// MARK: - Marking mail

/// A window whose list has two Threads of one unread Message each, the first selected.
@MainActor
private func aWindowWithMail() throws -> (
    MainWindowController, Session, FakeEngine, [Message], AsyncStream<EngineEvent>.Continuation
) {
    let (session, engine, events) = try aSignedInSession()
    let messages = [aMessage(), aMessage()]
    for message in messages { engine.threadMessages[message.threadId] = [message] }
    showRows(of: messages, in: engine)
    session.actions.onFailure = { Issue.record("a change failed") }
    let controller = MainWindowController(session: session)
    controller.listController.tableView.selectRowIndexes([0], byExtendingSelection: false)
    controller.window?.makeFirstResponder(controller.listController.tableView)
    return (controller, session, engine, messages, events)
}

/// Gives each Message's Thread the row the store would work out.
@MainActor
private func showRows(of messages: [Message], in engine: FakeEngine) {
    engine.inboxRows = messages.map { message in
        let flags = engine.threadMessages[message.threadId]![0].flags
        return Row(
            threadId: message.threadId, sortedAt: .now, receivedAt: .now, subject: "Hello",
            snippet: "", people: [], messageCount: 1, unread: !flags.contains(.read),
            starred: flags.contains(.starred))
    }
}

@MainActor
@Test func keysMarkTheThreadInTheListAndInTheReader() async throws {
    let (controller, session, engine, messages, _) = try aWindowWithMail()
    defer { controller.close() }
    let table = controller.listController.tableView
    let reader = controller.readerController

    table.keyDown(with: try key("s", code: 1))
    table.keyDown(with: try key("u", code: 32))
    await session.actions.finish()
    // The reader has another Thread, and the keyboard.
    reader.reader.open(mailboxID: engine.mailbox.id, threadID: messages[1].threadId)
    controller.window?.makeFirstResponder(reader.documentView)
    reader.documentView.keyDown(with: try key("s", code: 1))
    await session.actions.finish()

    #expect(
        engine.flagChanges == [
            .init([messages[0].id], .starred, true), .init([messages[0].id], .read, true),
            .init([messages[1].id], .starred, true),
        ])
}

@MainActor
@Test func movingThroughTheListOpensAndMarksNothing() async throws {
    let (controller, session, engine, _, _) = try aWindowWithMail()
    defer { controller.close() }
    controller.readerController.windowIsVisible = { _ in true }
    let table = controller.listController.tableView

    for character in ["j", "k", "j"] {
        table.keyDown(with: try key(character, code: 0))
    }

    #expect(table.selectedRow == 1)
    #expect(controller.readerController.reader.shown == nil)
    #expect(controller.readerController.reader.onScreen.isEmpty)
    await session.actions.finish()
    #expect(engine.flagChanges.isEmpty)
}

@MainActor
@Test func theMenuAndToolbarOfferWhatTheThreadLacksAndDoIt() async throws {
    let (controller, session, engine, messages, events) = try aWindowWithMail()
    defer { controller.close() }
    let toolbar = try #require(controller.window?.toolbar)
    let item = try #require(toolbar.items.first { $0.itemIdentifier == .markStarred })
    let menuItem = NSMenuItem(
        title: "", action: #selector(MainWindowController.markRead(_:)), keyEquivalent: "")
    #expect(controller.validateMenuItem(menuItem))
    #expect(menuItem.title == "Mark as Read")
    #expect(item.label == "Star")

    controller.markRead(menuItem)
    controller.markStarred(item)
    await session.actions.finish()
    #expect(engine.threadMessages[messages[0].threadId]?[0].flags == [.read, .starred])
    showRows(of: messages, in: engine)
    events.yield(.viewsChanged([engine.inbox]))

    // The toolbar follows without the person doing anything.
    try await until { item.label == "Remove Star" }
    #expect(controller.validateMenuItem(menuItem))
    #expect(menuItem.title == "Mark as Unread")

    controller.window?.undoManager?.undo()
    await session.actions.finish()
    #expect(engine.flagChanges.last?.set == false)

    // With nothing selected or open, there is nothing to mark.
    controller.listController.tableView.deselectAll(nil)
    #expect(!controller.validateMenuItem(menuItem))
    #expect(!controller.validateToolbarItem(item))
}

@MainActor
@Test func changesThatFailTogetherShowOneAlert() async throws {
    let (controller, session, engine, _, _) = try aWindowWithMail()
    defer { controller.close() }
    var shown: [() -> Void] = []
    controller.present = { _, _, closed in shown.append(closed) }

    for _ in 0..<2 {
        engine.failNextFlag = true
        controller.markStarred(nil)
        await session.actions.finish()
    }
    #expect(shown.count == 1)

    shown[0]()
    engine.failNextFlag = true
    controller.markStarred(nil)
    await session.actions.finish()
    #expect(shown.count == 2)
}

@MainActor
@Test func nothingCanBeMarkedOrUndoneWhileSigningOut() async throws {
    let (controller, session, engine, _, _) = try aWindowWithMail()
    defer { controller.close() }
    let window = try #require(controller.window)
    let item = try #require(
        window.toolbar?.items.first { $0.itemIdentifier == .markStarred })
    let read = NSMenuItem(
        title: "", action: #selector(MainWindowController.markRead(_:)), keyEquivalent: "")
    let undo = NSMenuItem(title: "", action: Selector(("undo:")), keyEquivalent: "")
    controller.markStarred(nil)
    await session.actions.finish()
    #expect(window.validateMenuItem(undo))
    #expect(item.isEnabled)
    let asking = ReadingTime()
    engine.onSignOut = { try? await asking.wait() }
    engine.signOutError = .Offline

    let signOut = Task { try await session.signOut(warnedOf: 0) }
    try await until { asking.begun == 1 && !item.isEnabled }
    #expect(!controller.validateMenuItem(read))
    #expect(!window.validateMenuItem(undo))
    controller.listController.tableView.keyDown(with: try key("s", code: 1))
    await session.actions.finish()
    #expect(engine.flagChanges.count == 1)

    asking.end()
    _ = try? await signOut.value
    try await until { item.isEnabled }
    #expect(controller.validateMenuItem(read))
}

// MARK: - Archiving

/// A window on an Inbox of three Threads, with a Message in each, and an Archive.
@MainActor
private final class ArchivingWindow {
    let controller: MainWindowController
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let archive = MailLabel(id: UUID(), version: 1, name: "Archive", role: .archive)
    let messages: [Message]
    var table: ThreadTableView { controller.listController.tableView }
    var list: ThreadList { controller.listController.list }
    var threads: [Uuid] { messages.map(\.threadId) }
    let menuItem = NSMenuItem(
        title: "", action: #selector(MainWindowController.archiveThread(_:)), keyEquivalent: "")

    init() throws {
        (session, engine, events) = try aSignedInSession()
        engine.moreLabels = [archive]
        let inbox = engine.inboxLabel.id
        messages = (0..<3).map { _ in aMessage(labels: [inbox]) }
        for message in messages { engine.threadMessages[message.threadId] = [message] }
        showRows(of: messages, in: engine)
        controller = MainWindowController(session: session)
        controller.window?.makeFirstResponder(controller.listController.tableView)
    }

    var toolbarItem: NSToolbarItem {
        get throws {
            let items = controller.window?.toolbar?.items
            return try #require(items?.first { $0.itemIdentifier == .archive })
        }
    }

    func select(_ row: Int) {
        table.selectRowIndexes([row], byExtendingSelection: false)
    }

    /// Lets the changes be made, and the list hear of them.
    func settle() async throws {
        await session.actions.finish()
        let left = messages.filter { message in
            engine.threadMessages[message.threadId]![0].labels.contains(engine.inboxLabel.id)
        }
        showRows(of: left, in: engine)
        events.yield(.viewsChanged([engine.inbox]))
        try await until { self.list.count == left.count }
    }

    /// The Threads archived so far, in order.
    var archived: [Uuid] {
        engine.labelChanges.joined().flatMap(\.messageIds).map { id in
            messages.first { $0.id == id }!.threadId
        }
    }
}

@MainActor
@Test func archivingFromTheKeyboardMenuAndToolbarMovesToTheNextThread() async throws {
    let window = try ArchivingWindow()
    defer { window.controller.close() }
    window.select(1)
    #expect(try window.toolbarItem.isEnabled)
    #expect(window.controller.validateMenuItem(window.menuItem))

    window.table.keyDown(with: try key("e", code: 14))
    // At once, so a second key acts on the next one.
    #expect(window.list.selectedThreadID == window.threads[2])
    try await window.settle()
    #expect(window.table.selectedRow == 1)

    // From the last, to the one above.
    window.controller.archiveThread(window.menuItem)
    #expect(window.list.selectedThreadID == window.threads[0])
    try await window.settle()
    #expect(window.table.selectedRow == 0)

    // And from the only one, to none.
    window.controller.archiveThread(try window.toolbarItem)
    try await window.settle()
    #expect(window.table.selectedRow == -1)
    #expect(window.archived == [window.threads[1], window.threads[2], window.threads[0]])
    #expect(!window.controller.validateMenuItem(window.menuItem))
    #expect(try !window.toolbarItem.isEnabled)

    let undo = try #require(window.controller.window?.undoManager)
    #expect(undo.undoMenuItemTitle == "Undo Archive")
    undo.undo()
    try await window.settle()
    #expect(window.list.row(at: 0)?.threadId == window.threads[0])
}

/// The rows stay until the changes are made and the list reloads.
@MainActor
@Test func quickKeysArchiveEachThreadOnceUntilNoneIsLeft() async throws {
    // From the middle, down and then up over the one leaving. From the bottom, up.
    for (start, order) in [(1, [1, 2, 0]), (2, [2, 1, 0])] {
        let window = try ArchivingWindow()
        defer { window.controller.close() }
        window.select(start)

        for index in order {
            #expect(window.list.selectedThreadID == window.threads[index])
            window.table.keyDown(with: try key("e", code: 14))
        }
        // There is nothing left to act on.
        #expect(!window.controller.validateMenuItem(window.menuItem))
        try await window.settle()

        #expect(window.archived == order.map { window.threads[$0] })
        #expect(window.list.count == 0)
        #expect(window.list.selectedThreadID == nil)
    }
}

@MainActor
@Test func aThreadWhoseArchiveFailedIsNextAgain() async throws {
    let window = try ArchivingWindow()
    defer { window.controller.close() }
    window.controller.present = { _, _, _ in }
    window.select(2)
    window.engine.failNextFlag = true
    window.table.keyDown(with: try key("e", code: 14))
    #expect(window.list.selectedThreadID == window.threads[1])
    await window.session.actions.finish()

    window.table.keyDown(with: try key("e", code: 14))
    #expect(window.list.selectedThreadID == window.threads[2])
    try await window.settle()

    #expect(window.archived == [window.threads[1]])
    #expect(window.list.selectedThreadID == window.threads[2])
}

/// Held down, a key would empty the Inbox, whether it is `e` or the menu's.
@MainActor
@Test func holdingAnArchiveKeyArchivesOneThread() async throws {
    let window = try ArchivingWindow()
    defer { window.controller.close() }
    window.select(0)
    let presses = [
        try key("e", code: 14), try key("e", code: 14, isARepeat: true),
        try key("a", code: 0, isARepeat: true),
    ]

    for press in presses {
        window.controller.currentEvent = { press }
        window.controller.archiveThread(window.menuItem)
    }
    try await window.settle()

    #expect(window.archived == [window.threads[0]])
    #expect(window.list.selectedThreadID == window.threads[1])
}

@MainActor
@Test func archivingTheThreadInTheReaderOpensTheNextAndKeepsTheKeyboard() async throws {
    // From the middle to the one below, from the last to the one above, then to none.
    for fromReader in [true, false] {
        let window = try ArchivingWindow()
        defer { window.controller.close() }
        window.select(1)
        window.controller.listController.openSelected()
        let pane = window.controller.readerController
        let keyboard: NSView = fromReader ? pane.documentView : window.table
        window.controller.window?.makeFirstResponder(keyboard)

        for next in [2, 0] {
            keyboard.keyDown(with: try key("e", code: 14))
            #expect(window.list.selectedThreadID == window.threads[next])
            #expect(pane.reader.shown?.threadID == window.threads[next])
            #expect(window.controller.window?.firstResponder === keyboard)
        }
        keyboard.keyDown(with: try key("e", code: 14))
        #expect(pane.reader.shown == nil)
        #expect(pane.scrollView.isHidden)
        // An empty reader can't have it.
        #expect(window.controller.window?.firstResponder === window.table)
        try await window.settle()

        #expect(window.archived == [1, 2, 0].map { window.threads[$0] })
        #expect(window.list.selectedThreadID == nil)
        #expect(window.list.emptyText == "No Mail in Inbox")
    }
}

/// The keyboard may be in a header, which goes with its Thread.
@MainActor
@Test func theReaderKeepsTheKeyboardThoughWhatHadItHasGone() async throws {
    let window = try ArchivingWindow()
    defer { window.controller.close() }
    let older = aMessage(threadID: window.threads[0], labels: [window.engine.inboxLabel.id])
    window.engine.threadMessages[window.threads[0]]?.insert(older, at: 0)
    window.select(0)
    window.controller.listController.openSelected()
    let pane = window.controller.readerController
    let header = try #require(pane.messageViews.first?.header)
    #expect(window.controller.window?.makeFirstResponder(header) == true)

    window.controller.archiveThread(window.menuItem)

    #expect(pane.reader.shown?.threadID == window.threads[1])
    #expect(window.controller.window?.firstResponder === pane.documentView)
}

/// The selection had moved on from it.
@MainActor
@Test func archivingFromTheReaderMovesTheSelectionFromThatThread() async throws {
    let window = try ArchivingWindow()
    defer { window.controller.close() }
    window.select(2)
    window.controller.listController.openSelected()
    window.select(0)
    let pane = window.controller.readerController
    window.controller.window?.makeFirstResponder(pane.documentView)

    pane.documentView.keyDown(with: try key("e", code: 14))

    #expect(window.list.selectedThreadID == window.threads[1])
    #expect(pane.reader.shown?.threadID == window.threads[1])
    try await window.settle()
    #expect(window.archived == [window.threads[2]])
}

@MainActor
@Test func archivingAThreadTheReaderDoesntShowOpensNothing() async throws {
    let window = try ArchivingWindow()
    defer { window.controller.close() }
    let pane = window.controller.readerController
    window.select(0)
    window.table.keyDown(with: try key("e", code: 14))
    #expect(pane.reader.shown == nil)
    try await window.settle()

    window.controller.listController.openSelected()
    window.select(1)
    window.table.keyDown(with: try key("e", code: 14))

    #expect(pane.reader.shown?.threadID == window.threads[1])
    #expect(window.list.selectedThreadID == window.threads[1])
    try await window.settle()
}

@MainActor
@Test func theArchiveHasAnEmptyStateAndOffersNoArchiving() async throws {
    let window = try ArchivingWindow()
    defer { window.controller.close() }
    let outline = window.controller.sidebarController.outlineView
    let archive = MailView(mailboxId: window.engine.mailbox.id, labelId: window.archive.id)

    // Below the Mailbox and its Inbox.
    outline.selectRowIndexes([2], byExtendingSelection: false)
    #expect(window.list.view == archive)
    #expect(window.list.emptyText == "No Mail in Archive")

    window.engine.threadMessages[window.threads[0]]?[0].labels = [window.archive.id]
    window.engine.viewRows[archive] = window.engine.inboxRows.dropLast()
    window.events.yield(.viewsChanged([archive]))
    try await until { window.list.count == 2 }
    window.select(0)
    window.controller.listController.openSelected()
    #expect(try !window.toolbarItem.isEnabled)

    // A reply is in the Inbox too. Archiving it leaves the Thread here, selected and open.
    window.engine.threadMessages[window.threads[0]]?[0].labels.append(window.engine.inboxLabel.id)
    #expect(window.controller.validateMenuItem(window.menuItem))
    window.controller.archiveThread(nil)
    await window.session.actions.finish()
    #expect(window.archived == [window.threads[0]])
    #expect(window.list.selectedThreadID == window.threads[0])
    #expect(window.controller.readerController.reader.shown?.threadID == window.threads[0])
}

// MARK: - Signing out

@MainActor
@Test func signingOutWithChangesWaitingWarnsAndReturnCancels() {
    let warning = SignOutAlert.make(unsent: 2)
    #expect(warning.messageText == "2 changes you made haven’t reached the server")
    #expect(warning.buttons.map(\.title) == ["Cancel", "Sign Out Anyway"])
    warning.layout()
    #expect(warning.buttons.map(\.keyEquivalent) == ["\r", ""])
    let answers = warning.buttons.map { NSApplication.ModalResponse(rawValue: $0.tag) }
    #expect(answers.map(SignOutAlert.agreed) == [false, true])
    #expect(
        SignOutAlert.make(unsent: 1).messageText == "A change you made hasn’t reached the server")

    let unknown = SignOutAlert.make(unsent: nil)
    #expect(unknown.messageText == "Changes you made may not have reached the server")
    #expect(unknown.informativeText.rangeOfCharacter(from: .decimalDigits) == nil)
    #expect(unknown.buttons.map(\.title) == ["Cancel", "Sign Out Anyway"])
    #expect(unknown.buttons.map(\.keyEquivalent) == ["\r", ""])

    let plain = SignOutAlert.make(unsent: 0)
    #expect(plain.buttons.map(\.title) == ["Sign Out", "Cancel"])
    let plainAnswers = plain.buttons.map { NSApplication.ModalResponse(rawValue: $0.tag) }
    #expect(plainAnswers.map(SignOutAlert.agreed) == [true, false])
}
