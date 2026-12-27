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

/// With full keyboard access, in a window on screen.
@MainActor
@Test(.enabled(if: windowsMayShow))
func tabReachesEveryPaneAndItsButtons() async throws {
    try #require(NSApp.isFullKeyboardAccessEnabled, "bin/test-mac-vm turns it on")
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.window.orderFront(nil)
    window.select(0)
    window.controller.listController.openSelected()
    let view = try window.messageView(2)
    try await until { !view.moveButton.isHidden && view.moveButton.isEnabled }
    let sidebar = window.controller.sidebarController
    window.window.makeFirstResponder(sidebar.outlineView)

    var reached: [NSResponder?] = []
    repeat {
        window.window.selectNextKeyView(nil)
        reached.append(window.window.firstResponder)
    } while reached.last! !== sidebar.outlineView && reached.count < 30

    // In this order, and back to where it began.
    let expected: [NSResponder] = [
        sidebar.newLabelButton, window.table, window.pane.documentView, view.header,
        view.moveButton, sidebar.outlineView,
    ]
    let places = expected.map { one in reached.firstIndex { $0 === one } ?? -1 }
    #expect(places == places.sorted() && !places.contains(-1), "\(places)")
}

/// That `bin/test-mac-vm` did as it says, or its two runs would be the same.
@MainActor
@Test(.enabled(if: ProcessInfo.processInfo.environment["POSTHOUSE_FULL_KEYBOARD"] != nil))
func fullKeyboardAccessIsAsTheRunAskedFor() {
    let wanted = ProcessInfo.processInfo.environment["POSTHOUSE_FULL_KEYBOARD"] == "on"
    #expect(NSApplication.shared.isFullKeyboardAccessEnabled == wanted)
}

// MARK: - Marking mail

/// What a window that expects no change to fail does with the alert that says one did. A test that
/// fails one gives the window another.
@MainActor
private func unexpectedFailure(_: NSAlert, _: NSWindow, closed: @escaping () -> Void) {
    Issue.record("a change failed")
    closed()
}

/// A window whose list has two Threads of one unread Message each, the first selected.
@MainActor
private func aWindowWithMail() throws -> (
    MainWindowController, Session, FakeEngine, [Message], AsyncStream<EngineEvent>.Continuation
) {
    let (session, engine, events) = try aSignedInSession()
    let messages = [aMessage(), aMessage()]
    for message in messages { engine.threadMessages[message.threadId] = [message] }
    showRows(of: messages, in: engine)
    let controller = MainWindowController(session: session)
    controller.present = unexpectedFailure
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
        controller.present = unexpectedFailure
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
    for another in [false, true] {
        let window = try ArchivingWindow()
        defer { window.controller.close() }
        window.select(0)
        if another { window.controller.listController.openSelected() }
        window.select(1)

        window.table.keyDown(with: try key("e", code: 14))

        let shown = window.controller.readerController.reader.shown?.threadID
        #expect(shown == (another ? window.threads[0] : nil))
        #expect(window.list.selectedThreadID == window.threads[2])
        try await window.settle()
    }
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

// MARK: - Deleting

/// A window on an Inbox of three Threads. The first has three Messages, and the others one each.
@MainActor
private final class DeletingWindow {
    let controller: MainWindowController
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let trash = MailLabel(id: UUID(), version: 1, name: "Trash", role: .trash)
    let threads = (0..<3).map { _ in UUID() }
    let messages: [Message]
    var table: ThreadTableView { controller.listController.tableView }
    var list: ThreadList { controller.listController.list }
    var pane: ReaderViewController { controller.readerController }
    var window: NSWindow { controller.window! }
    let menuItem = NSMenuItem(
        title: "", action: #selector(MainWindowController.trashThread(_:)), keyEquivalent: "")
    let messageItem = NSMenuItem(
        title: "", action: #selector(MainWindowController.trashMessage(_:)), keyEquivalent: "")
    var trashView: MailView { MailView(mailboxId: engine.mailbox.id, labelId: trash.id) }

    init() throws {
        (session, engine, events) = try aSignedInSession()
        engine.moreLabels = [
            MailLabel(id: UUID(), version: 1, name: "Archive", role: .archive), trash,
        ]
        let inbox = engine.inboxLabel.id
        messages = [0, 0, 0, 1, 2].enumerated().map { [threads] n, thread in
            aMessage(
                threadID: threads[thread], receivedAt: .now - Double(10 - n) * 3600,
                labels: [inbox])
        }
        for thread in threads {
            engine.threadMessages[thread] = messages.filter { $0.threadId == thread }
        }
        controller = MainWindowController(session: session)
        controller.present = unexpectedFailure
        controller.ask = { alert, _, _ in Issue.record("asked: \(alert.messageText)") }
        window.setContentSize(NSSize(width: 1100, height: 600))
        workOutRows()
        controller.listController.list.reload()
        window.makeFirstResponder(table)
    }

    /// Gives each View the rows the store would work out.
    func workOutRows() {
        func rows(_ belongs: (Message) -> Bool) -> [Row] {
            threads.compactMap { thread in
                let messages = engine.threadMessages[thread]!.filter(belongs)
                guard let newest = messages.last else { return nil }
                return Row(
                    threadId: thread, sortedAt: newest.receivedAt, receivedAt: newest.receivedAt,
                    subject: "Hello", snippet: "", people: [], messageCount: Int64(messages.count),
                    unread: true, starred: false)
            }
        }
        engine.inboxRows = rows { !isInTrash($0) && $0.labels.contains(engine.inboxLabel.id) }
        engine.viewRows[trashView] = rows(isInTrash)
    }

    private func isInTrash(_ message: Message) -> Bool { message.labels.contains(trash.id) }

    var toolbarItem: NSToolbarItem {
        get throws {
            try #require(window.toolbar?.items.first { $0.itemIdentifier == .trash })
        }
    }

    func select(_ row: Int) {
        table.selectRowIndexes([row], byExtendingSelection: false)
    }

    /// Lets the changes be made, and the list and the reader hear of them.
    func settle() async throws {
        await session.actions.finish()
        workOutRows()
        var reloads = 0
        let onChange = controller.listController.onChange
        controller.listController.onChange = {
            onChange()
            reloads += 1
        }
        events.yield(.viewsChanged([engine.inbox, trashView]))
        try await until { reloads > 0 }
        controller.listController.onChange = onChange
        // The reader hears in a task of its own.
        try await until {
            guard let shown = self.pane.reader.shown else { return true }
            let reader = self.pane.reader
            let all = self.engine.threadMessages[shown.threadID]!
            let held = Set(all.map(\.id))
            return reader.messages.allSatisfy { held.contains($0.id) }
                && all.allSatisfy { message in
                    reader.messages.first { $0.id == message.id }.map { $0 == message }
                        ?? (reader.inTrash != self.isInTrash(message))
                }
        }
    }

    func messageView(_ index: Int) throws -> MessageView {
        try #require(pane.messageViews.first { $0.messageID == messages[index].id })
    }

    /// Where the Messages in Trash are among `messages`.
    var trashed: [Int] {
        messages.indices.filter { index in
            let thread = engine.threadMessages[messages[index].threadId]!
            return thread.contains { $0.id == messages[index].id && isInTrash($0) }
        }
    }
}

/// As typed on an American keyboard, a British one and a German one.
@MainActor
@Test func theDeleteKeyWorksHoweverAKeyboardTypesIt() throws {
    typealias Press = (String, NSEvent.ModifierFlags)
    let deletes: [Press] = [("#", [.shift]), ("3", [.option]), ("#", [])]
    let others: [Press] = [("3", []), ("#", [.command]), ("3", [.shift])]
    for pane in [ThreadTableView(), ReaderDocumentView()] as [any ChangesMail] {
        var deleted = 0
        pane.onDelete = { deleted += 1 }
        func press(_ ignoring: String, _ modifiers: NSEvent.ModifierFlags, types: String) throws {
            pane.keyDown(
                with: try #require(
                    NSEvent.keyEvent(
                        with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: 0,
                        windowNumber: 0, context: nil, characters: types,
                        charactersIgnoringModifiers: ignoring, isARepeat: false, keyCode: 20)))
        }
        for (ignoring, modifiers) in deletes { try press(ignoring, modifiers, types: "#") }
        #expect(deleted == 3)
        try press(others[0].0, others[0].1, types: "3")
        try press(others[1].0, others[1].1, types: "#")
        try press(others[2].0, others[2].1, types: "£")
        #expect(deleted == 3)
    }
}

@MainActor
@Test func aDeleteTakesTheWholeThreadAndMovesOnAndUndoPutsItBack() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    #expect(try window.toolbarItem.isEnabled && window.toolbarItem.label == "Delete")

    window.table.keyDown(with: try key("#", code: 42))
    // At once, so a second key acts on the next one.
    #expect(window.list.selectedThreadID == window.threads[1])
    #expect(window.pane.reader.shown?.threadID == window.threads[1])
    try await window.settle()
    #expect(window.trashed == [0, 1, 2])
    #expect(window.list.count == 2 && window.table.selectedRow == 0)

    #expect(window.controller.validateMenuItem(window.menuItem))
    #expect(window.menuItem.title == "Delete")
    window.controller.trashThread(window.menuItem)
    window.controller.trashThread(try window.toolbarItem)
    #expect(window.pane.reader.shown == nil)
    try await window.settle()
    #expect(window.trashed == [0, 1, 2, 3, 4])
    #expect(window.list.count == 0 && window.table.selectedRow == -1)
    #expect(!window.controller.validateMenuItem(window.menuItem))
    #expect(try !window.toolbarItem.isEnabled)

    let undo = try #require(window.window.undoManager)
    #expect(undo.undoMenuItemTitle == "Undo Delete")
    undo.undo()
    try await window.settle()
    #expect(window.trashed == [0, 1, 2, 3])
}

@MainActor
@Test func holdingADeleteKeyDeletesOnce() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(1)
    window.controller.listController.openSelected()
    window.window.makeFirstResponder(window.pane.documentView)
    let press = try key("#", code: 42)
    window.controller.currentEvent = { press }
    window.pane.documentView.keyDown(with: press)

    // The key, then the menu's two, each still held as the next Thread shows.
    let held = try key("#", code: 42, isARepeat: true)
    window.controller.currentEvent = { held }
    window.pane.documentView.keyDown(with: held)
    window.controller.trashThread(window.menuItem)
    window.controller.trashMessage(window.messageItem)

    #expect(window.pane.reader.shown?.threadID == window.threads[2])
    await window.session.actions.finish()
    #expect(window.trashed == [3])

    // With no one Message to delete, it says so once, and not on every repeat.
    var beeps = 0
    window.controller.beep = { beeps += 1 }
    window.window.makeFirstResponder(window.table)
    window.controller.trashMessage(window.messageItem)
    #expect(beeps == 0)
    window.controller.currentEvent = { nil }
    window.controller.trashMessage(window.messageItem)
    #expect(beeps == 1)
}

/// The reader showed it from the Inbox, which is no longer on show.
@MainActor
@Test func aThreadDeletedFromTheReaderLeavesItWhateverViewIsOnShow() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(1)
    window.controller.listController.openSelected()
    window.list.show(window.trashView)
    window.window.makeFirstResponder(window.pane.documentView)

    window.pane.documentView.keyDown(with: try key("#", code: 42))

    #expect(window.pane.reader.shown == nil)
    #expect(window.window.firstResponder === window.table)
    try await window.settle()
    #expect(window.trashed == [3])
    #expect(window.list.selectedThreadID == nil)
}

@MainActor
@Test func theTrashOffersToMoveItsMailOutAndNothingElse() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    for row in [2, 1] {
        window.select(row)
        window.controller.trashThread(nil)
    }
    try await window.settle()
    window.list.show(window.trashView)
    #expect(window.list.count == 2)
    window.select(0)
    window.controller.listController.openSelected()
    #expect(window.pane.reader.inTrash)

    let item = try window.toolbarItem
    #expect(item.isEnabled && item.label == "Move Out of Trash")
    #expect(window.controller.validateMenuItem(window.menuItem))
    #expect(window.menuItem.title == "Move Out of Trash")
    let archive = NSMenuItem(
        title: "", action: #selector(MainWindowController.archiveThread(_:)), keyEquivalent: "")
    #expect(!window.controller.validateMenuItem(archive))
    // The key never takes it out: it asks to delete it for good.
    var asked: [String] = []
    window.controller.ask = { alert, _, answered in
        asked.append(alert.messageText)
        answered(.cancel)
    }
    window.table.keyDown(with: try key("#", code: 42))
    #expect(asked == ["Delete this message forever?"])
    window.table.keyDown(with: try key("e", code: 14))
    await window.session.actions.finish()
    #expect(window.trashed == [3, 4] && window.list.selectedThreadID == window.threads[1])

    window.controller.trashThread(window.menuItem)
    #expect(window.list.selectedThreadID == window.threads[2])
    #expect(window.pane.reader.shown?.threadID == window.threads[2])
    window.controller.trashThread(item)
    #expect(window.pane.reader.shown == nil)
    try await window.settle()
    #expect(window.trashed == [])
    #expect(window.list.count == 0 && window.list.emptyText == "No Mail in Trash")
}

@MainActor
@Test func oneMessageIsDeletedFromItsButtonAndTheReaderKeepsTheKeyboard() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    // Only an open Message has a button, and it says what it does.
    #expect(try window.messageView(0).moveButton.isHidden)
    let newest = try window.messageView(2)
    #expect(!newest.moveButton.isHidden && newest.moveButton.isEnabled)
    #expect(newest.moveButton.accessibilityLabel() == "Delete Message")
    #expect(window.window.makeFirstResponder(newest.header))

    newest.moveButton.performClick(nil)
    #expect(!newest.moveButton.isEnabled)
    try await window.settle()

    #expect(window.trashed == [2])
    #expect(window.window.undoManager?.undoMenuItemTitle == "Undo Delete Message")
    // The rest stay, where they were.
    #expect(window.pane.messageViews.map(\.messageID) == window.messages.prefix(2).map(\.id))
    #expect(window.list.selectedThreadID == window.threads[0])
    #expect(window.window.firstResponder === window.pane.documentView)
    let line = window.pane.othersLine
    #expect(!line.isHidden && line.accessibilityLabel() == "1 message in Trash")

    // Tab reaches the line, and Return shows the Message, which can come back.
    window.pane.documentView.keyDown(with: try key("\t", code: 48))
    #expect(window.window.firstResponder === line)
    line.keyDown(with: try key("\r", code: 36))
    #expect(line.isAccessibilityExpanded() && window.window.firstResponder === line)
    let deleted = try window.messageView(2)
    #expect(deleted.header.accessibilityLabel()?.contains("In Trash") == true)
    #expect(deleted.moveButton.accessibilityLabel() == "Move Message Out of Trash")
    deleted.moveButton.performClick(nil)
    try await window.settle()
    #expect(window.trashed == [])
    // The line went, and it had the keyboard.
    #expect(line.isHidden && window.window.firstResponder === window.pane.documentView)
}

@MainActor
@Test func theMenusOneMessageIsTheOneWithTheKeyboard() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    let item = window.messageItem
    // The list has it, then the reader, but none of its three Messages.
    #expect(!window.controller.validateMenuItem(item))
    window.window.makeFirstResponder(window.pane.documentView)
    #expect(!window.controller.validateMenuItem(item))

    window.window.makeFirstResponder(try window.messageView(1).header)
    #expect(window.controller.validateMenuItem(item) && item.title == "Delete Message")
    window.controller.trashMessage(item)
    try await window.settle()
    #expect(window.trashed == [1])

    // A Thread of one Message goes whole, and the reader moves on.
    window.select(1)
    window.controller.listController.openSelected()
    window.window.makeFirstResponder(window.pane.documentView)
    #expect(window.controller.validateMenuItem(item))
    window.controller.trashMessage(item)
    #expect(window.pane.reader.shown?.threadID == window.threads[2])
    try await window.settle()
    #expect(window.trashed == [1, 3])
}

/// Each goes before the one before it has been made.
@MainActor
@Test func deletingEveryMessageOneByOneMovesOnWithTheLast() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    for index in 0..<2 { window.pane.reader.toggle(window.messages[index].id) }
    let buttons = try (0..<3).map { try window.messageView($0).moveButton }

    buttons[0].performClick(nil)
    buttons[1].performClick(nil)
    #expect(window.pane.reader.shown?.threadID == window.threads[0])
    buttons[2].performClick(nil)

    #expect(window.pane.reader.shown?.threadID == window.threads[1])
    #expect(window.list.selectedThreadID == window.threads[1])
    try await window.settle()
    #expect(window.trashed == [0, 1, 2])
}

/// The Message deleted is all the reader shows, and the reply is in the store before that is made.
@MainActor
@Test func deletingTheLastMessageShownLeavesAReplyNobodyHasSeen() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(1)
    window.controller.listController.openSelected()

    try window.messageView(3).moveButton.performClick(nil)
    #expect(window.pane.reader.shown?.threadID == window.threads[2])
    let reply = aMessage(threadID: window.threads[1], labels: [window.engine.inboxLabel.id])
    window.engine.threadMessages[window.threads[1]]!.append(reply)
    try await window.settle()

    #expect(window.trashed == [3])
    #expect(window.engine.threadMessages[window.threads[1]]!.last == reply)
    #expect(window.list.row(at: 1)?.threadId == window.threads[1])
}

/// The Thread has mail outside Trash still, so nothing moves on.
@MainActor
@Test func aMessageOnItsWayOutOfTrashStaysOutWhenTheOtherIsDeleted() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    window.pane.reader.toggle(window.messages[0].id)
    window.pane.reader.toggle(window.messages[1].id)
    for index in 0..<2 { try window.messageView(index).moveButton.performClick(nil) }
    try await window.settle()
    window.pane.reader.toggleOthers()
    #expect(window.trashed == [0, 1])

    try window.messageView(0).moveButton.performClick(nil)
    try window.messageView(2).moveButton.performClick(nil)

    #expect(window.pane.reader.shown?.threadID == window.threads[0])
    #expect(window.list.selectedThreadID == window.threads[0])
    try await window.settle()
    #expect(window.trashed == [1, 2])
}

/// As when another Device deletes more of the Thread meanwhile.
@MainActor
@Test func movingTheLastMessageOutOfTrashLeavesWhatHasJoinedItThere() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    let thread = window.threads[0]
    window.engine.threadMessages[thread]![0].labels.append(window.trash.id)
    window.workOutRows()
    window.list.show(window.trashView)
    window.select(0)
    window.controller.listController.openSelected()
    #expect(window.pane.reader.inTrash)

    try window.messageView(0).moveButton.performClick(nil)
    #expect(window.pane.reader.shown == nil)
    window.engine.threadMessages[thread]![1].labels.append(window.trash.id)
    try await window.settle()

    #expect(window.trashed == [1])
}

@MainActor
@Test func theReadersButtonsAreWorkedOutOnceAndNotForTheSelection() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    var worked = 0
    window.pane.movable = { [movable = window.pane.movable] in
        worked += 1
        return movable()
    }
    func reads(opening row: Int) -> Int {
        let before = window.engine.labelReads
        window.select(row)
        window.controller.listController.openSelected()
        return window.engine.labelReads - before
    }
    window.select(2)
    #expect(worked == 0)

    // One Thread has a Message, whose Labels the list's Junk command reads too, and one has three.
    let one = reads(opening: 1)
    #expect(worked == 1)
    #expect(reads(opening: 0) <= one)
    #expect(worked == 2)

    window.select(1)
    window.select(2)
    #expect(worked == 2)
}

@MainActor
@Test func theKeyboardGoesToTheReaderWhenTheButtonThatHadItGoesOff() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    let button = try window.messageView(2).moveButton
    #expect(window.window.makeFirstResponder(button))

    button.performClick(nil)

    #expect(window.window.firstResponder === window.pane.documentView)
    try await window.settle()
    #expect(window.window.firstResponder === window.pane.documentView)
}

/// As when it is deleted for good elsewhere.
@MainActor
@Test func theListTakesTheKeyboardFromAThreadThatVanishes() async throws {
    for inHeader in [true, false] {
        let window = try DeletingWindow()
        defer { window.controller.close() }
        window.select(0)
        window.controller.listController.openSelected()
        let holder = try inHeader ? window.messageView(1).header : window.pane.documentView
        #expect(window.window.makeFirstResponder(holder))

        window.engine.threadMessages[window.threads[0]] = []
        window.workOutRows()
        window.events.yield(.viewsChanged([window.engine.inbox]))
        try await until { window.pane.reader.messages.isEmpty }

        #expect(window.window.firstResponder === window.table)
    }
}

@MainActor
@Test func aThreadOpenedFromTheOtherSideOfTrashOpensAtItsTop() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    let (thread, trash) = (window.threads[0], window.trash.id)
    window.engine.threadMessages[thread] = (0..<60).map { n in
        aMessage(
            threadID: thread, receivedAt: .now - Double(60 - n) * 60,
            labels: n % 2 == 0 ? [trash] : [window.engine.inboxLabel.id])
    }
    let (reader, clip) = (window.pane.reader, window.pane.scrollView.contentView)
    let mailbox = window.engine.mailbox.id
    reader.open(mailboxID: mailbox, threadID: thread)
    window.window.layoutIfNeeded()
    let top = clip.bounds.minY
    func scrollDown() {
        clip.scroll(to: NSPoint(x: 0, y: 300))
        window.pane.scrollView.reflectScrolledClipView(clip)
    }
    scrollDown()

    reader.open(mailboxID: mailbox, threadID: thread, role: .trash)
    window.window.layoutIfNeeded()
    #expect(clip.bounds.minY == top)

    // All of it comes out of Trash while it is read, which isn't another opening.
    scrollDown()
    for index in 0..<60 { window.engine.threadMessages[thread]![index].labels = [] }
    window.events.yield(.viewsChanged([]))
    try await until { !reader.inTrash }
    window.window.layoutIfNeeded()
    #expect(clip.bounds.minY == 300)
}

@MainActor
@Test func nothingCanBeDeletedWithNoTrashOrWhileSigningOut() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(1)
    window.controller.listController.openSelected()
    window.window.makeFirstResponder(window.pane.documentView)
    let button = try window.messageView(3).moveButton
    let item = try window.toolbarItem
    func offered() -> [Bool] {
        [
            item.isEnabled, button.isEnabled,
            window.controller.validateMenuItem(window.menuItem),
            window.controller.validateMenuItem(window.messageItem),
        ]
    }
    #expect(offered() == [true, true, true, true])

    let labels = window.engine.moreLabels
    window.engine.moreLabels = []
    try await window.settle()
    #expect(offered() == [false, false, false, false])
    window.engine.moreLabels = labels
    try await window.settle()
    #expect(offered() == [true, true, true, true])

    let asking = ReadingTime()
    window.engine.onSignOut = { try? await asking.wait() }
    window.engine.signOutError = .Offline
    let signOut = Task { try await window.session.signOut(warnedOf: 0) }
    try await until { asking.begun == 1 && !item.isEnabled }
    #expect(offered() == [false, false, false, false])
    asking.end()
    _ = try? await signOut.value
    try await until { item.isEnabled }
    #expect(offered() == [true, true, true, true])
}

// MARK: - Deleting for good

/// What a person is asked, and what they answer.
@MainActor
private final class Question {
    var asked: [NSAlert] = []
    var agrees = true
    /// Runs while the question is up.
    var meanwhile: () -> Void = {}
    /// What it said went wrong.
    var told: [String] = []

    init(_ window: DeletingWindow) {
        window.controller.ask = { [unowned self] alert, _, answered in
            asked.append(alert)
            meanwhile()
            let button = agrees ? alert.buttons.last : alert.buttons.first
            answered(.init(rawValue: button?.tag ?? 0))
        }
        window.controller.present = { [unowned self] alert, _, closed in
            told.append(alert.messageText)
            closed()
        }
    }
}

extension DeletingWindow {
    /// With these of its Threads all in Trash, and the Trash on show.
    fileprivate convenience init(trashed: [Int]) async throws {
        try self.init()
        for thread in trashed {
            for index in engine.threadMessages[threads[thread]]!.indices {
                engine.threadMessages[threads[thread]]![index].labels.append(trash.id)
            }
        }
        try await settle()
        list.show(trashView)
        window.makeFirstResponder(table)
    }

    fileprivate func isOffered(_ action: Selector) -> Bool {
        controller.validateMenuItem(NSMenuItem(title: "", action: action, keyEquivalent: ""))
    }

    /// What the menu on the header of this one of `messages` offers.
    fileprivate func messageMenu(_ index: Int) throws -> NSMenu {
        let menu = try #require(try messageView(index).header.menu)
        menu.delegate?.menuNeedsUpdate?(menu)
        return menu
    }

    /// How many of `messages` are left in each Thread.
    fileprivate var left: [Int] { threads.map { engine.threadMessages[$0]!.count } }
}

private let forever = #selector(MainWindowController.deleteForever(_:))
private let messageForever = #selector(MainWindowController.deleteMessageForever(_:))

@MainActor
@Test func deletingForGoodIsOfferedOnlyInTrash() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    window.window.makeFirstResponder(try window.messageView(2).header)
    #expect(!window.isOffered(forever) && !window.isOffered(messageForever))
    #expect(try window.messageMenu(2).titles == ["Delete Message"])

    // One Message in Trash, shown among the others of its Thread.
    try window.messageView(2).moveButton.performClick(nil)
    try await window.settle()
    window.pane.reader.toggleOthers()
    let view = try window.messageView(2)
    window.window.makeFirstResponder(view.header)
    #expect(!window.isOffered(forever) && window.isOffered(messageForever))
    let menu = try window.messageMenu(2)
    #expect(menu.titles == ["Move Message Out of Trash", "Delete Message Forever…"])
    // A line sets it apart.
    #expect(menu.items[1].isSeparatorItem && menu.items[2].isEnabled)
    // Only the menus offer it, by name.
    #expect(view.junkButton.isHidden && view.editButton.isHidden)
    let question = Question(window)
    try menu.choose("Delete Message Forever…")
    try await window.settle()

    #expect(question.asked.map(\.messageText) == ["Delete this message forever?"])
    #expect(window.left == [2, 1, 1])
    // The rest of the Thread stays on show.
    #expect(window.pane.reader.shown?.threadID == window.threads[0])
    #expect(window.list.selectedThreadID == window.threads[0])
}

/// From the key in the list, the menu, and the key in the reader.
@MainActor
@Test func deletingForGoodAsksThenGoesOnToTheNextUntilTheTrashIsEmpty() async throws {
    let window = try await DeletingWindow(trashed: [0, 1, 2])
    defer { window.controller.close() }
    let question = Question(window)
    window.select(0)
    window.controller.listController.openSelected()
    #expect(window.isOffered(forever))

    question.agrees = false
    window.table.keyDown(with: try key("#", code: 42))
    await window.session.actions.finish()
    #expect(question.asked.count == 1 && window.left == [3, 1, 1])
    #expect(window.list.selectedThreadID == window.threads[0])

    question.agrees = true
    window.table.keyDown(with: try key("#", code: 42))
    #expect(question.asked.last?.messageText == "Delete 3 messages forever?")
    #expect(window.list.selectedThreadID == window.threads[1])
    #expect(window.pane.reader.shown?.threadID == window.threads[1])
    #expect(window.window.firstResponder === window.table)
    try await window.settle()
    #expect(window.left == [0, 1, 1] && window.list.count == 2)

    window.controller.deleteForever(nil)
    #expect(window.list.selectedThreadID == window.threads[2])
    try await window.settle()
    window.window.makeFirstResponder(window.pane.documentView)
    window.pane.documentView.keyDown(with: try key("#", code: 42))
    #expect(window.pane.reader.shown == nil && window.window.firstResponder === window.table)
    try await window.settle()

    #expect(window.left == [0, 0, 0] && question.told == [])
    #expect(window.list.count == 0 && window.list.emptyText == "No Mail in Trash")
    #expect(!window.isOffered(forever))
    #expect(window.window.undoManager?.canUndo != true)
    var beeps = 0
    window.controller.beep = { beeps += 1 }
    window.controller.deleteForever(nil)
    #expect(beeps == 1 && question.asked.count == 4)
}

@MainActor
@Test func aHeldKeyAsksNothing() async throws {
    let window = try await DeletingWindow(trashed: [0])
    defer { window.controller.close() }
    window.select(0)
    let held = try key("#", code: 42, isARepeat: true)
    window.controller.currentEvent = { held }
    // The window records a failure if it asks.
    window.table.keyDown(with: held)
    window.controller.deleteForever(nil)
    #expect(window.left == [3, 1, 1])
}

/// A sync moves some or all of them out while the person reads the question.
@MainActor
@Test(arguments: [1, 3])
func mailThatLeavesTrashWhileThePersonIsAskedStaysAndTheyAreTold(leaving: Int) async throws {
    let window = try await DeletingWindow(trashed: [0, 1])
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    let question = Question(window)
    question.meanwhile = {
        for index in 0..<leaving {
            window.engine.threadMessages[window.threads[0]]![index].labels.removeLast()
        }
    }

    window.controller.deleteForever(nil)
    await window.session.actions.finish()

    #expect(window.left == [leaving, 1, 1])
    #expect(
        question.told == [leaving == 3 ? "Nothing was deleted" : "Not every message was deleted"])
    #expect(window.engine.deletions.count == (leaving == 3 ? 0 : 1))
}

/// The engine finds it, since the change comes after the last look.
@MainActor
@Test func theEngineHasTheLastWordOnWhatIsDeletedForGood() async throws {
    let window = try await DeletingWindow(trashed: [1])
    defer { window.controller.close() }
    window.select(0)
    let question = Question(window)
    let (engine, thread) = (window.engine, window.threads[1])
    engine.onFlag = { engine.threadMessages[thread]![0].labels.removeLast() }

    window.controller.deleteForever(nil)
    await window.session.actions.finish()

    #expect(window.left == [3, 1, 1] && question.told == ["Nothing was deleted"])
}

/// Nothing the engine did says so, as nothing changed.
@MainActor
@Test func whatTheEngineLeftInTrashCanBeActedOnAgain() async throws {
    let window = try await DeletingWindow(trashed: [0])
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    let question = Question(window)
    let (engine, thread) = (window.engine, window.threads[0])
    window.window.makeFirstResponder(try window.messageView(1).header)
    let button = try window.messageView(1).moveButton
    engine.onFlag = { engine.threadMessages[thread]![1].labels.removeLast() }
    window.controller.deleteMessageForever(nil)
    #expect(!button.isEnabled && window.pane.reader.messages.count == 3)
    await window.session.actions.finish()

    #expect(window.left == [3, 1, 1] && question.told == ["Nothing was deleted"])
    #expect(button.isEnabled)
}

@MainActor
@Test func oneMessageIsDeletedForGoodFromTheMenuAndTheRestOfItsThreadStays() async throws {
    let window = try await DeletingWindow(trashed: [0, 1])
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    let question = Question(window)
    window.window.makeFirstResponder(try window.messageView(1).header)
    #expect(window.isOffered(messageForever))

    window.controller.deleteMessageForever(nil)
    try await window.settle()

    #expect(question.asked.map(\.messageText) == ["Delete this message forever?"])
    #expect(window.left == [2, 1, 1] && window.engine.deletions == [[window.messages[1].id]])
    #expect(window.pane.reader.shown?.threadID == window.threads[0])
    #expect(window.pane.reader.messages.map(\.id) == [0, 2].map { window.messages[$0].id })
    #expect(window.list.selectedThreadID == window.threads[0] && window.list.count == 2)
}

/// The Thread has mail in Trash and mail in the Inbox.
@MainActor
@Test(arguments: [true, false])
func theQuestionSaysThatTheRestOfTheThreadStays(byKey: Bool) async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.engine.threadMessages[window.threads[0]]![0].labels.append(window.trash.id)
    try await window.settle()
    window.list.show(window.trashView)
    window.window.makeFirstResponder(window.table)
    window.select(0)
    window.controller.listController.openSelected()
    let question = Question(window)

    if byKey {
        window.table.keyDown(with: try key("#", code: 42))
    } else {
        window.controller.deleteForever(nil)
    }
    try await window.settle()

    #expect(question.asked.count == 1)
    let says = question.asked[0].informativeText
    #expect(says.hasSuffix("The rest of the thread isn’t in Trash, and stays."))
    #expect(window.left == [2, 1, 1])
    #expect(window.engine.deletions == [[window.messages[0].id]])
}

@MainActor
@Test func nothingIsDeletedForGoodWithNoTrashOrWhileSigningOut() async throws {
    let window = try await DeletingWindow(trashed: [1])
    defer { window.controller.close() }
    window.select(0)
    window.controller.listController.openSelected()
    window.window.makeFirstResponder(window.pane.documentView)
    func offered() throws -> [Bool] {
        let menu = try window.messageMenu(3).items.last
        return [window.isOffered(forever), window.isOffered(messageForever), menu!.isEnabled]
    }
    #expect(try offered() == [true, true, true])
    var beeps = 0
    window.controller.beep = { beeps += 1 }

    let asking = ReadingTime()
    window.engine.onSignOut = { try? await asking.wait() }
    window.engine.signOutError = .Offline
    let signOut = Task { try await window.session.signOut(warnedOf: 0) }
    try await until { window.session.isSigningOut && asking.begun > 0 }
    try await until { !((try? offered())?.contains(true) ?? true) }
    // The window records a failure if it asks.
    window.controller.deleteForever(nil)
    window.controller.deleteMessageForever(nil)
    try window.messageMenu(3).choose("Delete Message Forever…")
    #expect(beeps == 3)
    asking.end()
    _ = try? await signOut.value
    try await until { (try? offered()) == [true, true, true] }

    window.engine.moreLabels = []
    window.events.yield(.viewsChanged([window.engine.inbox, window.trashView]))
    try await until {
        !window.isOffered(forever) && !window.isOffered(messageForever)
            && (try? window.messageMenu(3).titles.contains("Delete Message Forever…")) != true
    }
    window.controller.deleteForever(nil)
    window.controller.deleteMessageForever(nil)
    #expect(beeps == 5 && window.engine.deletions.isEmpty)
}

@MainActor
@Test(.enabled(if: windowsMayShow))
func aSecondQuestionIsRefusedWhileOneIsUp() async throws {
    let window = try await DeletingWindow(trashed: [0])
    window.select(0)
    window.controller.ask = { $0.ask(on: $1, answered: $2) }
    var beeps = 0
    window.controller.beep = { beeps += 1 }
    window.window.orderFront(nil)

    window.controller.deleteForever(nil)
    try await until { window.window.attachedSheet != nil }
    let first = window.window.attachedSheet
    #expect(!window.isOffered(forever) && !window.isOffered(messageForever))
    window.controller.deleteForever(nil)

    #expect(beeps == 1 && window.window.attachedSheet === first)
    #expect(window.window.sheets.count == 1)
    window.window.closeWithItsSheets()
}

/// It wasn't there when the person was asked how many should go.
@MainActor
@Test func mailThatReachesTrashWhileThePersonIsAskedStays() async throws {
    let window = try DeletingWindow()
    defer { window.controller.close() }
    window.engine.threadMessages[window.threads[0]]![0].labels.append(window.trash.id)
    try await window.settle()
    window.list.show(window.trashView)
    window.select(0)
    let question = Question(window)
    question.meanwhile = {
        window.engine.threadMessages[window.threads[0]]![1].labels.append(window.trash.id)
    }

    window.controller.deleteForever(nil)
    await window.session.actions.finish()

    #expect(window.left == [2, 1, 1] && question.told == [])
    #expect(window.engine.deletions == [[window.messages[0].id]])
}

@MainActor
@Test func aDraftWhoseTextChangesWhileThePersonIsAskedStaysAndTheyAreTold() async throws {
    let window = try await DeletingWindow(trashed: [1])
    defer { window.controller.close() }
    let drafts = aLabel("Drafts", .drafts)
    window.engine.moreLabels.append(drafts)
    window.engine.threadMessages[window.threads[1]]![0].labels.append(drafts.id)
    try await window.settle()
    window.select(0)
    let question = Question(window)
    question.meanwhile = {
        window.engine.threadMessages[window.threads[1]]![0].raw = "what another Mac wrote"
    }

    window.controller.deleteForever(nil)
    await window.session.actions.finish()

    #expect(window.left == [3, 1, 1] && question.told == ["Nothing was deleted"])
    #expect(window.engine.deletions.isEmpty)
}

@MainActor
@Test func theQuestionSaysWhatGoesAndThatItCantBeUndone() throws {
    let message = aMessage(subject: "Lunch")
    let one = DeleteForeverAlert.make([message], othersStay: false)
    #expect(one.informativeText.hasPrefix("“Lunch” goes from this Mac now"))
    #expect(one.informativeText.hasSuffix("You can’t undo this."))
    #expect(one.buttons.map(\.title) == ["Cancel", "Delete Forever"])
    #expect(one.buttons[0].keyEquivalent == "\r" && one.buttons[1].keyEquivalent.isEmpty)
    #expect(one.buttons[1].hasDestructiveAction)

    let unnamed = DeleteForeverAlert.make([aMessage(subject: "")], othersStay: false)
    #expect(unnamed.informativeText.hasPrefix("It goes"))
    let long = DeleteForeverAlert.make(
        [aMessage(subject: String(repeating: "x", count: 5000))], othersStay: false)
    #expect(long.informativeText.count < 300)
    let some = DeleteForeverAlert.make([message, message], othersStay: true)
    #expect(some.messageText == "Delete 2 messages forever?")
    #expect(some.informativeText.hasSuffix("isn’t in Trash, and stays."))
}

// MARK: - Junk

/// A window on an Inbox of three Threads. The first has two Messages in the Inbox and one sent, and
/// the others one in the Inbox each.
@MainActor
private final class JunkWindow {
    let controller: MainWindowController
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let sent = MailLabel(id: UUID(), version: 1, name: "Sent", role: .sent)
    let junk = MailLabel(id: UUID(), version: 1, name: "Junk", role: .junk)
    let trash = MailLabel(id: UUID(), version: 1, name: "Trash", role: .trash)
    let threads = (0..<3).map { _ in UUID() }
    let messages: [Message]
    var table: ThreadTableView { controller.listController.tableView }
    var list: ThreadList { controller.listController.list }
    var pane: ReaderViewController { controller.readerController }
    var window: NSWindow { controller.window! }
    var junkView: MailView { MailView(mailboxId: engine.mailbox.id, labelId: junk.id) }
    var sentView: MailView { MailView(mailboxId: engine.mailbox.id, labelId: sent.id) }
    let menuItem = NSMenuItem(
        title: "", action: #selector(MainWindowController.junkMessage(_:)), keyEquivalent: "")

    init() throws {
        (session, engine, events) = try aSignedInSession()
        let archive = MailLabel(id: UUID(), version: 1, name: "Archive", role: .archive)
        engine.moreLabels = [archive, sent, junk, trash]
        let (inbox, sentID) = (engine.inboxLabel.id, sent.id)
        messages = [0, 0, 0, 1, 2].enumerated().map { [threads] n, thread in
            aMessage(
                threadID: threads[thread], receivedAt: .now - Double(10 - n) * 3600,
                labels: [n == 1 ? sentID : inbox])
        }
        for thread in threads {
            engine.threadMessages[thread] = messages.filter { $0.threadId == thread }
        }
        controller = MainWindowController(session: session)
        controller.present = unexpectedFailure
        window.setContentSize(NSSize(width: 1100, height: 600))
        workOutRows()
        list.reload()
        window.makeFirstResponder(table)
    }

    /// Gives each View the rows the store would work out, the newest first.
    func workOutRows() {
        func rows(_ label: Uuid) -> [Row] {
            let found = engine.threadMessages.compactMap { thread, all -> Row? in
                let kept = all.filter { !$0.labels.contains(trash.id) || label == trash.id }
                guard let last = kept.last(where: { $0.labels.contains(label) }) else { return nil }
                return Row(
                    threadId: thread, sortedAt: last.receivedAt, receivedAt: last.receivedAt,
                    subject: "Hello", snippet: "", people: [], messageCount: Int64(kept.count),
                    unread: true, starred: false)
            }
            return found.sorted { $0.sortedAt > $1.sortedAt }
        }
        engine.inboxRows = rows(engine.inboxLabel.id)
        for label in [sent, junk, trash] {
            let view = MailView(mailboxId: engine.mailbox.id, labelId: label.id)
            engine.viewRows[view] = rows(label.id)
        }
    }

    /// Gives each Message its Labels, and shows the list this View with the first Thread selected.
    func show(_ view: MailView, labels: [[MailLabel]]) throws {
        for (message, labels) in zip(messages, labels) {
            let place = engine.threadMessages[message.threadId]!.firstIndex { $0.id == message.id }!
            engine.threadMessages[message.threadId]![place].labels = labels.map(\.id)
        }
        workOutRows()
        list.show(view)
        try select(messageAt: 0, opening: false)
    }

    /// Opens the first Thread in the reader from this View, whatever the list shows, with every
    /// Message open and the keyboard.
    func open(from view: MailView, _ role: LabelRole) {
        pane.reader.open(
            mailboxID: view.mailboxId, threadID: threads[0], view: view, role: role)
        for message in pane.reader.messages where !pane.reader.isOpen(message.id) {
            pane.reader.toggle(message.id)
        }
        window.makeFirstResponder(pane.documentView)
    }

    /// Where the Messages in Trash are among `messages`.
    var inTrash: [Int] {
        let all = engine.threadMessages.values.joined()
        return messages.indices.filter { index in
            all.first { $0.id == messages[index].id }!.labels.contains(trash.id)
        }
    }

    /// Moves a Message to a Thread, as the server does once it hears.
    func thread(_ index: Int, in thread: Uuid) {
        let id = messages[index].id
        var moved: Message?
        for (old, all) in engine.threadMessages {
            guard let place = all.firstIndex(where: { $0.id == id }) else { continue }
            moved = all[place]
            engine.threadMessages[old]!.remove(at: place)
        }
        let all = engine.threadMessages[thread, default: []] + [moved!]
        engine.threadMessages[thread] = all.sorted { $0.receivedAt < $1.receivedAt }
    }

    /// Lets the changes be made, and the list and the reader hear of them.
    func settle() async throws {
        await session.actions.finish()
        workOutRows()
        events.yield(.viewsChanged([engine.inbox, junkView, sentView]))
        try await until {
            let reader = self.pane.reader
            let shown = reader.shown.map { self.engine.threadMessages[$0.threadID] ?? [] }?
                .filter { $0.labels.contains(self.trash.id) == reader.inTrash }
            let count = (try? self.engine.rowCount(view: self.list.view!)) ?? 0
            return self.list.count == count && (shown ?? []) == reader.messages
        }
    }

    var toolbarItem: NSToolbarItem {
        get throws { try #require(window.toolbar?.items.first { $0.itemIdentifier == .junk }) }
    }

    /// The row of the Thread that holds this Message.
    func select(messageAt index: Int, opening: Bool = true) throws {
        let row = try #require(list.index(of: threadOf(index)))
        table.selectRowIndexes([row], byExtendingSelection: false)
        if opening { controller.listController.openSelected() }
    }

    func threadOf(_ index: Int) -> Uuid {
        engine.threadMessages.first { $0.value.contains { $0.id == messages[index].id } }!.key
    }

    func messageView(_ index: Int) throws -> MessageView {
        try #require(pane.messageViews.first { $0.messageID == messages[index].id })
    }

    /// Where the Messages in Junk are among `messages`.
    var inJunk: [Int] {
        let all = engine.threadMessages.values.joined()
        return messages.indices.filter { index in
            all.first { $0.id == messages[index].id }!.labels.contains(junk.id)
        }
    }
}

@MainActor
@Test func theJunkKeyMarksInTheListAndInTheReader() throws {
    for pane in [ThreadTableView(), ReaderDocumentView()] as [any ChangesMail] {
        var marked = 0
        pane.onJunk = { marked += 1 }

        pane.keyDown(with: try key("!", code: 18))
        #expect(marked == 1)
        pane.keyDown(with: try key("1", code: 18))
        #expect(marked == 1)
    }
}

@MainActor
@Test func aThreadOfOneMessageIsMarkedFromTheListAndMovesOnAndUndoPutsItBack() async throws {
    let window = try JunkWindow()
    defer { window.controller.close() }
    try window.select(messageAt: 4)
    let item = try window.toolbarItem
    #expect(item.isEnabled && item.label == "Mark as Junk")

    window.table.keyDown(with: try key("!", code: 18))
    // At once, so a second key acts on the next one.
    #expect(window.list.selectedThreadID == window.threads[1])
    #expect(window.pane.reader.shown?.threadID == window.threads[1])
    try await window.settle()
    #expect(window.inJunk == [4] && window.list.count == 2)

    #expect(window.controller.validateMenuItem(window.menuItem))
    #expect(window.menuItem.title == "Mark as Junk")
    window.controller.junkMessage(window.menuItem)
    #expect(window.list.selectedThreadID == window.threads[0])
    try await window.settle()
    #expect(window.inJunk == [3, 4])

    let undo = try #require(window.window.undoManager)
    #expect(undo.undoMenuItemTitle == "Undo Mark as Junk")
    undo.undo()
    try await window.settle()
    #expect(window.inJunk == [4] && window.list.count == 2)
    #expect(window.list.selectedThreadID == window.threads[0])
}

@MainActor
@Test func holdingTheJunkKeyMarksOneMessage() async throws {
    let window = try JunkWindow()
    defer { window.controller.close() }
    try window.select(messageAt: 4)
    window.table.keyDown(with: try key("!", code: 18))

    let held = try key("!", code: 18, isARepeat: true)
    window.controller.currentEvent = { held }
    window.table.keyDown(with: held)
    window.controller.junkMessage(window.menuItem)

    await window.session.actions.finish()
    #expect(window.inJunk == [4])

    // Once it has reached a Thread it can't mark, it says so once, and not on every repeat.
    var beeps = 0
    window.controller.beep = { beeps += 1 }
    try window.select(messageAt: 2)
    for _ in 0..<3 { window.table.keyDown(with: held) }
    #expect(beeps == 0)
    window.controller.currentEvent = { nil }
    window.table.keyDown(with: try key("!", code: 18))
    #expect(beeps == 1)
}

/// A Thread of several doesn't say which is meant, so the reader has to.
@MainActor
@Test func oneMessageOfSeveralIsMarkedInTheReaderAndTheRestStay() async throws {
    let window = try JunkWindow()
    defer { window.controller.close() }
    try window.select(messageAt: 2)
    let item = try window.toolbarItem
    #expect(!item.isEnabled && !window.controller.validateMenuItem(window.menuItem))
    window.window.makeFirstResponder(window.pane.documentView)
    #expect(!window.controller.validateMenuItem(window.menuItem))
    window.table.keyDown(with: try key("!", code: 18))
    await window.session.actions.finish()
    #expect(window.inJunk == [])

    // Only an open Message out of Trash has the button.
    #expect(try window.messageView(0).junkButton.isHidden)
    let newest = try window.messageView(2)
    #expect(!newest.junkButton.isHidden && newest.junkButton.isEnabled)
    #expect(newest.junkButton.accessibilityLabel() == "Mark as Junk")
    #expect(window.window.makeFirstResponder(newest.junkButton))
    #expect(window.controller.validateMenuItem(window.menuItem))
    newest.junkButton.performClick(nil)
    #expect(!newest.junkButton.isEnabled)
    #expect(window.window.firstResponder === window.pane.documentView)
    try await window.settle()

    // Offline, it is where it was, and says so. The rest is in the Inbox still.
    #expect(window.inJunk == [2])
    #expect(window.pane.messageViews.count == 3)
    #expect(newest.header.accessibilityLabel()?.contains("In Junk") == true)
    #expect(newest.junkButton.accessibilityLabel() == "Mark as Not Junk")
    #expect(window.list.selectedThreadID == window.threads[0])

    // Then the server hears.
    window.thread(2, in: UUID())
    try await window.settle()
    #expect(window.pane.messageViews.map(\.messageID) == window.messages.prefix(2).map(\.id))
    #expect(window.pane.reader.shown?.threadID == window.threads[0])
    #expect(window.list.selectedThreadID == window.threads[0])
    #expect(window.window.firstResponder === window.pane.documentView)

    // The menu's is the one with the keyboard, a sent one too.
    window.window.makeFirstResponder(try window.messageView(1).header)
    #expect(window.controller.validateMenuItem(window.menuItem))
    window.controller.junkMessage(window.menuItem)
    try await window.settle()
    #expect(window.inJunk == [1, 2])
}

@MainActor
@Test func theJunkViewOffersToTakeItsMailOutAndNothingElse() async throws {
    let window = try JunkWindow()
    defer { window.controller.close() }
    for index in [4, 3] {
        try window.select(messageAt: index)
        window.controller.junkMessage(nil)
        await window.session.actions.finish()
        window.thread(index, in: UUID())
    }
    try await window.settle()
    window.list.show(window.junkView)
    #expect(window.list.count == 2)
    try window.select(messageAt: 4)

    let item = try window.toolbarItem
    #expect(item.isEnabled && item.label == "Mark as Not Junk")
    #expect(window.controller.validateMenuItem(window.menuItem))
    #expect(window.menuItem.title == "Mark as Not Junk")
    // It is Junk already, and the key never takes it out.
    window.table.keyDown(with: try key("!", code: 18))
    window.table.keyDown(with: try key("e", code: 14))
    await window.session.actions.finish()
    #expect(window.inJunk == [3, 4] && window.list.selectedThreadID == window.threadOf(4))

    window.controller.junkMessage(window.menuItem)
    #expect(window.list.selectedThreadID == window.threadOf(3))
    #expect(window.pane.reader.shown?.threadID == window.threadOf(3))
    window.controller.junkMessage(item)
    #expect(window.pane.reader.shown == nil)
    try await window.settle()
    #expect(window.inJunk == [])
    #expect(window.list.count == 0 && window.list.emptyText == "No Mail in Junk")
    let labels = window.engine.threadMessages[window.threadOf(4)]!.last!.labels
    #expect(labels == [window.engine.inboxLabel.id])

    // Undone, it is back.
    window.window.undoManager?.undo()
    try await window.settle()
    #expect(window.inJunk == [3] && window.list.count == 1)
}

/// The Messages are marked offline, and read in the Junk View as the Device reconnects. One is all
/// of its Thread. The other's Thread has more, which stay in the Inbox. The list and the reader
/// hear of the change in either order.
@MainActor
@Test func theReaderAndTheSelectionFollowAMessageToItsNewThread() async throws {
    for (index, listFirst) in [(4, false), (2, false), (4, true), (2, true)] {
        let window = try JunkWindow()
        defer { window.controller.close() }
        try window.select(messageAt: index)
        try window.messageView(index).junkButton.performClick(nil)
        try await window.settle()
        window.list.show(window.junkView)
        window.window.makeFirstResponder(window.table)
        try window.select(messageAt: index)
        // Though its old Thread has others, it is the only one here.
        #expect(window.controller.validateMenuItem(window.menuItem))
        #expect(window.menuItem.title == "Mark as Not Junk")
        window.window.makeFirstResponder(window.pane.documentView)
        let old = window.threadOf(index)
        #expect(window.list.selectedThreadID == old && window.pane.reader.shown?.threadID == old)
        let view = try window.messageView(index)

        let own = UUID()
        window.thread(index, in: own)
        window.workOutRows()
        if listFirst {
            window.list.reload()
            #expect(window.pane.reader.shown?.threadID == own)
        } else {
            // It names no View, so only the reader reads again.
            window.events.yield(.viewsChanged([]))
            try await until { window.pane.reader.shown?.threadID == own }
            #expect(window.list.selectedThreadID == old)
        }
        try await window.settle()
        try await until { window.list.selectedThreadID == own }

        #expect(window.table.selectedRow == 0)
        #expect(window.pane.messageViews.map(\.messageID) == [window.messages[index].id])
        #expect(window.pane.messageViews.first === view, "its body isn't loaded again")
        #expect(window.window.firstResponder === window.pane.documentView)
        #expect(window.controller.validateMenuItem(window.menuItem))
        #expect(window.menuItem.title == "Mark as Not Junk")
    }
}

/// The Thread was opened from the Inbox, and is only selected in the Junk View.
@MainActor
@Test func aReaderOpenedFromAnotherViewStaysWhenTheSelectionFollows() async throws {
    for listFirst in [true, false] {
        let window = try JunkWindow()
        defer { window.controller.close() }
        try window.select(messageAt: 2)
        try window.messageView(2).junkButton.performClick(nil)
        try await window.settle()
        window.list.show(window.junkView)
        try window.select(messageAt: 2, opening: false)

        let own = UUID()
        window.thread(2, in: own)
        window.workOutRows()
        if listFirst {
            window.list.reload()
        } else {
            window.events.yield(.viewsChanged([]))
            try await until { window.pane.reader.messages.count == 2 }
        }
        try await window.settle()
        try await until { window.list.selectedThreadID == own }

        #expect(window.pane.reader.shown?.threadID == window.threads[0])
        let rest = window.messages.prefix(2).map(\.id)
        #expect(window.pane.messageViews.map(\.messageID) == rest)
    }
}

/// The Message was marked offline, so it is still in its old Thread, with one in the Inbox and one
/// in Sent.
@MainActor
@Test func aCommandInTheJunkViewLeavesTheRestOfTheThreadAlone() async throws {
    for inReader in [false, true] {
        let window = try JunkWindow()
        defer { window.controller.close() }
        try window.select(messageAt: 2)
        try window.messageView(2).junkButton.performClick(nil)
        try await window.settle()
        window.list.show(window.junkView)
        try window.select(messageAt: 2, opening: inReader)
        let pane: any ChangesMail = inReader ? window.pane.documentView : window.table
        window.window.makeFirstResponder(pane)
        func changed(_ which: (Message) -> Bool) -> [Int] {
            let all = window.engine.threadMessages[window.threads[0]]!
            return all.indices.filter { which(all[$0]) }
        }
        func inTrash() -> [Int] { changed { $0.labels.contains(window.trash.id) } }

        let archive = NSMenuItem(
            title: "", action: #selector(MainWindowController.archiveThread(_:)),
            keyEquivalent: "")
        #expect(!window.controller.validateMenuItem(archive))
        for (character, code) in [("e", 14), ("u", 32), ("s", 1)] as [(String, UInt16)] {
            pane.keyDown(with: try key(character, code: code))
        }
        try await window.settle()
        #expect(changed { $0.flags.contains(.read) } == [2])
        #expect(changed { $0.flags.contains(.starred) } == [2])
        #expect(changed { $0.labels.contains(window.engine.inboxLabel.id) } == [0])
        // What the menu offers is for that Message, though the row is for them all.
        let read = NSMenuItem(
            title: "", action: #selector(MainWindowController.markRead(_:)), keyEquivalent: "")
        #expect(window.controller.validateMenuItem(read) && read.title == "Mark as Unread")

        pane.keyDown(with: try key("#", code: 42))
        // A reader opened from the Inbox is for the rest of the Thread, which stays.
        #expect(window.pane.reader.shown?.threadID == (inReader ? nil : window.threads[0]))
        try await window.settle()
        #expect(inTrash() == [2] && window.list.selectedThreadID == nil)
        window.window.undoManager?.undo()
        try await window.settle()
        #expect(inTrash() == [])

        // Nor does one in the Inbox touch the Message in Junk, and it goes on to the next.
        window.list.show(window.engine.inbox)
        try window.select(messageAt: 0, opening: inReader)
        window.window.makeFirstResponder(pane)
        pane.keyDown(with: try key("#", code: 42))
        #expect(window.list.selectedThreadID != window.threads[0])
        try await window.settle()
        #expect(inTrash() == [0, 1])
    }
}

/// The server has moved the Message in Junk to a Thread of its own, and the list and the reader
/// haven't read that yet. What is left of the old Thread is genuine.
@MainActor
@Test func aCommandInTheJunkViewLeavesAThreadTheMessageHasJustLeftAlone() async throws {
    // The last two follow a delete that has nothing to take and is still on its way.
    let presses: [[(String, UInt16)]] = [
        [("#", 42)], [("e", 14)], [("u", 32)], [("s", 1)],
        [("#", 42), ("u", 32)], [("#", 42), ("s", 1)],
    ]
    for inReader in [false, true] {
        for keys in presses {
            let window = try JunkWindow()
            defer { window.controller.close() }
            try window.select(messageAt: 2)
            try window.messageView(2).junkButton.performClick(nil)
            try await window.settle()
            window.list.show(window.junkView)
            try window.select(messageAt: 2, opening: inReader)
            let pane: any ChangesMail = inReader ? window.pane.documentView : window.table
            window.window.makeFirstResponder(pane)

            window.thread(2, in: UUID())
            let genuine = window.engine.threadMessages[window.threads[0]]!
            #expect(window.list.selectedThreadID == window.threads[0] && genuine.count == 2)
            for (character, code) in keys {
                pane.keyDown(with: try key(character, code: code))
            }
            await window.session.actions.finish()

            let after = window.engine.threadMessages[window.threads[0]]!
            let pressed = keys.map(\.0).joined()
            #expect(after.map(\.labels) == genuine.map(\.labels), "\(pressed)")
            #expect(after.map(\.flags) == genuine.map(\.flags), "\(pressed)")
        }
    }
}

/// The first Thread is in Sent for a Message in Junk too, which deleting the rest leaves there.
@MainActor
@Test func aThreadThatOtherMailKeepsInTheViewStaysSelected() async throws {
    let window = try JunkWindow()
    defer { window.controller.close() }
    let (sent, junk) = (window.sent, window.junk)
    try window.show(window.sentView, labels: [[sent, junk], [sent], [sent], [sent]])
    window.controller.listController.openSelected()

    window.table.keyDown(with: try key("#", code: 42))

    #expect(window.list.selectedThreadID == window.threads[0])
    #expect(window.pane.reader.shown == nil)
    try await window.settle()
    #expect(window.inTrash == [1, 2])
    #expect(window.list.selectedThreadID == window.threads[0])
}

/// The list shows the Inbox, and the reader the same Thread from the Junk View.
@MainActor
@Test func deletingTheReadersPartLeavesTheListOnTheRest() async throws {
    let window = try JunkWindow()
    defer { window.controller.close() }
    let inbox = window.engine.inboxLabel
    try window.show(window.engine.inbox, labels: [[inbox], [inbox], [window.junk]])
    window.open(from: window.junkView, .junk)

    window.pane.documentView.keyDown(with: try key("#", code: 42))

    #expect(window.pane.reader.shown == nil)
    #expect(window.window.firstResponder === window.table)
    #expect(window.list.selectedThreadID == window.threads[0])
    try await window.settle()
    #expect(window.inTrash == [2] && window.list.selectedThreadID == window.threads[0])
}

/// Each way, the reader has the Thread from one View and the list from the other. The list goes on
/// only with the last Message of its part, and the reader stays on its own.
@MainActor
@Test func markingAMessageOutsideTheReadersPartGoesOnOnlyWithTheLast() async throws {
    for toJunk in [true, false] {
        let window = try JunkWindow()
        defer { window.controller.close() }
        let (inbox, junk) = (window.engine.inboxLabel, window.junk)
        let (moving, staying) = toJunk ? (inbox, junk) : (junk, inbox)
        let views = [window.engine.inbox, window.junkView]
        try window.show(
            views[toJunk ? 0 : 1], labels: [[moving], [moving], [staying], [moving], [inbox]])
        window.open(from: views[toJunk ? 1 : 0], toJunk ? .junk : .inbox)

        try window.messageView(0).junkButton.performClick(nil)
        #expect(window.list.selectedThreadID == window.threads[0])
        #expect(window.pane.reader.shown?.threadID == window.threads[0])
        try window.messageView(1).junkButton.performClick(nil)
        #expect(window.list.selectedThreadID == window.threads[1])
        #expect(window.pane.reader.shown?.threadID == window.threads[0])

        try await window.settle()
        #expect(window.inJunk == (toJunk ? [0, 1, 2] : [3]))
        #expect(window.list.selectedThreadID == window.threads[1])
        #expect(window.pane.reader.shown?.threadID == window.threads[0])
    }
}

@MainActor
@Test func aMessageThatRejoinsALongThreadStaysWhereItWasOnScreen() async throws {
    let window = try JunkWindow()
    defer { window.controller.close() }
    try window.select(messageAt: 4)
    window.window.layoutIfNeeded()
    let clip = window.pane.scrollView.contentView
    let view = try window.messageView(4)
    func top() -> CGFloat {
        view.convert(view.bounds, to: window.pane.documentView).minY - clip.bounds.minY
    }
    let before = top()

    let joined = UUID()
    window.engine.threadMessages[joined] = (0..<60).map { n in
        aMessage(threadID: joined, receivedAt: .now - Double(90 - n) * 86_400)
    }
    window.thread(4, in: joined)
    try await window.settle()
    window.window.layoutIfNeeded()

    #expect(window.pane.reader.shown?.threadID == joined)
    #expect(window.pane.messageViews.count == 61)
    #expect(clip.bounds.minY > 1000 && abs(top() - before) < 1)
}

@MainActor
@Test func nothingIsMarkedAsJunkWithNoJunkOrInTrashOrWhileSigningOut() async throws {
    let window = try JunkWindow()
    defer { window.controller.close() }
    try window.select(messageAt: 4)
    let (item, button) = (try window.toolbarItem, try window.messageView(4).junkButton)
    func offered() -> [Bool] {
        [
            item.isEnabled, button.isEnabled && !button.isHidden,
            window.controller.validateMenuItem(window.menuItem),
        ]
    }
    #expect(offered() == [true, true, true])
    let labels = window.engine.moreLabels
    window.engine.moreLabels = labels.filter { $0.role != .junk }
    window.events.yield(.viewsChanged([window.engine.inbox]))
    try await until { !item.isEnabled && button.isHidden }
    #expect(offered() == [false, false, false])
    window.engine.moreLabels = labels
    window.events.yield(.viewsChanged([window.engine.inbox]))
    try await until { item.isEnabled && !button.isHidden }

    let asking = ReadingTime()
    window.engine.onSignOut = { try? await asking.wait() }
    window.engine.signOutError = .Offline
    let signOut = Task { try await window.session.signOut(warnedOf: 0) }
    try await until { asking.begun == 1 && !item.isEnabled }
    #expect(offered() == [false, false, false])
    asking.end()
    _ = try? await signOut.value
    try await until { item.isEnabled }

    window.controller.trashThread(nil)
    try await window.settle()
    let trashView = MailView(mailboxId: window.engine.mailbox.id, labelId: window.trash.id)
    window.list.show(trashView)
    try window.select(messageAt: 4)
    #expect(!item.isEnabled && !window.controller.validateMenuItem(window.menuItem))
    #expect(try window.messageView(4).junkButton.isHidden)
    window.window.makeFirstResponder(window.pane.documentView)
    #expect(!window.controller.validateMenuItem(window.menuItem))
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
