import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing
import WebKit

// Replying: which Message a reply is to, and the window it is written in, with the original below
// the text.

/// The app with a Thread of three Messages in its Inbox, oldest first.
@MainActor
private final class ReplyDesk {
    let office: Office
    let thread = UUID()
    let messages: [Message]
    let main: MainWindowController
    var beeps = 0
    var engine: FakeEngine { office.engine }
    var composers: Composers { office.composers }
    var table: ThreadTableView { main.listController.tableView }
    var pane: ReaderViewController { main.readerController }

    static let drafts = Office.labels.first { $0.role == .drafts }!.id

    init(isReal: Bool = false) throws {
        office = try Office(isReal: isReal)
        main = try #require(office.windows.main)
        let engine = office.engine
        messages = [3, 2, 1].map { [thread] in
            aMessage(
                threadID: thread, receivedAt: .now - $0 * 3600, labels: [engine.inboxLabel.id])
        }
        engine.threadMessages[thread] = messages
        engine.inboxRows = [
            Row(
                threadId: thread, sortedAt: .now, receivedAt: .now, subject: "Hello", snippet: "",
                people: [], messageCount: 3, unread: true, starred: false)
        ]
        for message in messages {
            engine.replies[message.id] = .success(aReply())
            engine.bodies[message.id] = Body(html: "<p>Hi</p>", hasRemoteContent: false)
        }
        engine.answersEveryone = Set(messages.map(\.id))
        main.listController.list.reload()
        main.beep = { [weak self] in self?.beeps += 1 }
        main.currentEvent = { nil }
    }

    func select() {
        table.selectRowIndexes([0], byExtendingSelection: false)
        main.window?.makeFirstResponder(table)
    }

    func label(_ index: Int, _ labels: [Uuid]) {
        engine.threadMessages[thread]?[index].labels = labels
    }

    func offers(_ action: Selector) -> Bool {
        main.validateMenuItem(NSMenuItem(title: "", action: action, keyEquivalent: ""))
    }

    static let reply = #selector(MainWindowController.reply(_:))
    static let replyAll = #selector(MainWindowController.replyAll(_:))

    /// The place among `messages` of each that a reply was asked for.
    var asked: [Int?] {
        engine.replyCalls.map { call in messages.firstIndex { $0.id == call.messageID } }
    }

    /// Begins a reply to the newest that quotes this.
    func begin(
        _ draft: OpenDraft = aReply(), measured: Bool = true
    ) async throws -> ComposerWindowController {
        let newest = messages[2]
        engine.replies[newest.id] = .success(draft)
        let before = composers.windows.count
        composers.begin(.reply, of: newest, in: engine.mailbox.id)
        try await until { composers.windows.count == before + 1 }
        let controller = try #require(composers.windows.last)
        controller.window?.layoutIfNeeded()
        if measured {
            let page = try #require(controller.composer.page)
            try await until { page.quote.contentHeight != nil }
            controller.window?.layoutIfNeeded()
        }
        return controller
    }
}

// MARK: - Which Message

@MainActor
@Test func theReplyKeysAnswerTheThreadsNewestFromTheList() async throws {
    let desk = try ReplyDesk()
    desk.select()
    desk.table.keyDown(with: try key("r", code: 15))
    try await until { desk.composers.windows.count == 1 }
    desk.table.keyDown(with: try key("a", code: 0))
    try await until { desk.composers.windows.count == 2 }

    #expect(desk.asked == [2, 2])
    #expect(desk.engine.replyCalls.map(\.to) == [.sender, .everyone])
    let offset = TimeZone.current.secondsFromGMT(for: try #require(desk.messages[2].date))
    #expect(desk.engine.replyCalls.allSatisfy { $0.utcOffset == offset })
    #expect(desk.beeps == 0)
}

@MainActor
@Test func aReplyFromTheListPassesOverADraft() async throws {
    let desk = try ReplyDesk()
    desk.select()
    desk.label(2, [ReplyDesk.drafts])
    desk.main.reply(nil)
    try await until { desk.asked == [1] }
}

@MainActor
@Test func theReaderAnswersTheMessageWithTheKeyboardOrTheNewestOpen() async throws {
    let desk = try ReplyDesk()
    let window = try #require(desk.main.window)
    desk.pane.reader.open(mailboxID: desk.engine.mailbox.id, threadID: desk.thread)
    window.makeFirstResponder(desk.pane.documentView)
    desk.pane.documentView.keyDown(with: try key("r", code: 15))
    try await until { desk.asked == [2] }

    // Closed, but it has the keyboard.
    window.makeFirstResponder(desk.pane.messageViews[1].header)
    desk.pane.messageViews[1].header.keyDown(with: try key("a", code: 0))
    try await until { desk.asked == [2, 1] }

    // With the newest closed, the newest that is open.
    desk.pane.reader.toggle(desk.messages[0].id)
    desk.pane.reader.toggle(desk.messages[2].id)
    window.makeFirstResponder(desk.pane.documentView)
    desk.main.reply(nil)
    try await until { desk.asked == [2, 1, 0] }
}

@MainActor
@Test func aDraftWithTheKeyboardCantBeRepliedTo() async throws {
    let desk = try ReplyDesk()
    desk.label(2, [ReplyDesk.drafts])
    let window = try #require(desk.main.window)
    desk.pane.reader.open(mailboxID: desk.engine.mailbox.id, threadID: desk.thread)
    window.makeFirstResponder(desk.pane.messageViews[2].header)
    #expect(!desk.offers(ReplyDesk.reply))
    window.makeFirstResponder(desk.pane.messageViews[1].header)
    #expect(desk.offers(ReplyDesk.reply))
}

@MainActor
@Test func replyAllIsOffWhenItWouldReachNobodyElse() throws {
    let desk = try ReplyDesk()
    desk.select()
    let items = try #require(desk.main.window?.toolbar?.items)
    let (one, all) = (
        try #require(items.first { $0.itemIdentifier == .reply }),
        try #require(items.first { $0.itemIdentifier == .replyAll })
    )
    #expect(one.label == "Reply" && all.label == "Reply All")
    #expect(desk.offers(ReplyDesk.replyAll) && desk.main.validateToolbarItem(all))

    desk.engine.answersEveryone = []

    #expect(!desk.offers(ReplyDesk.replyAll) && !desk.main.validateToolbarItem(all))
    #expect(desk.offers(ReplyDesk.reply) && desk.main.validateToolbarItem(one))
    desk.table.keyDown(with: try key("a", code: 0))
    #expect(desk.beeps == 1 && desk.engine.replyCalls.isEmpty)
}

@MainActor
@Test func aHeldKeyBeginsOneReply() async throws {
    let desk = try ReplyDesk()
    desk.select()
    desk.main.reply(nil)
    // Until it has opened, another is only the same one.
    try await until { desk.composers.windows.count == 1 }
    let held = try key("r", code: 15, isARepeat: true)
    desk.main.currentEvent = { held }
    for _ in 0..<5 { desk.table.keyDown(with: held) }
    #expect(desk.engine.replyCalls.count == 1 && desk.beeps == 0)
    for _ in 0..<50 { await Task.yield() }
    #expect(desk.composers.windows.count == 1 && desk.engine.replyCalls.count == 1)
}

@MainActor
@Test func aMessagesMenuRepliesToThatOne() async throws {
    let desk = try ReplyDesk()
    desk.pane.reader.open(mailboxID: desk.engine.mailbox.id, threadID: desk.thread)
    desk.pane.reader.toggle(desk.messages[0].id)
    func titles(_ index: Int) throws -> [String] {
        let menu = try #require(desk.pane.messageViews[index].header.menu)
        menu.delegate?.menuNeedsUpdate?(menu)
        return menu.items.map(\.title)
    }
    #expect(try titles(0).prefix(3) == ["Reply", "Reply All", "Forward"])
    // All that a closed one offers.
    #expect(try titles(1) == ["Reply", "Reply All", "Forward"])
    let closed = try #require(desk.pane.messageViews[1].header.menu)
    closed.performActionForItem(at: 0)
    try await until { desk.asked == [1] }
    #expect(desk.engine.replyCalls[0].to == .sender)
    let menu = try #require(desk.pane.messageViews[0].header.menu)
    _ = try titles(0)
    menu.performActionForItem(at: 1)
    try await until { desk.asked == [1, 0] }
    #expect(desk.engine.replyCalls[1].to == .everyone)

    desk.engine.answersEveryone = []
    _ = try titles(0)
    #expect(menu.items[0].isEnabled && !menu.items[1].isEnabled)
    desk.label(2, [ReplyDesk.drafts])
    desk.office.events.yield(.viewsChanged([]))
    try await until { !desk.pane.messageViews[2].editButton.isHidden }
    #expect(try !titles(2).contains("Reply"))
}

// MARK: - Its window

@MainActor
@Test func aReplyOpensWithTheCaretAboveTheQuote() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin()
    let composer = controller.composer
    let page = try #require(composer.page)

    #expect(composer.to.textView.string == "Ada Lovelace <ada@example.org>")
    #expect(controller.window?.title == "Re: Hello")
    #expect(controller.window?.initialFirstResponder === composer.textView)
    #expect(composer.textView.selectedRange() == NSRange(location: 0, length: 0))
    #expect(composer.textView.string.isEmpty)
    #expect(page.attribution.stringValue.hasPrefix("On 28 Dec 2026 at 10:04, Ada Lovelace"))
    #expect(page.attribution.frame.minY >= composer.textView.frame.maxY)
    #expect(page.quote.frame.minY > page.attribution.frame.maxY)
    #expect(page.quote.frame.height == page.quote.contentHeight)
    #expect(page.frame.height == page.quote.frame.maxY)
    #expect(!page.quote.isHidden && page.loading.isHidden && page.hiddenImages.isHidden)
    // White in dark mode, as in the reader.
    controller.window?.appearance = NSAppearance(named: .darkAqua)
    #expect(page.quote.effectiveAppearance.name == .aqua)
}

@MainActor
@Test func theQuoteMovesDownAsTheTextGrowsAndIsntLoadedAgain() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin()
    let page = try #require(controller.composer.page)
    // A scroller that came with the longer text would take some of the width.
    page.enclosingScrollView?.scrollerStyle = .overlay
    controller.window?.layoutIfNeeded()
    // Each measure makes one of these, and loading the page again would lose the count.
    _ = try await page.quote.callAsyncJavaScript(
        """
        window.measures = 0;
        const make = document.createRange.bind(document);
        document.createRange = () => { window.measures += 1; return make(); };
        """, contentWorld: .defaultClient)
    // The page answers in turn, and waits for what a measure waits for. So one under way is counted
    // first, and one that follows from it is by the next answer.
    func measures() async throws -> Int {
        var last = -1
        while true {
            let answer = try await page.quote.callAsyncJavaScript(
                "await document.fonts.ready; return window.measures", contentWorld: .defaultClient)
            let count = try #require(answer as? NSNumber, "the page was loaded again").intValue
            if count == last { return count }
            last = count
        }
    }
    // Those that began as it opened are over.
    let atFirst = try await measures()
    let before = page.quote.frame

    for _ in 0..<40 {
        typeIn("A line\n", into: controller.composer.textView)
        // Or several would share one.
        _ = try await measures()
    }
    try await until { page.quote.frame.minY > before.minY + 400 }

    #expect(page.quote.frame.height == before.height)
    #expect(page.quote.frame.minY > controller.composer.textView.frame.maxY)
    let afterTyping = try await measures()
    // Something else can have it measured, now and then. What is typed would each time.
    #expect(afterTyping - atFirst < 5, "\(afterTyping - atFirst) measures")
    // So that it would count one.
    page.quote.setFrameSize(NSSize(width: before.width - 50, height: before.height))
    let afterResizing = try await measures()
    #expect(afterResizing > afterTyping)
}

@MainActor
@Test func aReplySaysThatRemoteImagesAreHiddenAndAsksForNone() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin(aReply(hasRemoteContent: true))
    let page = try #require(controller.composer.page)
    #expect(!page.hiddenImages.isHidden)
    #expect(page.quote.frame.minY > page.hiddenImages.frame.maxY)
    #expect(parts(of: controller.window, NSButton.self).allSatisfy { $0.title != "Load images" })
}

@MainActor
@Test func aQuoteThatIsntAllOfTheOriginalSaysSo() async throws {
    let desk = try ReplyDesk()
    let whole = try #require(try await desk.begin().composer.page)
    #expect(whole.shortened.isHidden)
    let page = try #require(try await desk.begin(aReply(isShortened: true)).composer.page)
    #expect(!page.shortened.isHidden)
    #expect(page.shortened.frame.minY > page.attribution.frame.maxY)
    #expect(page.quote.frame.minY > page.shortened.frame.maxY)
}

@MainActor
@Test func anEmptyQuoteLeavesOnlyWhoWroteIt() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin(aReply(html: ""))
    let page = try #require(controller.composer.page)
    #expect(page.quote.isHidden && page.loading.isHidden)
    #expect(page.frame.height < page.attribution.frame.maxY + 20)
    // Tab passes over it.
    let window = try #require(controller.window)
    window.makeFirstResponder(controller.composer.textView)
    window.selectKeyView(following: controller.composer.textView)
    #expect(window.firstResponder === controller.composer.to.textView)
}

@MainActor
@Test func aVeryLongNameInTheAttributionTakesThreeLinesAtMost() async throws {
    let desk = try ReplyDesk()
    var draft = aReply()
    draft.quote?.attribution = String(repeating: "A name that goes on ", count: 200)
    let controller = try await desk.begin(draft)
    let page = try #require(controller.composer.page)
    #expect(page.attribution.frame.height < 70)
}

/// From the text to the quote, to the files, and back.
@MainActor
@Test func tabReachesTheQuoteBothWays() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin()
    let window = try #require(controller.window)
    let (text, page) = (controller.composer.textView, try #require(controller.composer.page))
    window.makeFirstResponder(text)
    window.selectKeyView(following: text)
    #expect(window.firstResponder === page.quote)
    #expect(page.quote.accessibilityLabel() == "Quoted message")
    window.selectKeyView(following: page.quote)
    #expect(window.firstResponder === controller.composer.to.textView)
    window.makeFirstResponder(page.quote)
    window.selectKeyView(preceding: page.quote)
    #expect(window.firstResponder === text)
}

@MainActor
@Test func undoAndFindWorkOnTheTextWithTheKeyboardInTheQuote() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin()
    let window = try #require(controller.window)
    let page = try #require(controller.composer.page)
    typeIn("Yes", into: controller.composer.textView)
    window.makeFirstResponder(page.quote)
    #expect(page.quote.undoManager === controller.composer.textView.undo)
    #expect(page.quote.undoManager?.canUndo == true)
    let find = NSMenuItem(
        title: "", action: #selector(NSResponder.performTextFinderAction(_:)), keyEquivalent: "")
    find.tag = NSTextFinder.Action.showFindInterface.rawValue
    #expect(page.quote.tryToPerform(#selector(NSResponder.performTextFinderAction(_:)), with: find))
    #expect(controller.composer.textView.enclosingScrollView?.isFindBarVisible == true)
}

/// It looks through the text though the scroll view holds more than that.
@MainActor
@Test(.enabled(if: windowsMayShow))
func findGoesToWhatItFindsInTheText() async throws {
    let desk = try ReplyDesk(isReal: true)
    let controller = try await desk.begin()
    defer {
        controller.window?.closeWithItsSheets()
        desk.main.window?.close()
    }
    let view = controller.composer.textView
    typeIn(String(repeating: "A line\n", count: 100) + "Yes", into: view)
    view.setSelectedRange(NSRange(location: 0, length: 0))
    let clip = try #require(view.enclosingScrollView?.contentView)
    clip.scroll(to: .zero)
    try await pump { clip.bounds.minY <= 0 }
    let board = NSPasteboard(name: .find)
    board.clearContents()
    board.setString("Yes", forType: .string)
    for action in [NSTextFinder.Action.showFindInterface, .nextMatch] {
        let find = NSMenuItem(title: "", action: nil, keyEquivalent: "")
        find.tag = action.rawValue
        view.performTextFinderAction(find)
        try await pump { true }
    }
    // The last line, above the quote.
    try await pump { clip.bounds.minY > 500 && clip.bounds.maxY > view.frame.maxY - 30 }
    // The bar has the keyboard until it closes, which leaves what it found selected.
    let hide = NSMenuItem(title: "", action: nil, keyEquivalent: "")
    hide.tag = NSTextFinder.Action.hideFindInterface.rawValue
    view.performTextFinderAction(hide)
    try await pump { view.selectedRange() == NSRange(location: 700, length: 3) }
}

/// As the keys do it. In the text Tab types a tab, so ⌃Tab leaves it. The quote has a link.
@MainActor
@Test(.enabled(if: windowsMayShow))
func realTabsGoThroughTheQuote() async throws {
    let desk = try ReplyDesk(isReal: true)
    NSApp.setActivationPolicy(.regular)
    NSApp.finishLaunching()
    NSApp.activate(ignoringOtherApps: true)
    let controller = try await desk.begin(
        aReply(html: "<p>See <a href='https://example.org/'>this</a>.</p>"))
    let window = try #require(controller.window)
    defer {
        window.closeWithItsSheets()
        desk.main.window?.close()
    }
    let page = try #require(controller.composer.page)
    window.makeKeyAndOrderFront(nil)
    try await pump { NSApp.keyWindow === window }
    func tab(_ modifiers: NSEvent.ModifierFlags) throws {
        let text = modifiers.contains(.shift) ? "\u{19}" : "\t"
        let event = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: modifiers,
            timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
            context: nil, characters: text, charactersIgnoringModifiers: text, isARepeat: false,
            keyCode: 48)
        NSApp.postEvent(try #require(event), atStart: false)
    }
    try tab(.control)
    try await pump { window.firstResponder === page.quote }
    // It may stop at the link first.
    for _ in 0..<2 where window.firstResponder === page.quote {
        try tab([])
        let end = ContinuousClock.now + .milliseconds(300)
        try await pump { ContinuousClock.now > end || window.firstResponder !== page.quote }
    }
    #expect(window.firstResponder === controller.composer.to.textView)
    window.makeFirstResponder(page.quote)
    for _ in 0..<2 where window.firstResponder === page.quote {
        try tab(.shift)
        let end = ContinuousClock.now + .milliseconds(300)
        try await pump { ContinuousClock.now > end || window.firstResponder !== page.quote }
    }
    #expect(window.firstResponder === controller.composer.textView)
    #expect(controller.composer.textView.string.isEmpty)
}

/// The web view would take it for itself.
@MainActor
@Test func nothingDroppedOnTheQuoteStaysThere() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin()
    let page = try #require(controller.composer.page)
    func takers(_ view: NSView) -> [NSView] {
        (view.registeredDraggedTypes.isEmpty ? [] : [view]) + view.subviews.flatMap(takers)
    }
    #expect(takers(page).allSatisfy { $0 === controller.composer.textView })
    #expect(page.quote.isDescendant(of: controller.composer.dropView))
}

@MainActor
@Test func aReplyTooLargeToSendSaysThatItsQuoteCounts() async throws {
    let desk = try ReplyDesk()
    let composer = try await desk.begin().composer
    composer.show(.tooLarge)
    #expect(composer.statusLine.stringValue == "Too large to send with its quote. Make it shorter.")
}

// MARK: - Leaving it

@MainActor
@Test func aReplyNobodyTouchedClosesWithoutAWordAndLeavesNothing() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin()
    #expect(await controller.finishAndClose())
    #expect(desk.office.asked.isEmpty && desk.composers.windows.isEmpty)
    #expect(desk.engine.draftCalls.isEmpty)

    // Nor does quitting keep one.
    _ = try await desk.begin()
    #expect(await desk.office.leaving.quit())
    #expect(desk.engine.draftCalls.isEmpty)
}

@MainActor
@Test func aReplyWithOnlyItsRecipientsChangedIsKeptAndOpensAgainWithItsQuote() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin()
    let id = controller.keeper.id
    typeIn("bob@example.org, ", into: controller.composer.to.textView)
    #expect(await controller.finishAndClose())
    #expect(desk.engine.draftCalls.last == "save")

    let message = try #require(desk.engine.draftStates[id]).messageId
    desk.composers.open(draft: message, in: desk.engine.mailbox.id)
    try await until { desk.composers.windows.count == 1 }
    let again = desk.composers.windows[0].composer
    #expect(again.to.textView.string.hasPrefix("bob@example.org, Ada"))
    #expect(again.page?.attribution.stringValue.hasPrefix("On 28 Dec") == true)
    #expect(desk.composers.windows[0].window?.initialFirstResponder === again.textView)
}

// MARK: - While the original downloads

@MainActor
@Test func aReplyOnItsWaySaysSoAndCanBeGivenUp() async throws {
    let desk = try ReplyDesk()
    let (pause, download) = (ManualPause(), ManualPause())
    var waiting: [OpeningDraftWindowController] = []
    desk.composers.showOpening = { waiting.append($0) }
    desk.composers.openingPause = { try await pause.wait() }
    desk.engine.onReply = { try? await download.wait() }
    desk.select()
    desk.main.reply(nil)
    try await until { pause.count == 1 && download.count == 1 }
    pause.end()
    try await until { waiting.count == 1 }
    #expect(waiting[0].label.stringValue == "Getting the original message…")
    #expect(waiting[0].window?.title == "Reply")
    // Asked for again, it is the same one.
    desk.main.reply(nil)
    #expect(waiting.count == 2 && waiting[0] === waiting[1])

    waiting[0].close()
    download.end()
    // Nor does the engine keep what it was to quote.
    try await until { desk.engine.repliesForgotten == 1 }
    #expect(desk.composers.windows.isEmpty && desk.engine.replyCalls.count == 1)
    #expect(desk.engine.repliesHeld.isEmpty)
}

/// As when the person quits while the original downloads, and then doesn't.
@MainActor
@Test func aReplyThatComesWhenNoWindowMayOpenIsLetGo() async throws {
    let desk = try ReplyDesk()
    let download = ManualPause()
    desk.engine.onReply = { try? await download.wait() }
    desk.select()
    desk.main.reply(nil)
    try await until { download.count == 1 }
    desk.composers.isStopped = true
    download.end()
    try await until { desk.engine.repliesForgotten == 1 }
    #expect(desk.composers.windows.isEmpty && desk.engine.repliesHeld.isEmpty)
}

@MainActor
@Test func aReplyThatOpensIsHeldUntilItsWindowCloses() async throws {
    let desk = try ReplyDesk()
    let controller = try await desk.begin()
    #expect(desk.engine.repliesHeld == [controller.keeper.id])
    #expect(await controller.finishAndClose())
    try await until { desk.engine.repliesHeld.isEmpty }
}

@MainActor
@Test(arguments: [
    (EngineError.Offline, "This message isn’t on this Mac yet. Posthouse downloads it to quote"),
    (.NotFound, "This message has gone. "),
    (.Bug(reason: "busy"), "Posthouse couldn’t begin your reply. "),
])
func aReplyThatCantBeBegunSaysWhy(error: EngineError, says: String) async throws {
    let desk = try ReplyDesk()
    var waiting: [OpeningDraftWindowController] = []
    desk.composers.showOpening = { waiting.append($0) }
    desk.engine.replies[desk.messages[2].id] = .failure(error)
    desk.select()
    desk.main.reply(nil)
    try await until { waiting.count == 1 }
    #expect(waiting[0].label.stringValue.hasPrefix(says))
    #expect(desk.composers.windows.isEmpty)
}

/// Once this Mac is online again, the window that said why it couldn't be begun is out of date.
@MainActor
@Test func tryingAReplyAgainClosesTheWindowThatSaidWhyNot() async throws {
    let desk = try ReplyDesk()
    var waiting: [OpeningDraftWindowController] = []
    desk.composers.showOpening = { waiting.append($0) }
    let newest = desk.messages[2].id
    desk.engine.replies[newest] = .failure(.Offline)
    desk.select()
    desk.main.reply(nil)
    try await until { waiting.count == 1 }
    var closed = 0
    let onClose = waiting[0].onClose
    waiting[0].onClose = {
        closed += 1
        onClose()
    }

    desk.engine.replies[newest] = .success(aReply())
    desk.main.reply(nil)
    try await until { desk.composers.windows.count == 1 }

    #expect(closed == 1)
    #expect(waiting.count == 1)
}

// MARK: - On the screen

/// Real key presses go to the quote, which hands on those it doesn't use, and one page scrolls.
@MainActor
@Test(.enabled(if: windowsMayShow))
func theKeyboardScrollsTheWholePage() async throws {
    let desk = try ReplyDesk(isReal: true)
    NSApp.setActivationPolicy(.regular)
    NSApp.finishLaunching()
    NSApp.activate(ignoringOtherApps: true)
    let long = String(repeating: "<p>A paragraph of the original.</p>", count: 200)
    let controller = try await desk.begin(aReply(html: long))
    let window = try #require(controller.window)
    defer {
        window.closeWithItsSheets()
        desk.main.window?.close()
    }
    let page = try #require(controller.composer.page)
    let clip = try #require(page.enclosingScrollView?.contentView)
    window.makeKeyAndOrderFront(nil)
    try await pump { NSApp.keyWindow === window }
    #expect(window.firstResponder === controller.composer.textView)
    #expect(clip.bounds.minY <= 0)

    func press(_ key: Int, code: UInt16) throws {
        let text = String(UnicodeScalar(UInt32(key))!)
        for type in [NSEvent.EventType.keyDown, .keyUp] {
            let event = NSEvent.keyEvent(
                with: type, location: .zero, modifierFlags: key > 0xF000 ? .function : [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                context: nil, characters: text, charactersIgnoringModifiers: text,
                isARepeat: false, keyCode: code)
            NSApp.postEvent(try #require(event), atStart: false)
        }
    }
    // From the text, Page Down goes on into the quote, and End to its end.
    try press(NSPageDownFunctionKey, code: 121)
    try await pump { clip.bounds.minY > 100 }
    try press(NSEndFunctionKey, code: 119)
    try await pump { clip.bounds.maxY >= page.frame.height - 1 }
    try press(NSHomeFunctionKey, code: 115)
    try await pump { clip.bounds.minY <= 0 }

    window.makeFirstResponder(page.quote)
    // Beside the scroller, if it takes room of its own.
    #expect(page.quote.frame.width == clip.bounds.width)
    for (key, code) in [(32, 49), (NSPageDownFunctionKey, 121), (NSDownArrowFunctionKey, 125)] {
        let before = clip.bounds.minY
        try press(key, code: UInt16(code))
        try await pump { clip.bounds.minY > before }
        try await Task.sleep(for: .milliseconds(400))
    }
    #expect(controller.composer.textView.string.isEmpty)

    // Typing brings the caret back into view.
    window.makeFirstResponder(controller.composer.textView)
    typeIn("Yes", into: controller.composer.textView)
    try await pump { clip.bounds.minY < 10 }
    // And keeps it there, however far down that is.
    for _ in 0..<60 { typeIn("A line\n", into: controller.composer.textView) }
    try await pump { clip.bounds.maxY >= controller.composer.textView.frame.maxY - 60 }
    #expect(clip.bounds.maxY < page.quote.frame.maxY)
}

/// Each key goes on from where the one before it was going, not from where it had got to.
@MainActor
@Test(.enabled(if: windowsMayShow))
func quickKeysLoseNoneOfTheScroll() async throws {
    let desk = try ReplyDesk(isReal: true)
    let long = String(repeating: "<p>A paragraph of the original.</p>", count: 200)
    let controller = try await desk.begin(aReply(html: long))
    defer {
        controller.window?.closeWithItsSheets()
        desk.main.window?.close()
    }
    let page = try #require(controller.composer.page)
    let clip = try #require(page.enclosingScrollView?.contentView)
    let whole = clip.bounds.height - 40
    func after(_ milliseconds: Int, _ key: (Any?) -> Void) async throws {
        let end = ContinuousClock.now + .milliseconds(milliseconds)
        try await pump { ContinuousClock.now > end }
        key(nil)
    }
    for delay in [20, 60, 120] {
        page.scrollToBeginningOfDocument(nil)
        page.scrollPageDown(nil)
        try await after(delay, page.scrollPageDown)
        try await after(delay, page.moveDown)
        try await after(500) { _ in }
        #expect(clip.bounds.minY == 2 * whole + 40)

        page.scrollToBeginningOfDocument(nil)
        page.scrollPageDown(nil)
        try await after(delay, page.scrollToEndOfDocument)
        try await after(500) { _ in }
        #expect(clip.bounds.maxY == page.frame.height)
    }
}

/// Over a quote of thousands of paragraphs: a megabyte of text, and about the most that is all laid
/// out as each letter is typed.
@MainActor
@Test(.enabled(if: windowsMayShow), arguments: [30_000, 1_450])
func typingInALongTextOverALongQuoteStaysQuick(lines: Int) async throws {
    let desk = try ReplyDesk(isReal: true)
    var draft = aReply(
        html: String(repeating: "<p>A paragraph of the original, long enough.</p>", count: 5_000))
    draft.content.text = String(repeating: "The quick brown fox jumps. 日本語も。\n", count: lines)
    let begun = ContinuousClock.now
    let controller = try await desk.begin(draft)
    let opened = ContinuousClock.now - begun
    let window = try #require(controller.window)
    defer {
        window.closeWithItsSheets()
        desk.main.window?.close()
    }
    let view = controller.composer.textView
    var usual: [Duration] = []
    for place in [0, (view.string as NSString).length] {
        view.setSelectedRange(NSRange(location: place, length: 0))
        view.scrollRangeToVisible(view.selectedRange())
        window.displayIfNeeded()
        try await Task.sleep(for: .milliseconds(300))
        var times: [Duration] = []
        for letter in "Hello there\nand again\n" {
            let start = ContinuousClock.now
            typeIn(String(letter), into: view)
            window.displayIfNeeded()
            times.append(ContinuousClock.now - start)
        }
        usual.append(times.sorted()[times.count / 2])
    }
    print("REPLY TIMES opened \(opened), typing \(usual)")
    #expect(opened < .seconds(5))
    #expect(usual.allSatisfy { $0 < .milliseconds(50) })
}
