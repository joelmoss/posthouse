import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// The reader's wiring: the list opens a Thread in it, a closed Message has
// no web view, the bar shows over hidden remote images, bodies stay white in
// dark mode, and Tab leaves the reader. The window is never shown.

@MainActor
@Test func returnOpensTheSelectedThreadInTheReader() throws {
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.inboxRows = [aRow(threadID: message.threadId)]
    engine.threadMessages[message.threadId] = [message]
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    let table = controller.listController.tableView
    table.selectRowIndexes([0], byExtendingSelection: false)
    #expect(controller.readerController.reader.shown == nil)

    table.keyDown(with: try key("\r", code: 36))

    #expect(controller.readerController.reader.shown?.threadID == message.threadId)
    #expect(controller.readerController.messageViews.map(\.messageID) == [message.id])
}

@MainActor
@Test func onlyAnOpenMessageHasAWebView() async throws {
    let (session, engine, _) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600)
    let newest = aMessage(threadID: thread)
    engine.threadMessages[thread] = [older, newest]
    engine.bodies[newest.id] = Body(html: "<p>Hi</p>", hasRemoteContent: false)
    let reader = ReaderViewController(session: session, reader: Reader(session: session))
    _ = reader.view

    reader.reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    try await until { reader.messageViews.last?.webView != nil }

    #expect(reader.messageViews.first?.webView == nil)
}

@MainActor
@Test func theBarShowsOnlyWhileRemoteImagesAreHidden() async throws {
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    engine.bodies[message.id] = Body(html: "<p>Hi</p>", hasRemoteContent: true)
    let reader = ReaderViewController(session: session, reader: Reader(session: session))
    _ = reader.view
    reader.reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    let view = try #require(reader.messageViews.first)
    try await until { view.webView != nil }
    #expect(!view.remoteBar.isHidden)

    view.remoteBar.button.performClick(nil)

    #expect(view.remoteBar.isHidden)
}

@MainActor
@Test func aBodyStaysWhiteInDarkMode() async throws {
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    engine.bodies[message.id] = Body(html: "<p>Hi</p>", hasRemoteContent: false)
    let reader = ReaderViewController(session: session, reader: Reader(session: session))
    reader.view.appearance = NSAppearance(named: .darkAqua)

    reader.reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    let view = try #require(reader.messageViews.first)
    try await until { view.webView != nil }

    #expect(view.effectiveAppearance.name == .darkAqua)
    #expect(view.webView?.effectiveAppearance.name == .aqua)
}

private func aRow(threadID: Uuid) -> Row {
    Row(
        threadId: threadID, sortedAt: .now, receivedAt: .now, subject: "Hello", snippet: "",
        people: [Person(name: "Ada Lovelace", address: "ada@example.org")], messageCount: 1,
        unread: false)
}

private func key(_ characters: String, code: UInt16) throws -> NSEvent {
    try #require(
        NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
            context: nil, characters: characters, charactersIgnoringModifiers: characters,
            isARepeat: false, keyCode: code))
}

/// Lets the main actor run until `condition` holds, or fails after ten
/// seconds: a web view starting on a busy CI runner can be slow.
@MainActor
private func until(_ condition: () -> Bool) async throws {
    for _ in 0..<1000 where !condition() {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(condition())
}

@MainActor
@Test func tabMovesOnFromTheReader() throws {
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.inboxRows = [aRow(threadID: message.threadId)]
    engine.threadMessages[message.threadId] = [message]
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    let window = try #require(controller.window)
    controller.readerController.reader.open(
        mailboxID: engine.mailbox.id, threadID: message.threadId)
    let reader = controller.readerController.documentView
    window.makeFirstResponder(reader)

    reader.keyDown(with: try key("\t", code: 48))

    #expect(window.firstResponder === controller.sidebarController.outlineView)
}

@MainActor
@Test func tabReachesAnEarlierMessageAndReturnOpensIt() throws {
    let (session, engine, _) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600)
    let newest = aMessage(threadID: thread)
    engine.inboxRows = [aRow(threadID: thread)]
    engine.threadMessages[thread] = [older, newest]
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    let window = try #require(controller.window)
    let reader = controller.readerController
    reader.reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    window.makeFirstResponder(reader.documentView)

    reader.documentView.keyDown(with: try key("\t", code: 48))
    let header = try #require(reader.messageViews.first?.header)
    #expect(window.firstResponder === header)
    header.keyDown(with: try key("\r", code: 36))

    #expect(reader.reader.isOpen(older.id))
}
