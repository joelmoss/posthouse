import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// Forwarding: how it is asked for, the window that waits for the original's files, and the one it is
// written in. What it shares with a reply is tested in ReplyTests.

/// The app with one Thread of two Messages in its Inbox, oldest first.
@MainActor
private final class ForwardDesk {
    let office: Office
    let thread = UUID()
    let messages: [Message]
    let main: MainWindowController
    /// The small windows shown, each time one is.
    var waiting: [OpeningDraftWindowController] = []
    var beeps = 0
    var engine: FakeEngine { office.engine }
    var composers: Composers { office.composers }
    var table: ThreadTableView { main.listController.tableView }

    static let forward = #selector(MainWindowController.forward(_:))

    init(isReal: Bool = false) throws {
        office = try Office(isReal: isReal)
        main = try #require(office.windows.main)
        let engine = office.engine
        messages = [2, 1].map { [thread] in
            aMessage(
                threadID: thread, receivedAt: .now - $0 * 3600, labels: [engine.inboxLabel.id])
        }
        engine.threadMessages[thread] = messages
        engine.inboxRows = [
            Row(
                threadId: thread, sortedAt: .now, receivedAt: .now, subject: "Hello", snippet: "",
                people: [], messageCount: 2, unread: true, starred: false)
        ]
        for message in messages {
            engine.forwards[message.id] = .success(aForward())
            engine.bodies[message.id] = Body(html: "<p>Hi</p>", hasRemoteContent: false)
        }
        main.listController.list.reload()
        main.beep = { [weak self] in self?.beeps += 1 }
        main.currentEvent = { nil }
        composers.showOpening = { [weak self] in self?.waiting.append($0) }
    }

    func select() {
        table.selectRowIndexes([0], byExtendingSelection: false)
        main.window?.makeFirstResponder(table)
    }

    func offers() -> Bool {
        main.validateMenuItem(NSMenuItem(title: "", action: Self.forward, keyEquivalent: ""))
    }

    func begin(_ draft: OpenDraft = aForward()) async throws -> ComposerWindowController {
        engine.forwards[messages[1].id] = .success(draft)
        let before = composers.windows.count
        composers.begin(.forward, of: messages[1], in: engine.mailbox.id)
        try await until { composers.windows.count == before + 1 }
        let controller = try #require(composers.windows.last)
        controller.window?.layoutIfNeeded()
        let page = try #require(controller.composer.page)
        try await until { page.quote.contentHeight != nil }
        controller.window?.layoutIfNeeded()
        return controller
    }
}

// MARK: - Asking for it

@MainActor
@Test func fForwardsTheThreadsNewestAndSoDoTheMenuAndTheToolbar() async throws {
    let desk = try ForwardDesk()
    #expect(!desk.offers())
    desk.select()
    desk.table.keyDown(with: try key("f", code: 3))
    try await until { desk.composers.windows.count == 1 }
    #expect(desk.offers())
    desk.main.forward(nil)
    try await until { desk.composers.windows.count == 2 }
    #expect(desk.engine.forwardCalls == [desk.messages[1].id, desk.messages[1].id])
    #expect(desk.engine.replyCalls.isEmpty && desk.beeps == 0)

    let items = try #require(desk.main.window?.toolbar?.items)
    let item = try #require(items.first { $0.itemIdentifier == .forward })
    #expect(item.label == "Forward" && desk.main.validateToolbarItem(item))
}

@MainActor
@Test func anOpenMessagesMenuForwardsThatOne() async throws {
    let desk = try ForwardDesk()
    let pane = desk.main.readerController
    pane.reader.open(mailboxID: desk.engine.mailbox.id, threadID: desk.thread)
    pane.reader.toggle(desk.messages[0].id)
    let menu = try #require(pane.messageViews[0].header.menu)
    menu.delegate?.menuNeedsUpdate?(menu)
    let at = try #require(menu.items.firstIndex { $0.title == "Forward" })
    #expect(menu.items[at].isEnabled)
    menu.performActionForItem(at: at)
    try await until { desk.engine.forwardCalls == [desk.messages[0].id] }
}

@MainActor
@Test func whatCantBeRepliedToCantBeForwarded() throws {
    let desk = try ForwardDesk()
    desk.select()
    let trash = try #require(Office.labels.first { $0.role == .trash }).id
    for index in 0..<2 { desk.engine.threadMessages[desk.thread]?[index].labels = [trash] }
    #expect(!desk.offers())
    desk.table.keyDown(with: try key("f", code: 3))
    #expect(desk.beeps == 1 && desk.engine.forwardCalls.isEmpty)
}

/// Every button shows, with the sidebar open too.
@MainActor
@Test(.enabled(if: windowsMayShow))
func theToolbarFitsTheSmallestWindow() async throws {
    let desk = try ForwardDesk(isReal: true)
    let window = try #require(desk.main.window)
    defer { window.close() }
    window.setFrame(NSRect(origin: window.frame.origin, size: window.minSize), display: true)
    window.makeKeyAndOrderFront(nil)
    let toolbar = try #require(window.toolbar)
    try await pump { toolbar.visibleItems?.isEmpty == false }
    let end = ContinuousClock.now + .milliseconds(500)
    try await pump { ContinuousClock.now > end }
    #expect(window.frame.width == window.minSize.width)
    let visible = Set((toolbar.visibleItems ?? []).map(\.itemIdentifier))
    // But for a space, and the line beside the sidebar.
    let buttons = toolbar.items.filter { $0.action != nil }.map(\.itemIdentifier)
    #expect(buttons.contains(.forward) && buttons.filter { !visible.contains($0) } == [])
}

// MARK: - While the files download

@MainActor
@Test func aForwardOnItsWayShowsHowFarItsFilesAreAndCanBeGivenUp() async throws {
    let desk = try ForwardDesk()
    let (pause, download) = (ManualPause(), ManualPause())
    desk.composers.openingPause = { try await pause.wait() }
    desk.engine.onReply = { try? await download.wait() }
    desk.select()
    desk.main.forward(nil)
    try await until { pause.count == 1 && download.count == 1 }
    pause.end()
    try await until { desk.waiting.count == 1 }
    let small = desk.waiting[0]
    #expect(small.window?.title == "Forward" && small.progress.isHidden)
    #expect(small.label.stringValue == "Getting the original message…")

    func has(_ received: UInt64, isWaiting: Bool = false) {
        desk.engine.beginningDownloads = { ids in
            ids.map {
                BeginningDownload(
                    id: $0, received: received, total: 12_000_000, isWaiting: isWaiting)
            }
        }
        desk.office.events.yield(.downloadsChanged)
    }
    has(3_000_000)
    try await until { !small.progress.isHidden }
    #expect(small.label.stringValue == "Downloading attachments… 3 MB of 12 MB")
    #expect(small.progress.doubleValue / small.progress.maxValue == 0.25)
    has(3_000_000, isWaiting: true)
    try await until { small.label.stringValue == "The connection was lost. Trying again…" }
    has(6_000_000)
    try await until { small.label.stringValue == "Downloading attachments… 6 MB of 12 MB" }
    // Never more than there is.
    for (received, total, says) in [
        (0, 500, "500 bytes of 500 bytes"), (0, 5000, "1 KB of 5 KB"), (2999, 3000, "2 KB of 3 KB"),
    ] as [(UInt64, UInt64, String)] {
        small.show(
            BeginningDownload(
                id: try #require(small.draftID), received: received, total: total,
                isWaiting: false))
        #expect(small.label.stringValue == "Downloading attachments… \(says)")
    }

    small.close()
    let id = try #require(small.draftID)
    #expect(desk.engine.cancelledBeginnings == [id])
    download.end()
    for _ in 0..<50 { await Task.yield() }
    #expect(desk.composers.windows.isEmpty && desk.waiting.count == 1)
}

/// The window goes just as the engine has begun it.
@MainActor
@Test func oneBegunAfterItsWindowWentLeavesNothing() async throws {
    let desk = try ForwardDesk()
    let download = ManualPause()
    desk.composers.openingPause = {}
    desk.engine.onReply = { try? await download.wait() }
    desk.engine.replies[desk.messages[1].id] = .success(aReply())
    // The fake gives a reply though it was given up on.
    desk.composers.begin(.reply, of: desk.messages[1], in: desk.engine.mailbox.id)
    try await until { desk.waiting.count == 1 && download.count == 1 }
    let id = try #require(desk.waiting[0].draftID)
    desk.waiting[0].close()
    download.end()
    try await until { desk.engine.forgotten == [id] }
    #expect(desk.composers.windows.isEmpty)
}

@MainActor
@Test(arguments: [
    (EngineError.Offline, "Not all of this message is on this Mac yet. Posthouse downloads it and"),
    (.NotFound, "This message has gone. "),
    (.DiskFull, "There isn’t enough space on this Mac. "),
    (.Bug(reason: "busy"), "Posthouse couldn’t forward this message. "),
])
func aForwardThatCantBeBegunSaysWhy(error: EngineError, says: String) async throws {
    let desk = try ForwardDesk()
    desk.engine.forwards[desk.messages[1].id] = .failure(error)
    desk.select()
    desk.main.forward(nil)
    try await until { desk.waiting.count == 1 }
    #expect(desk.waiting[0].label.stringValue.hasPrefix(says))
    #expect(desk.waiting[0].progress.isHidden && desk.composers.windows.isEmpty)
}

// MARK: - Its window

@MainActor
@Test func aForwardOpensWithTheCaretInToAndItsFilesListed() async throws {
    let desk = try ForwardDesk()
    let controller = try await desk.begin()
    let composer = controller.composer
    let page = try #require(composer.page)
    #expect(controller.window?.title == "Fwd: Hello")
    #expect(controller.window?.initialFirstResponder === composer.to.textView)
    #expect(composer.fields.dropLast().allSatisfy { $0.textView.string.isEmpty })
    #expect(composer.attachments.files.map(\.name) == ["Plans.pdf", "Notes.txt"])
    #expect(composer.leftOut == nil)
    // Each line of what stands above the original shows.
    #expect(page.attribution.stringValue.contains("\nTo: Joel <joel@example.com>"))
    #expect(page.attribution.frame.height > 5 * 13)
    #expect(page.quote.frame.minY > page.attribution.frame.maxY)
}

@MainActor
@Test func aForwardNobodyTouchedClosesWithoutAWordAndLeavesNothing() async throws {
    let desk = try ForwardDesk()
    let controller = try await desk.begin()
    #expect(controller.keeper.loss == .nothing)
    #expect(await controller.finishAndClose())
    #expect(desk.office.asked.isEmpty && desk.composers.windows.isEmpty)
    #expect(desk.engine.draftCalls.isEmpty)
}

@MainActor
@Test func aForwardWithOnlyAFileTakenOutIsKept() async throws {
    let desk = try ForwardDesk()
    let controller = try await desk.begin()
    let file = controller.keeper.files[0]
    await controller.keeper.remove(file)?.value
    #expect(await controller.finishAndClose())
    #expect(desk.engine.draftCalls == ["remove Plans.pdf", "save"])
}

/// As the Edit menu asks it, with the keyboard still in the files, or in the quote.
@MainActor
@Test func aFileTakenOutIsPutBackByUndoWhereverTheKeyboardIs() async throws {
    let desk = try ForwardDesk()
    let controller = try await desk.begin()
    let window = try #require(controller.window)
    let table = controller.composer.attachments.table
    let undo = NSMenuItem(title: "Undo", action: Selector(("undo:")), keyEquivalent: "z")
    for view in [table, try #require(controller.composer.page).quote] as [NSView] {
        window.makeFirstResponder(table)
        table.selectRowIndexes([0], byExtendingSelection: false)
        table.keyDown(with: try key("\u{7F}", code: 51))
        #expect(controller.keeper.files.map(\.name) == ["Notes.txt"])
        window.makeFirstResponder(view)
        #expect(window.validateMenuItem(undo))
        #expect(window.tryToPerform(Selector(("undo:")), with: undo))
        #expect(controller.keeper.files.map(\.name) == ["Plans.pdf", "Notes.txt"])
    }
}

@MainActor
@Test func theFilesLeftOutAreNamedForAsLongAsTheWindowIsOpen() async throws {
    let desk = try ForwardDesk()
    var tip: String?
    func says(_ leftOut: [LeftOutFile]) async throws -> String? {
        let controller = try await desk.begin(aForward(leftOut: leftOut))
        let composer = controller.composer
        typeIn("bob@example.org", into: composer.to.textView)
        typeIn("Look at this", into: composer.textView)
        controller.window?.layoutIfNeeded()
        let line = try #require(composer.leftOut)
        #expect(!line.isHidden && line.frame.height > 0)
        // Between the text and the files, where it always shows.
        let scroll = try #require(composer.textView.enclosingScrollView)
        #expect(line.frame.maxY <= scroll.frame.minY && line.frame.minY >= composer.attachments.frame.maxY)
        #expect(line.isAccessibilityElement() && line.accessibilityRole() == .staticText)
        #expect(line.accessibilityChildren()?.isEmpty == true)
        #expect(line.accessibilityValue() as? String == line.label.toolTip)
        tip = line.label.toolTip
        return line.label.stringValue
    }
    #expect(
        try await says([
            LeftOutFile(name: "Film\u{202E}vom.mov", size: 19_000_000, why: .tooLarge)
        ])
            == "“Filmvom.mov” (19 MB) isn’t attached, since a message can be up to 25 MB.")
    let two = [
        LeftOutFile(name: "a.mov", size: 19_000_000, why: .tooLarge),
        LeftOutFile(name: "b.zip", size: 9_500_000, why: .tooLarge),
    ]
    #expect(
        try await says(two)
            == "2 of the original’s files aren’t attached, since a message can be up to 25 MB: "
            + "“a.mov” (19 MB) and “b.zip” (9.5 MB).")
    // There can be thousands, so only some are named.
    let many = (1...9).map { LeftOutFile(name: "\($0).txt", size: 1000, why: .tooMany(most: 300)) }
    #expect(
        try await says(many)
            == "9 of the original’s files aren’t attached, since 300 files at most are forwarded: "
            + "“1.txt” (1 KB), “2.txt” (1 KB), “3.txt” (1 KB), “4.txt” (1 KB), “5.txt” (1 KB), "
            + "and 4 others.")
    // The tooltip and VoiceOver name them all.
    #expect(tip?.hasSuffix("“8.txt” (1 KB), and “9.txt” (1 KB).") == true)
    let most = (1...5000).map {
        LeftOutFile(name: "\($0).txt", size: 1000, why: .tooMany(most: 300))
    }
    _ = try await says(most)
    #expect(tip?.hasSuffix("“100.txt” (1 KB), and 4900 others.") == true)
    #expect(
        try await says([two[0], many[0]])
            == "2 of the original’s files aren’t attached, since a message can be up to 25 MB and "
            + "300 files at most are forwarded: “a.mov” (19 MB) and “1.txt” (1 KB).")
}
