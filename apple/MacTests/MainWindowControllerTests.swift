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
    #expect(controller.listController.list.emptyText == "No mail in Junk")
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
