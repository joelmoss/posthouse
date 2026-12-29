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
        unread: false, starred: false)
}

func key(_ characters: String, code: UInt16, isARepeat: Bool = false) throws -> NSEvent {
    try #require(
        NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
            context: nil, characters: characters, charactersIgnoringModifiers: characters,
            isARepeat: isARepeat, keyCode: code))
}

/// Lets the main actor run until `condition` holds, or fails after ten
/// seconds: a web view starting on a busy CI runner can be slow.
@MainActor
func until(
    sourceLocation: SourceLocation = #_sourceLocation, _ condition: () -> Bool
) async throws {
    for _ in 0..<1000 where !condition() {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(condition(), sourceLocation: sourceLocation)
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

/// Its scroller takes room below it, and nobody could scroll down to what that covered.
@MainActor
@Test(.enabled(if: windowsMayShow))
func theLastLineOfAWideMessageIsAboveItsScroller() async throws {
    try #require(NSScroller.preferredScrollerStyle == .legacy, "bin/test-mac-vm sees to it")
    let body = """
        <!DOCTYPE html><html><body style="margin: 0"><div style="width: 1500px; height: 200px">\
        </div></body></html>
        """
    let (session, engine, _) = try aSignedInSession()
    let message = aMessage()
    engine.threadMessages[message.threadId] = [message]
    engine.bodies[message.id] = Body(html: body, hasRemoteContent: false)
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    // On show first, so that the body has its width, and no height, as it is measured.
    controller.window?.orderFront(nil)
    controller.window?.layoutIfNeeded()
    controller.readerController.reader.open(
        mailboxID: engine.mailbox.id, threadID: message.threadId)
    try await until { controller.readerController.messageViews.first?.webView != nil }
    let view = try #require(controller.readerController.messageViews.first?.webView)
    controller.window?.layoutIfNeeded()
    try await until { view.contentHeight != nil }
    controller.window?.layoutIfNeeded()
    // Until the page has heard how tall the view is now.
    var seen: CGFloat = 0
    for _ in 0..<100 where seen < 200 {
        try await Task.sleep(for: .milliseconds(20))
        let height = try await view.callAsyncJavaScript(
            "return window.visualViewport.height", contentWorld: .defaultClient)
        seen = (height as? NSNumber).map { CGFloat($0.doubleValue) } ?? 0
    }
    #expect(seen == 200)
}

// MARK: - Which bodies are on screen

@MainActor
@Test func onlyAnOpenBodyInViewInAVisibleWindowIsOnScreen() async throws {
    let (session, engine, _) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600)
    let newest = aMessage(threadID: thread)
    engine.threadMessages[thread] = [older, newest]
    let tall = String(repeating: "<p>Hi</p>", count: 200)
    engine.bodies = [
        older.id: Body(html: tall, hasRemoteContent: false),
        newest.id: Body(html: "<p>Hi</p>", hasRemoteContent: false),
    ]
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    controller.window?.setContentSize(NSSize(width: 1100, height: 600))
    let view = controller.readerController
    let reader = view.reader
    var visible = true
    view.windowIsVisible = { _ in visible }

    reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    // The older Message is one line, so its body isn't on screen.
    try await until { reader.onScreen == [newest.id] }

    // Opened, it fills the pane, and the newest is below.
    reader.toggle(older.id)
    try await until { reader.onScreen == [older.id] }
    let clip = view.scrollView.contentView
    try await until {
        // Again until the older body has its full height.
        clip.scroll(to: NSPoint(x: 0, y: view.documentView.frame.maxY - clip.bounds.height))
        return reader.onScreen.contains(newest.id)
    }

    visible = false
    NotificationCenter.default.post(
        name: NSWindow.didChangeOcclusionStateNotification, object: controller.window)
    try await until { reader.onScreen.isEmpty }
}

@MainActor
@Test func aHeaderSaysWhetherItsMessageIsUnreadOrStarred() throws {
    let (session, engine, _) = try aSignedInSession()
    let thread = UUID()
    let older = aMessage(threadID: thread, receivedAt: .now - 3600, flags: [.starred])
    let newest = aMessage(threadID: thread, flags: [.read])
    engine.threadMessages[thread] = [older, newest]
    let reader = ReaderViewController(session: session, reader: Reader(session: session))
    _ = reader.view

    reader.reader.open(mailboxID: engine.mailbox.id, threadID: thread)

    let spoken = reader.messageViews.map { $0.header.accessibilityLabel() ?? "" }
    #expect(spoken[0].hasPrefix("Unread, Starred, Ada Lovelace"))
    #expect(spoken[1].hasPrefix("Ada Lovelace"))
}

// MARK: - The keyboard and what is on screen, through a change

/// The reader in a window, with a Thread of two Messages, the newest open and its body shown.
@MainActor
private func aReaderInAWindow(newestBody: String = "<p>Hi</p>") async throws -> (
    MainWindowController, Session, FakeEngine, [Message], AsyncStream<EngineEvent>.Continuation
) {
    let (session, engine, events) = try aSignedInSession()
    let thread = UUID()
    let messages = [aMessage(threadID: thread, receivedAt: .now - 3600), aMessage(threadID: thread)]
    engine.threadMessages[thread] = messages
    engine.bodies = [
        messages[0].id: Body(html: "<p>Hi</p>", hasRemoteContent: false),
        messages[1].id: Body(html: newestBody, hasRemoteContent: false),
    ]
    let controller = MainWindowController(session: session)
    controller.window?.setContentSize(NSSize(width: 1100, height: 600))
    controller.readerController.windowIsVisible = { _ in true }
    controller.readerController.reader.open(mailboxID: engine.mailbox.id, threadID: thread)
    try await until {
        controller.readerController.messageViews.last?.webView?.contentHeight != nil
    }
    return (controller, session, engine, messages, events)
}

/// As when a Message becomes Read a second after its header is clicked, and when a reply comes.
@MainActor
@Test func theKeyboardStaysWhereItIsWhenTheThreadChanges() async throws {
    let (controller, _, engine, messages, events) = try await aReaderInAWindow()
    defer { controller.close() }
    let window = try #require(controller.window)
    let reader = controller.readerController
    let thread = messages[0].threadId
    let newest = try #require(reader.messageViews.last)
    for holder in [newest.header, try #require(newest.webView)] as [NSView] {
        #expect(window.makeFirstResponder(holder))
        let before = window.firstResponder

        let starred = reader.reader.messages[0].flags.contains(.starred)
        engine.threadMessages[thread]?[0].flags = starred ? [] : [.starred]
        events.yield(.viewsChanged([]))
        try await until { reader.reader.messages[0].flags.contains(.starred) != starred }
        #expect(window.firstResponder === before)

        engine.threadMessages[thread]?.append(aMessage(threadID: thread))
        let count = reader.messageViews.count
        events.yield(.viewsChanged([]))
        try await until { reader.messageViews.count == count + 1 }
        #expect(window.firstResponder === before)
        #expect(reader.messageViews.map(\.messageID) == reader.reader.messages.map(\.id))
        #expect(reader.messageViews.allSatisfy { $0.window != nil })
    }
}

@MainActor
@Test func aBodyAsTallAsItsPlaceholderIsOnScreenOnceShown() async throws {
    let body = "<style>body { margin: 0 }</style><div style='height: 72px'></div>"
    let (controller, _, _, messages, _) = try await aReaderInAWindow(newestBody: body)
    defer { controller.close() }
    #expect(controller.readerController.messageViews.last?.webView?.contentHeight == 72)

    try await until { controller.readerController.reader.onScreen == [messages[1].id] }
}

/// A new draft has the ID an app gave it, so two Mailboxes can have one Thread ID and Message ID.
@MainActor
@Test func aMessageInAnotherMailboxWithTheSameIDGetsAViewOfItsOwn() async throws {
    let (session, engine, _) = try aSignedInSession()
    let other = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "sales@example.com", version: 1)
    engine.moreMailboxes = [(other, [])]
    let draft = aMessage()
    engine.threadMessages[draft.threadId] = [draft]
    engine.moreThreads[[other.id, draft.threadId]] = [draft]
    let controller = MainWindowController(session: session)
    defer { controller.close() }
    let reader = controller.readerController
    reader.reader.open(mailboxID: engine.mailbox.id, threadID: draft.threadId)
    let first = try #require(reader.messageViews.first)

    reader.reader.open(mailboxID: other.id, threadID: draft.threadId)

    #expect(reader.messageViews.count == 1)
    #expect(reader.messageViews.first !== first)
}
