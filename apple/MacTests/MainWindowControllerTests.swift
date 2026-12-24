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
