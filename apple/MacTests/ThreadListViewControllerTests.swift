import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// The list's scroll position through reloads, in a window that is never
// shown.

@MainActor
@Test func theRowsInViewHoldStillWhenAReplyLiftsTheTopOne() throws {
    let (session, engine, _) = try aSignedInSession()
    let rows = (0..<40).map { _ in aRow() }
    engine.inboxRows = rows
    let (controller, window) = shown(ThreadListViewController(session: session))
    defer { window.close() }
    scroll(controller, toRow: 20)
    let before = offsetInView(of: 25, in: controller)

    // A reply lifts row 20, the top one in view, under new mail: the rest
    // of the rows in view each move down one.
    engine.inboxRows = [aRow(), rows[20]] + rows[0..<20] + rows[21...]
    controller.list.reload()

    // Row 25's Thread is now row 26, and still where it was on screen.
    #expect(controller.list.row(at: 26)?.threadId == rows[25].threadId)
    #expect(offsetInView(of: 26, in: controller) == before)
}

@MainActor
@Test func newMailShowsAtTheTopWhenScrolledToTheTop() throws {
    let (session, engine, _) = try aSignedInSession()
    engine.inboxRows = (0..<40).map { _ in aRow() }
    let (controller, window) = shown(ThreadListViewController(session: session))
    defer { window.close() }
    let top = controller.scrollView.contentView.bounds.minY

    let new = aRow()
    engine.inboxRows.insert(new, at: 0)
    controller.list.reload()

    #expect(controller.scrollView.contentView.bounds.minY == top)
    #expect(controller.list.row(at: 0)?.threadId == new.threadId)
}

/// Puts the controller in a window that is laid out but never shown.
@MainActor
private func shown(_ controller: ThreadListViewController) -> (
    ThreadListViewController, NSWindow
) {
    _ = NSApplication.shared
    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 400, height: 600), styleMask: [.titled],
        backing: .buffered, defer: false)
    window.isReleasedWhenClosed = false
    window.contentViewController = controller
    // Taking the controller sizes the window to its view, which has no size
    // yet, and a window that is never shown is never laid out by itself.
    window.setContentSize(NSSize(width: 400, height: 600))
    controller.view.layoutSubtreeIfNeeded()
    return (controller, window)
}

@MainActor
private func scroll(_ controller: ThreadListViewController, toRow row: Int) {
    let clip = controller.scrollView.contentView
    clip.scroll(to: NSPoint(x: 0, y: controller.tableView.rect(ofRow: row).minY))
    controller.scrollView.reflectScrolledClipView(clip)
}

/// How far down the visible area the row's top is.
@MainActor
private func offsetInView(of row: Int, in controller: ThreadListViewController) -> CGFloat {
    controller.tableView.rect(ofRow: row).minY - controller.scrollView.contentView.bounds.minY
}

private func aRow() -> Row {
    Row(
        threadId: UUID(), sortedAt: .now, receivedAt: .now, subject: "Hello", snippet: "",
        people: [Person(name: "Ada Lovelace", address: "ada@example.org")], messageCount: 1,
        unread: false)
}
