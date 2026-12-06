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
        unread: false)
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
