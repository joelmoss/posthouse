import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing



// The windows drafts are written in. None is ever shown.

/// The composers of a signed-in session whose Mailbox has the usual Labels, and what they showed.
@MainActor
private final class Desk {
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let composers: Composers
    let drafts = aLabel("Drafts", .drafts)
    let trash = aLabel("Trash", .trash)
    let (keep, save) = (ManualPause(), ManualPause())
    /// Each window shown or brought forward.
    var shown: [ComposerWindowController] = []
    var asked: [String] = []
    var answer = NSApplication.ModalResponse.alertFirstButtonReturn
    var failures: [String] = []

    init() throws {
        _ = NSApplication.shared
        (session, engine, events) = try aSignedInSession()
        engine.moreLabels = [
            aLabel("Archive", .archive), aLabel("Junk", .junk), drafts, trash,
        ]
        composers = Composers(session: session)
        composers.pauses = .init(
            keep: { [keep] in try await keep.wait() }, save: { [save] in try await save.wait() })
        composers.show = { [weak self] in self?.shown.append($0) }
        composers.ask = { [weak self] alert, _ in
            self?.asked.append(alert.messageText)
            return self?.answer ?? .cancel
        }
        composers.onFailure = { [weak self] message, _ in self?.failures.append(message) }
    }

    func begin() throws -> ComposerWindowController {
        composers.newMessage(in: nil)
        return try #require(shown.last)
    }

    /// Adds a draft that can be opened, in a Mailbox.
    func add(
        _ text: String, id: Uuid = UUID(), draft: Uuid? = nil, in mailbox: Uuid? = nil
    ) -> Uuid {
        let content = DraftContent(
            to: "ada@example.org", cc: "", bcc: "eve@example.org", subject: "Lunch", text: text)
        engine.openable[[mailbox ?? engine.mailbox.id, id]] = .success(
            OpenDraft(id: draft ?? id, content: content))
        return id
    }

    func text(of controller: ComposerWindowController) -> String? {
        engine.drafts[controller.keeper.id]?.text
    }
}

/// Types into a view as the keyboard does.
@MainActor
private func type(_ text: String, into view: NSTextView) {
    view.insertText(text, replacementRange: NSRange(location: NSNotFound, length: 0))
}

@MainActor
@Test func aNewMessageOpensWithTheKeyboardInWhoItIsTo() throws {
    let desk = try Desk()

    let controller = try desk.begin()

    let window = try #require(controller.window)
    #expect(window.title == "New Message")
    #expect(window.subtitle == "From joel@example.com")
    #expect(window.initialFirstResponder === controller.composer.to.textView)
    #expect(window.styleMask.contains(.resizable))
    // Nothing typed, so nothing is kept, and it closes without a word.
    #expect(desk.engine.draftCalls.isEmpty)
    type("Lunch", into: controller.composer.subject.textView)
    #expect(window.title == "Lunch")
}

@MainActor
@Test func aMessageCantBeBegunBeforeTheMailboxHasDrafts() throws {
    let desk = try Desk()
    desk.engine.moreLabels = []
    #expect(!desk.composers.canCompose(in: nil))
}

@MainActor
@Test func closingKeepsAndSavesAllFiveParts() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    let composer = controller.composer
    for (view, text) in zip(
        composer.fields.map(\.textView) + [composer.textView],
        ["ada@example.org", "bob@example.org", "eve@example.org", "Lunch", "At one?\n\nJoel"])
    {
        type(text, into: view)
    }

    #expect(!controller.windowShouldClose(try #require(controller.window)))
    try await until { desk.composers.windows.isEmpty }

    #expect(
        desk.engine.drafts[controller.keeper.id]
            == DraftContent(
                to: "ada@example.org", cc: "bob@example.org", bcc: "eve@example.org",
                subject: "Lunch", text: "At one?\n\nJoel"))
    #expect(desk.engine.draftCalls.last == "save")
    #expect(desk.asked.isEmpty)
}

@MainActor
@Test func aSyncNeverTouchesTheTextOrTheCaret() async throws {
    let desk = try Desk()
    let message = desk.add("Hello there")
    desk.composers.open(draft: message, in: desk.engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    let controller = desk.shown[0]
    let view = controller.composer.textView
    view.setSelectedRange(NSRange(location: 5, length: 0))
    type(",", into: view)

    // Another Mac's version arrives.
    _ = desk.add("Something else", id: message)
    desk.engine.draftStates[message]?.inTrash = true
    let before = controller.keeper.status
    desk.events.yield(.viewsChanged([desk.engine.inbox]))
    desk.events.yield(.status(.offline(retryAt: .now)))
    await controller.finish()
    try await until { controller.keeper.status != before }

    #expect(view.string == "Hello, there")
    #expect(view.selectedRange() == NSRange(location: 6, length: 0))
    #expect(controller.composer.bcc.textView.string == "eve@example.org")
}

/// Japanese, as the input method gives it: shown as marked text until the word is chosen.
@MainActor
@Test func aWordBeingComposedIsLeftAloneThenKeptWhole() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    for view in [controller.composer.textView, controller.composer.subject.textView] {
        view.setMarkedText(
            "にほ", selectedRange: NSRange(location: 2, length: 0),
            replacementRange: NSRange(location: NSNotFound, length: 0))
        controller.keeper.changed()
        try await until { desk.keep.count == 1 }
        desk.keep.end()
        // It is waiting again, having written nothing.
        try await until { desk.keep.count == 1 }
        #expect(view.hasMarkedText())
        #expect(view.markedRange() == NSRange(location: 0, length: 2))
        #expect(!desk.engine.draftCalls.contains { $0.contains("にほ") })

        type("日本", into: view)
        #expect(!view.hasMarkedText())
        desk.keep.end()
        try await until { !desk.engine.draftCalls.isEmpty }
        #expect(desk.text(of: controller) == "日本")
    }
    try await until {
        desk.engine.drafts[controller.keeper.id]?.subject == "日本" || desk.keep.count == 1
    }
    await controller.finish()
    #expect(desk.engine.drafts[controller.keeper.id]?.subject == "日本")
}

@MainActor
@Test func closingTakesAWordBeingComposedAsItShows() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    controller.composer.textView.setMarkedText(
        "にほん", selectedRange: NSRange(location: 3, length: 0),
        replacementRange: NSRange(location: NSNotFound, length: 0))

    await controller.finishAndClose()

    #expect(desk.text(of: controller) == "にほん")
    #expect(desk.composers.windows.isEmpty)
}

@MainActor
@Test func aPastedLineBreakNeverMakesASecondLineOfTheHeader() throws {
    let desk = try Desk()
    let composer = try desk.begin().composer

    type("ada@example.org\r\n  bob@example.org\n", into: composer.to.textView)
    type("Lunch\nBcc: eve@example.org\u{2028}x", into: composer.subject.textView)
    type("a\nb", into: composer.textView)

    #expect(composer.to.textView.string == "ada@example.org, bob@example.org")
    #expect(composer.subject.textView.string == "Lunch Bcc: eve@example.org x")
    #expect(composer.textView.string == "a\nb")
}

@MainActor
@Test func theKeyboardReachesEveryPartAndBack() throws {
    let desk = try Desk()
    let controller = try desk.begin()
    let window = try #require(controller.window)
    let composer = controller.composer
    let views = composer.fields.map(\.textView) + [composer.textView]
    window.makeFirstResponder(views[0])

    for (view, next) in zip(views, views.dropFirst()) {
        #expect(window.firstResponder === view)
        view.doCommand(by: #selector(NSResponder.insertTab(_:)))
        #expect(window.firstResponder === next)
    }
    for (view, previous) in zip(views.reversed(), views.reversed().dropFirst()) {
        view.doCommand(by: #selector(NSResponder.insertBacktab(_:)))
        #expect(window.firstResponder === previous)
    }
    // Return goes on too, and leaves nothing behind.
    views[0].doCommand(by: #selector(NSResponder.insertNewline(_:)))
    #expect(window.firstResponder === views[1])
    #expect(views[0].string.isEmpty)
    // In the text, both are typed.
    views[4].doCommand(by: #selector(NSResponder.insertNewline(_:)))
    #expect(views[4].string == "\n")
}

@MainActor
@Test func voiceOverHearsWhatEachPartIsAndOnlyWarnings() throws {
    let desk = try Desk()
    let composer = try desk.begin().composer
    let views = composer.fields.map(\.textView) + [composer.textView]
    #expect(
        views.map { $0.accessibilityLabel() } == ["To", "Cc", "Bcc", "Subject", "Message"])
    #expect(views.allSatisfy { $0.isAccessibilityElement() })

    var said: [String] = []
    composer.announce = { said.append($0) }
    for status in [DraftStatus.edited, .saving, .saved, .tooLarge, .tooLarge] {
        composer.show(status)
    }
    #expect(said == [DraftStatus.tooLarge.text])
    #expect(composer.statusLine.stringValue == DraftStatus.tooLarge.text)
}

@MainActor
@Test func spellingIsCheckedInTheSubjectAndTheTextButNotInAddresses() throws {
    let composer = try Desk().begin().composer
    #expect(composer.textView.isContinuousSpellCheckingEnabled)
    #expect(composer.subject.textView.isContinuousSpellCheckingEnabled)
    #expect(!composer.to.textView.isContinuousSpellCheckingEnabled)
    #expect(!composer.textView.isRichText)
}

// MARK: - Several windows

@MainActor
@Test func openingADraftTwiceBringsItsWindowForward() async throws {
    let desk = try Desk()
    let mailbox = desk.engine.mailbox.id
    let message = desk.add("Hello")

    // Twice before the first has opened, as a triple-click does.
    desk.composers.open(draft: message, in: mailbox)
    desk.composers.open(draft: message, in: mailbox)
    try await until { desk.shown.count == 1 }
    desk.composers.open(draft: message, in: mailbox)

    #expect(desk.composers.windows.count == 1)
    #expect(desk.shown.count == 2)
    #expect(desk.shown[0] === desk.shown[1])
}

/// A second copy is kept as another Message, and the window goes on with that.
@MainActor
@Test func aDraftWhoseMessageHasChangedIsStillTheSameWindow() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    type("Hello", into: controller.composer.textView)
    await controller.finish()
    let copy = UUID()
    desk.engine.draftStates[controller.keeper.id]?.messageId = copy

    desk.composers.open(draft: copy, in: desk.engine.mailbox.id)

    #expect(desk.composers.windows.count == 1)
    #expect(desk.shown.last === controller)
}

@MainActor
@Test func twoMailboxesDraftsWithOneIDHaveAWindowEach() async throws {
    let desk = try Desk()
    let other = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "sales@example.com", version: 1)
    desk.engine.moreMailboxes = [(other, [aLabel("Drafts", .drafts)])]
    let message = desk.add("mine")
    _ = desk.add("theirs", id: message, in: other.id)

    desk.composers.open(draft: message, in: desk.engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    desk.composers.open(draft: message, in: other.id)
    try await until { desk.composers.windows.count == 2 }

    #expect(desk.composers.windows.map(\.composer.textView.string) == ["mine", "theirs"])
}

@MainActor
@Test func quittingKeepsEveryDraftOpen() async throws {
    let desk = try Desk()
    let (first, second) = (try desk.begin(), try desk.begin())
    #expect(first !== second)
    type("one", into: first.composer.textView)
    type("two", into: second.composer.textView)

    #expect(await desk.composers.finish())

    #expect(desk.text(of: first) == "one")
    #expect(desk.text(of: second) == "two")
    #expect(desk.engine.draftCalls.filter { $0 == "save" }.count == 2)
}

@MainActor
@Test func aDraftThatCantBeKeptAsksBeforeItIsLost() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    desk.engine.writeError = .Bug(reason: "the disk is full")
    type("Hello", into: controller.composer.textView)

    #expect(await !desk.composers.finish())
    #expect(await !controller.finishAndClose())
    #expect(desk.asked == ["Close this draft without saving it?"])
    #expect(desk.composers.windows.count == 1)

    desk.answer = .init(rawValue: ComposerWindowController.agreed)
    #expect(await controller.finishAndClose())
    #expect(desk.composers.windows.isEmpty)
}

@MainActor
@Test func aDraftWithMoreThanPlainTextSaysItCantBeEdited() async throws {
    let desk = try Desk()
    let message = UUID()
    desk.engine.openable[[desk.engine.mailbox.id, message]] = .failure(.DraftNotPlain)

    desk.composers.open(draft: message, in: desk.engine.mailbox.id)
    try await until { !desk.failures.isEmpty }

    #expect(desk.failures == ["This draft can’t be edited here"])
    #expect(desk.composers.windows.isEmpty)
}

// MARK: - Signing out

@MainActor
@Test func signingOutKeepsTheTextFirstThenClosesTheWindows() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    type("Hello", into: controller.composer.textView)

    #expect(try await desk.session.signOut(warnedOf: 0))
    desk.events.yield(.signedOut(.signedOut))
    try await until { desk.composers.windows.isEmpty }

    #expect(desk.text(of: controller) == "Hello")
}

@MainActor
@Test func aSignInTheServerEndsLeavesTheTextToBeCopied() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    type("Hello", into: controller.composer.textView)

    desk.events.yield(.signedOut(.deviceRevoked(lost: 1)))
    try await until { controller.keeper.status == .ended }

    #expect(desk.composers.windows.count == 1)
    #expect(!controller.composer.isEditable)
    #expect(controller.composer.textView.isSelectable)
    #expect(controller.composer.textView.string == "Hello")
}

// MARK: - From the main window

/// A main window on Drafts, with one draft in it, selected.
@MainActor
private func aWindowOnDrafts() throws -> (MainWindowController, Desk, Message) {
    let desk = try Desk()
    let draft = aMessage(subject: "Lunch", labels: [desk.drafts.id], flags: [.read])
    desk.engine.threadMessages[draft.threadId] = [draft]
    _ = desk.add("Hello", id: draft.id)
    let view = MailView(mailboxId: desk.engine.mailbox.id, labelId: desk.drafts.id)
    desk.engine.viewRows[view] = [
        Row(
            threadId: draft.threadId, sortedAt: .now, receivedAt: .now, subject: "Lunch",
            snippet: "", people: [], messageCount: 1, unread: false, starred: false)
    ]
    let controller = MainWindowController(session: desk.session, composers: desk.composers)
    controller.listController.list.show(view)
    controller.listController.tableView.selectRowIndexes([0], byExtendingSelection: false)
    controller.window?.makeFirstResponder(controller.listController.tableView)
    return (controller, desk, draft)
}

@MainActor
@Test func returnOnADraftOpensItToBeWrittenAndSpaceReadsIt() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let table = controller.listController.tableView

    table.keyDown(with: try key(" ", code: 49))
    #expect(controller.readerController.reader.shown?.threadID == draft.threadId)
    #expect(desk.shown.isEmpty)

    table.keyDown(with: try key("\r", code: 36))
    try await until { desk.shown.count == 1 }
    #expect(desk.shown[0].composer.textView.string == "Hello")
    #expect(desk.shown[0].window?.initialFirstResponder === desk.shown[0].composer.textView)
}

@MainActor
@Test func theReaderOffersToEditADraftInPlaceOfJunk() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    controller.readerController.reader.open(
        mailboxID: desk.engine.mailbox.id, threadID: draft.threadId)
    let view = try #require(controller.readerController.messageViews.first)
    #expect(!view.editButton.isHidden)
    #expect(view.junkButton.isHidden)
    #expect(view.editButton.accessibilityLabel() == "Edit Draft")

    view.editButton.performClick(nil)
    try await until { desk.shown.count == 1 }

    // One in Trash comes out first.
    desk.engine.threadMessages[draft.threadId] = [
        aMessage(threadID: draft.threadId, labels: [desk.drafts.id, desk.trash.id])
    ]
    controller.readerController.reader.open(
        mailboxID: desk.engine.mailbox.id, threadID: draft.threadId, role: .trash)
    try await until { controller.readerController.messageViews.first?.editButton.isHidden == true }
}

@MainActor
@Test func deletingADraftFromTheListClosesItsWindow() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    desk.composers.open(draft: draft.id, in: desk.engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    type("More. ", into: desk.shown[0].composer.textView)

    controller.trashThread(nil)
    await desk.session.actions.finish()
    try await until { desk.composers.windows.isEmpty }

    #expect(
        desk.engine.threadMessages[draft.threadId]?[0].labels.contains(desk.trash.id) == true)
    // What was typed goes with it.
    #expect(desk.engine.draftCalls.last == "save")
}

@MainActor
@Test func deletingADraftFromItsWindowPutsItInTrashWhole() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    desk.composers.open(draft: draft.id, in: desk.engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    let composer = desk.shown[0]
    type("More. ", into: composer.composer.textView)
    let item = NSMenuItem(
        title: "", action: #selector(ComposerWindowController.trashThread(_:)), keyEquivalent: "")
    #expect(composer.validateMenuItem(item))
    #expect(item.title == "Delete Draft")

    composer.trashThread(nil)
    try await until { desk.composers.windows.isEmpty }
    await desk.session.actions.finish()

    #expect(desk.text(of: composer)?.contains("More. ") == true)
    #expect(
        desk.engine.threadMessages[draft.threadId]?[0].labels.contains(desk.trash.id) == true)
}

// MARK: - Layout

/// However long the recipients and however large the text, there is room to write.
@MainActor
@Test(arguments: [13, 28] as [CGFloat], [NSSize(width: 380, height: 380), .init(width: 2000, height: 1200)])
func thereIsAlwaysRoomToWrite(points: CGFloat, size: NSSize) {
    _ = NSApplication.shared
    let people = (1...60).map { "person\($0)@example.org" }.joined(separator: ", ")
    let composer = ComposerViewController(
        content: DraftContent(
            to: people, cc: people, bcc: people, subject: String(repeating: "long ", count: 80),
            text: "Hello"),
        font: .systemFont(ofSize: points))
    let window = NSWindow(contentViewController: composer)
    window.setContentSize(size)
    composer.show(.saved)
    for _ in 0..<3 { composer.view.layoutSubtreeIfNeeded() }

    let line = NSLayoutManager().defaultLineHeight(for: .systemFont(ofSize: points))
    for field in composer.fields {
        #expect(field.frame.height <= line * 3 + 11)
        #expect(field.frame.width > 200)
    }
    #expect(composer.textView.enclosingScrollView!.frame.height >= 60)
    #expect(composer.view.frame.width == size.width)
    // The status is there to be read.
    #expect(composer.statusLine.frame.width > 80)
    #expect(composer.statusLine.frame.height > 10)
}
