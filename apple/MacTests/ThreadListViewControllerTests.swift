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

@MainActor
@Test func theListGoesToTheTopWhenTheTopOneLeavesNearIt() throws {
    let (session, engine, _) = try aSignedInSession()
    let rows = (0..<40).map { _ in aRow() }
    engine.inboxRows = rows
    let (controller, window) = shown(ThreadListViewController(session: session))
    defer { window.close() }
    let top = controller.scrollView.contentView.bounds.minY
    // Row 0 is partly scrolled past, so it is the top one in view.
    let clip = controller.scrollView.contentView
    clip.scroll(to: NSPoint(x: 0, y: controller.tableView.rect(ofRow: 0).minY + 20))
    controller.scrollView.reflectScrolledClipView(clip)

    engine.inboxRows.removeFirst()
    controller.list.reload()

    // The rest can't hold still without scrolling above the top, so the
    // list shows its top, with row 1's Thread now first.
    #expect(controller.list.row(at: 0)?.threadId == rows[1].threadId)
    #expect(clip.bounds.minY == top)
}

@MainActor
@Test func jMovesDownWithCapsLockOn() throws {
    let (session, engine, _) = try aSignedInSession()
    engine.inboxRows = (0..<3).map { _ in aRow() }
    let (controller, window) = shown(ThreadListViewController(session: session))
    defer { window.close() }

    let event = try #require(
        NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: .capsLock, timestamp: 0,
            windowNumber: window.windowNumber, context: nil, characters: "J",
            charactersIgnoringModifiers: "J", isARepeat: false, keyCode: 38))
    controller.tableView.keyDown(with: event)

    #expect(controller.tableView.selectedRow == 0)
}

@MainActor
@Test func theListTakesTheKeyboardOnceTheFirstSyncIsDone() async throws {
    let (session, engine, events) = try aSignedInSession()
    engine.inboxRows = [aRow()]
    engine.firstSyncDone = false
    let (controller, window) = shown(ThreadListViewController(session: session))
    defer { window.close() }
    // The window shows while the table is hidden behind "Getting your mail…".
    controller.viewDidAppear()

    engine.firstSyncDone = true
    events.yield(.status(.idle))
    for _ in 0..<100 where window.firstResponder !== controller.tableView {
        try await Task.sleep(for: .milliseconds(10))
    }

    #expect(window.firstResponder === controller.tableView)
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
        unread: false, starred: false)
}

@MainActor
@Test func aNoticeIsAsTallAsItsTextNeedsAndGoesOnceDismissed() async throws {
    let (session, engine, events) = try aSignedInSession()
    let controller = ThreadListViewController(session: session)
    controller.view.frame = NSRect(x: 0, y: 0, width: 280, height: 600)
    controller.view.layoutSubtreeIfNeeded()
    #expect(controller.scrollView.frame.height == 600)

    engine.dropped = [
        DroppedAction(
            position: 1, add: [.starred], remove: [], addLabels: [], removeLabels: [],
            labelChange: nil, messageCount: 1, subject: "Lunch",
            savesDraft: false,
            reason: .rejected(title: "Too many messages to change at once"))
    ]
    events.yield(.actionsDropped)

    // Several lines at this width, where one is about 35 points with its padding.
    try await until {
        controller.view.layoutSubtreeIfNeeded()
        return controller.scrollView.frame.height < 520
    }
    session.dismissDroppedActions()
    try await until {
        controller.view.layoutSubtreeIfNeeded()
        return controller.scrollView.frame.height == 600
    }
}
