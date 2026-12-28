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
    let leaving: Leaving
    /// How many changes each question about signing out said would be lost.
    var warnedOf: [Int?] = []
    var agreesToSignOut: () async -> Bool = { true }
    var signOutFailures = 0
    /// The windows that stood in for a draft on its way, each time one was shown.
    var waiting: [OpeningDraftWindowController] = []
    let openingPause = ManualPause()
    let engines = FakeEngines()

    init() throws {
        _ = NSApplication.shared
        (session, engine, events) = try aSignedInSession(engines: engines)
        engine.moreLabels = [
            aLabel("Archive", .archive), aLabel("Junk", .junk), drafts, trash,
        ]
        composers = Composers(session: session)
        leaving = Leaving(session: session, composers: composers)
        leaving.patience = .zero
        composers.pauses = .init(
            keep: { [keep] in try await keep.wait() }, save: { [save] _ in try await save.wait() })
        composers.show = { [weak self] in self?.shown.append($0) }
        composers.showOpening = { [weak self] in self?.waiting.append($0) }
        composers.openingPause = { [openingPause] in try await openingPause.wait() }
        composers.ask = { [weak self] alert, _ in
            self?.asked.append(alert.messageText)
            return self?.answer ?? .cancel
        }
        leaving.askToSignOut = { [weak self] unsent in
            guard let self else { return false }
            warnedOf.append(unsent)
            return await agreesToSignOut()
        }
        leaving.onFailure = { [weak self] _ in self?.signOutFailures += 1 }
    }

    /// What the engine of the next sign-in holds.
    struct Next: @unchecked Sendable {
        let mailbox: Mailbox
        let labels: [MailLabel]
        let openable: [[Uuid]: Result<OpenDraft, EngineError>]

        init(
            mailbox: Mailbox, labels: [MailLabel],
            _ openable: [[Uuid]: Result<OpenDraft, EngineError>]
        ) {
            (self.mailbox, self.labels, self.openable) = (mailbox, labels, openable)
        }

        func setUp(_ engine: FakeEngine) {
            engine.moreMailboxes = [(mailbox, labels)]
            engine.openable = openable
        }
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

@MainActor
@Test func aNewMessageOpensWithTheKeyboardInWhoItIsTo() throws {
    let desk = try Desk()

    let controller = try desk.begin()

    let window = try #require(controller.window)
    #expect(window.title == "New Message")
    #expect(controller.composer.from.stringValue == "joel@example.com")
    #expect(window.initialFirstResponder === controller.composer.to.textView)
    #expect(window.styleMask.contains(.resizable))
    // Nothing typed, so nothing is kept, and it closes without a word.
    #expect(desk.engine.draftCalls.isEmpty)
    typeIn("Lunch", into: controller.composer.subject.textView)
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
        typeIn(text, into: view)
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
    typeIn(",", into: view)

    await controller.keeper.finish()
    #expect(controller.keeper.status == .saved)

    // Another Mac's version arrives, and its deletion, which the line at the foot says once the
    // window has heard of both.
    _ = desk.add("Something else", id: message)
    desk.engine.draftStates[message]?.inTrash = true
    desk.events.yield(.viewsChanged([desk.engine.inbox]))
    try await until { controller.keeper.status == .inTrash }

    #expect(view.string == "Hello, there")
    #expect(view.selectedRange() == NSRange(location: 6, length: 0))
    #expect(controller.composer.bcc.textView.string == "eve@example.org")
}

/// Japanese, as the input method gives it: shown as marked text until the word is chosen.
@MainActor
@Test func aWordBeingComposedIsKeptHereAsItShowsAndSavedOnceItIsDone() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    let view = controller.composer.textView
    typeIn("前", into: view)
    var kept = "前"
    // One word after another, with no pause between them long enough to find none on its way.
    for word in ["日本", "語", "です"] {
        composeWord("にほ", in: view)
        #expect(controller.keeper.status == .edited)
        let marked = view.markedRange()
        try await until { desk.keep.count == 1 }
        let writes = desk.engine.draftCalls.count
        desk.keep.end()
        try await until { desk.engine.draftCalls.count > writes }
        #expect(desk.text(of: controller) == kept + "にほ")
        // The server hears nothing of it, however long it takes.
        desk.save.end()
        for _ in 0..<50 { await Task.yield() }
        #expect(!desk.engine.draftCalls.contains("save"))
        #expect(controller.keeper.status == .edited)
        #expect(view.hasMarkedText())
        #expect(view.markedRange() == marked)

        typeIn(word, into: view)
        #expect(!view.hasMarkedText())
        kept += word
    }
    await controller.keeper.finish()
    #expect(desk.text(of: controller) == "前日本語です")
    #expect(controller.keeper.status == .saved)
}

@MainActor
@Test func closingTakesAWordBeingComposedAsItShows() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    typeIn("前", into: controller.composer.textView)
    composeWord("にほん", in: controller.composer.textView)

    // Kept once already, without the word.
    controller.keeper.changed()
    try await until { desk.keep.count == 1 }
    desk.keep.end()
    try await until { !desk.engine.draftCalls.isEmpty }

    await controller.finishAndClose()

    #expect(desk.text(of: controller) == "前にほん")
    #expect(desk.composers.windows.isEmpty)
}

@MainActor
@Test func aPastedLineBreakNeverMakesASecondLineOfTheHeader() throws {
    let desk = try Desk()
    let composer = try desk.begin().composer

    typeIn("Lunch\nBcc: eve@example.org\u{2028}x\n", into: composer.subject.textView)
    typeIn("a\nb", into: composer.textView)

    #expect(composer.subject.textView.string == "Lunch Bcc: eve@example.org x")
    #expect(composer.textView.string == "a\nb")
}

/// The engine parts people at a line break, and closes no quote over one, so each stays one.
@MainActor
@Test func aPastedLineBreakStillPartsPeople() throws {
    let desk = try Desk()
    let to = try desk.begin().composer.to.textView

    // A line at a time, each with its line break, as a triple-click copies it.
    typeIn("\nada@example.org\r\n", into: to)
    typeIn("bob@example.org\n", into: to)
    #expect(to.string == "ada@example.org\nbob@example.org\n")

    to.string = "ada@example.org"
    typeIn("\n\n  bob@example.org\u{2028} \n\u{b}cy@example.org", into: to)
    #expect(to.string == "ada@example.org\nbob@example.org\ncy@example.org")

    to.string = ""
    typeIn("\"Ann <ann@example.org>\nBob\" <bob@example.org>", into: to)
    #expect(to.string == "\"Ann <ann@example.org>\nBob\" <bob@example.org>")
}

@MainActor
@Test func undoingBringsBackPastedPeopleAsTheyWere() throws {
    let desk = try Desk()
    let to = try desk.begin().composer.to.textView
    to.undo.groupsByEvent = false
    func step(_ change: () -> Void) {
        to.undo.beginUndoGrouping()
        change()
        to.breakUndoCoalescing()
        to.undo.endUndoGrouping()
    }
    step { typeIn("ada@example.org\nbob@example.org\n", into: to) }
    // Between the two, so that what is deleted next begins and ends with a space.
    step { to.insertText("  ", replacementRange: NSRange(location: 15, length: 0)) }
    step { to.insertText(" ", replacementRange: NSRange(location: 18, length: 0)) }
    let typed = to.string
    #expect(typed == "ada@example.org  \n bob@example.org\n")
    step { to.insertText("", replacementRange: NSRange(location: 15, length: 4)) }
    #expect(to.string == "ada@example.orgbob@example.org\n")

    to.undo.undo()
    #expect(to.string == typed)
    to.undo.undo()
    to.undo.undo()
    #expect(to.string == "ada@example.org\nbob@example.org\n")
    to.undo.undo()
    #expect(to.string == "")
    to.undo.redo()
    #expect(to.string == "ada@example.org\nbob@example.org\n")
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
    for view in [composer.to, composer.cc, composer.bcc].map(\.textView) {
        #expect(!view.isContinuousSpellCheckingEnabled)
        #expect(!view.isAutomaticSpellingCorrectionEnabled)
        #expect(!view.isAutomaticQuoteSubstitutionEnabled)
        #expect(!view.isAutomaticDashSubstitutionEnabled)
        #expect(!view.isAutomaticTextReplacementEnabled)
    }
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
    #expect(desk.waiting.count == 1, "the second says that it is on its way")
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
    typeIn("Hello", into: controller.composer.textView)
    await controller.keeper.finish()
    let copy = UUID()
    desk.engine.draftStates[controller.keeper.id]?.messageId = copy

    desk.composers.open(draft: copy, in: desk.engine.mailbox.id)

    #expect(desk.composers.windows.count == 1)
    #expect(desk.shown.count == 2, "shown again")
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
    typeIn("one", into: first.composer.textView)
    typeIn("two", into: second.composer.textView)

    #expect(await desk.leaving.quit())
    // Nothing more can be typed while the app quits.
    #expect(!first.composer.isEditable && !second.composer.isEditable)

    #expect(desk.text(of: first) == "one")
    #expect(desk.text(of: second) == "two")
    #expect(desk.engine.draftCalls.filter { $0 == "save" }.count == 2)
}

@MainActor
@Test func aDraftThatCantBeKeptAsksBeforeItIsLost() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    desk.engine.writeError = .Bug(reason: "the disk is full")
    typeIn("Hello", into: controller.composer.textView)

    #expect(await !desk.leaving.quit())
    #expect(controller.composer.isEditable, "writing goes on")
    #expect(await !controller.finishAndClose())
    #expect(controller.composer.isEditable)
    #expect(desk.asked == Array(repeating: "Close this draft without saving it?", count: 2))
    #expect(desk.composers.windows.count == 1)

    desk.answer = .init(rawValue: ComposerWindowController.agreed)
    #expect(await desk.leaving.quit())
    #expect(desk.asked.count == 3, "asked once")
}

@MainActor
@Test func nothingCanBeTypedWhileAWindowCloses() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    let view = controller.composer.textView
    let slow = ManualPause()
    desk.engine.onWrite = { try? await slow.wait() }
    typeIn("Hello", into: view)

    let closing = Task { await controller.finishAndClose() }
    try await until { slow.count == 1 }
    #expect(controller.composer.fields.allSatisfy { !$0.textView.isEditable })
    #expect(!view.isEditable)
    slow.end()

    #expect(await closing.value)
    #expect(desk.text(of: controller) == "Hello")
}

@MainActor
@Test func aNewDraftTooLargeToSaveSaysItCantBeOpenedAgain() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    desk.engine.saveError = .DraftTooLarge
    typeIn("Hello", into: controller.composer.textView)

    #expect(await !controller.finishAndClose())
    #expect(desk.asked == ["Close this draft for good?"])
    #expect(!desk.engine.draftCalls.contains("discard"))

    desk.answer = .init(rawValue: ComposerWindowController.agreed)
    #expect(await controller.finishAndClose())
    #expect(desk.engine.draftCalls.last == "discard")
}

@MainActor
@Test func undoingInOneFieldLeavesTheOthers() throws {
    let desk = try Desk()
    let composer = try desk.begin().composer
    let (to, subject, text) = (composer.to.textView, composer.subject.textView, composer.textView)
    for view in [to, subject, text] { typeIn("typed", into: view) }

    to.undoManager?.undo()

    #expect(to.string.isEmpty)
    #expect(subject.string == "typed" && text.string == "typed")
    text.undoManager?.undo()
    #expect(subject.string == "typed" && text.string.isEmpty)
}

@MainActor
@Test func aDraftOnItsWaySaysSoAndCanBeGivenUp() async throws {
    let desk = try Desk()
    let mailbox = desk.engine.mailbox.id
    let message = desk.add("Hello")
    let download = ManualPause()
    desk.engine.onOpenDraft = { try? await download.wait() }

    desk.composers.open(draft: message, in: mailbox)
    try await until { desk.openingPause.count == 1 && download.count == 1 }
    #expect(desk.waiting.isEmpty)
    desk.openingPause.end()
    try await until { desk.waiting.count == 1 }
    desk.composers.open(draft: message, in: mailbox)
    #expect(desk.waiting.count == 2 && desk.waiting[0] === desk.waiting[1])
    // Closed before the draft came, so that doesn't open.
    desk.waiting[0].close()
    download.end()
    for _ in 0..<50 { await Task.yield() }
    #expect(desk.shown.isEmpty)

    // It is here now, so it opens at once.
    desk.composers.open(draft: message, in: mailbox)
    try await until { desk.shown.count == 1 }
    #expect(desk.composers.windows.count == 1)
}

@MainActor
@Test func aDraftWithMoreThanPlainTextSaysItCantBeEdited() async throws {
    let desk = try Desk()
    let message = UUID()
    desk.engine.openable[[desk.engine.mailbox.id, message]] = .failure(.DraftNotPlain)

    desk.composers.open(draft: message, in: desk.engine.mailbox.id)
    try await until { !desk.waiting.isEmpty }

    // In the window it was to open in, which stays until the person closes it.
    let window = desk.waiting[0]
    #expect(window.label.stringValue.hasPrefix("This draft can’t be edited here. "))
    #expect(window.isShown)
    #expect(desk.composers.windows.isEmpty)
}

/// VoiceOver reads a window as it comes up, but not a line that changes in one that is up.
@MainActor
@Test func voiceOverHearsWhyADraftOnItsWayWontOpen() async throws {
    let desk = try Desk()
    let message = UUID()
    desk.engine.openable[[desk.engine.mailbox.id, message]] = .failure(.DraftNotPlain)
    let download = ManualPause()
    desk.engine.onOpenDraft = { try? await download.wait() }
    desk.composers.open(draft: message, in: desk.engine.mailbox.id)
    desk.composers.open(draft: message, in: desk.engine.mailbox.id)
    let window = try #require(desk.waiting.first)
    var said: [String] = []
    window.announce = { said.append($0) }

    try await until { download.count == 1 }
    download.end()
    try await until { desk.waiting.count == 2 }

    #expect(said == [window.label.stringValue])
    #expect(said.first?.hasPrefix("This draft can’t be edited here. ") == true)
}

// MARK: - Signing out

@MainActor
@Test func signingOutKeepsTheTextFirstThenClosesTheWindows() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    typeIn("Hello", into: controller.composer.textView)

    let signingOut = Task { await desk.leaving.signOut() }
    try await until { desk.engine.signOutCalls == 1 }
    desk.events.yield(.signedOut(.signedOut))
    await signingOut.value

    #expect(desk.composers.windows.isEmpty)
    #expect(desk.text(of: controller) == "Hello")
    #expect(desk.asked.isEmpty)
    #expect(desk.warnedOf.count == 1)
}

/// The plain question, of how many changes would be lost, can't count what was never kept.
@MainActor
@Test func signingOutAsksAboutADraftThatCantBeKept() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    desk.engine.writeError = .Bug(reason: "the disk is full")
    typeIn("Hello", into: controller.composer.textView)

    await desk.leaving.signOut()
    #expect(desk.asked == ["Close this draft without saving it?"])
    #expect(desk.warnedOf.isEmpty)
    #expect(controller.composer.isEditable)

    // Agreed to, but then the person would rather stay, so the next attempt asks again.
    desk.answer = .init(rawValue: ComposerWindowController.agreed)
    desk.agreesToSignOut = { false }
    await desk.leaving.signOut()
    #expect(desk.asked.count == 2 && desk.warnedOf.count == 1)
    #expect(controller.composer.isEditable)
    #expect(desk.engine.signOutCalls == 0)

    desk.agreesToSignOut = { true }
    let signingOut = Task { await desk.leaving.signOut() }
    try await until { desk.engine.signOutCalls == 1 }
    #expect(desk.asked.count == 3)
    desk.events.yield(.signedOut(.signedOut))
    await signingOut.value
    #expect(desk.composers.windows.isEmpty)
}

/// The server ends the sign-in while the last of the text is being kept.
@MainActor
@Test func aSignInThatEndsAsThePersonSignsOutClosesOnlyWhatIsSafe() async throws {
    let desk = try Desk()
    let message = desk.add("On the server")
    desk.composers.open(draft: message, in: desk.engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    let safe = desk.shown[0]
    let unsafe = try desk.begin()
    typeIn("Hello", into: unsafe.composer.textView)
    let slow = ManualPause()
    desk.engine.onWrite = { try? await slow.wait() }

    let signingOut = Task { await desk.leaving.signOut() }
    try await until { slow.count == 1 }
    desk.events.yield(.signedOut(.deviceRevoked(lost: 1)))
    try await until { desk.session.engine == nil }
    slow.end()
    await signingOut.value

    #expect(!desk.composers.windows.contains { $0 === safe })
    #expect(desk.composers.windows.contains { $0 === unsafe })
    #expect(unsafe.composer.textView.string == "Hello")
    #expect(!unsafe.composer.isEditable)
    #expect(desk.warnedOf.isEmpty)
}

@MainActor
@Test func signingOutTwiceIsOneAttempt() async throws {
    let desk = try Desk()
    let pause = ManualPause()
    desk.agreesToSignOut = {
        try? await pause.wait()
        return false
    }
    let first = Task { await desk.leaving.signOut() }
    try await until { pause.count == 1 }
    await desk.leaving.signOut()
    #expect(desk.warnedOf.count == 1)
    pause.end()
    await first.value
}

@MainActor
@Test func aSignOutThatFailsLetsWritingGoOn() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    desk.engine.signOutError = .Offline
    await desk.leaving.signOut()
    #expect(desk.signOutFailures == 1)
    #expect(controller.composer.isEditable)
    #expect(desk.composers.windows.count == 1)
}

// MARK: - What is asked, and when

/// Agreeing for one attempt says nothing of the next.
@MainActor
@Test func agreeingToLoseADraftEndsWithTheAttempt() async throws {
    let desk = try Desk()
    let (first, second) = (try desk.begin(), try desk.begin())
    desk.engine.writeError = .Bug(reason: "the disk is full")
    for controller in [first, second] { typeIn("Hello", into: controller.composer.textView) }
    desk.composers.ask = nil
    for (controller, answer) in [(first, 1), (second, 0)] {
        controller.ask = { alert, _ in
            desk.asked.append(alert.messageText)
            return .init(rawValue: answer)
        }
    }

    #expect(await !desk.leaving.quit())
    #expect(first.composer.isEditable && second.composer.isEditable)
    #expect(desk.asked.count == 2)

    first.ask = { alert, _ in
        desk.asked.append(alert.messageText)
        return .init(rawValue: 0)
    }
    #expect(await !first.finishAndClose())
    #expect(desk.asked.count == 3, "asked again")
}

/// A window has one question up at most, and everyone who asks meanwhile hears its answer.
@MainActor
@Test(arguments: [true, false])
func aQuestionThatIsUpAnswersEveryone(agrees: Bool) async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    desk.engine.writeError = .Bug(reason: "the disk is full")
    typeIn("Hello", into: controller.composer.textView)
    let (pause, slow) = (ManualPause(), ManualPause())
    controller.ask = { alert, _ in
        desk.asked.append(alert.messageText)
        // Another question is a failure, which mustn't wait for an answer that never comes.
        if desk.asked.count == 1 { try? await pause.wait() }
        return .init(rawValue: agrees ? ComposerWindowController.agreed : 0)
    }
    desk.agreesToSignOut = { false }
    desk.engine.onWrite = { try? await slow.wait() }
    /// Each who would leave tries to keep the text first, one after another.
    func endAWrite() async throws {
        try await until { slow.count == 1 }
        slow.end()
    }

    let closing = Work { await controller.finishAndClose() }
    try await endAWrite()
    try await until { pause.count == 1 }
    let again = Work { await controller.finishAndClose() }
    let quitting = Work { await desk.leaving.quit() }
    try await endAWrite()
    let signingOut = Work { await desk.leaving.signOut() }
    try await endAWrite()
    // Behind both of those writes, so each has gone on to the question by the time this ends.
    let last = Work { await controller.keeper.finish() }
    try await endAWrite()
    _ = try await last.end()
    #expect(desk.asked.count == 1)
    pause.end()

    #expect(try await closing.end() == agrees)
    #expect(try await again.end() == agrees)
    #expect(try await quitting.end() == agrees)
    _ = try await signingOut.end()
    #expect(desk.asked.count == 1)
    if !agrees { #expect(controller.composer.isEditable, "nothing holds it any more") }
}

/// Where a draft can be, and what each way of ending its window then asks.
@MainActor
@Test(arguments: Standing.allCases)
func eachWayOfLeavingAsksOnlyWhenTextWouldBeLost(standing: Standing) async throws {
    for way in Way.allCases {
        let desk = try Desk()
        let controller = try await standing.set(up: desk)
        desk.agreesToSignOut = { false }
        switch way {
        case .close: _ = await controller.finishAndClose()
        case .quit: _ = await desk.leaving.quit()
        case .signOut: await desk.leaving.signOut()
        case .afterTheSignInEnded:
            desk.events.yield(.signedOut(.deviceRevoked(lost: nil)))
            try await until { controller.keeper.status == .ended }
            _ = await controller.finishAndClose()
        }
        let asks = !desk.asked.isEmpty
        #expect(asks == standing.asks(way), "\(standing), \(way)")
        #expect(
            asks == desk.composers.windows.contains { $0 === controller } || way.staysOpen,
            "\(standing), \(way)")
    }
}

enum Way: CaseIterable {
    case close, quit, signOut, afterTheSignInEnded
    /// These leave the window for something else to close.
    var staysOpen: Bool { self == .quit || self == .signOut }
}

enum Standing: CaseIterable {
    case empty, unwritable, unsayable, tooLarge, tooLargeAndListed, rejected, waiting, onServer
    case replaced, emptyAndUnsayable

    /// Puts a draft there, with its text typed.
    @MainActor
    fileprivate func set(up desk: Desk) async throws -> ComposerWindowController {
        if self == .emptyAndUnsayable { desk.engine.failDraftStates = true }
        let controller = try desk.begin()
        switch self {
        case .empty, .emptyAndUnsayable: return controller
        case .unwritable: desk.engine.writeError = .Bug(reason: "the disk is full")
        case .unsayable: desk.engine.failDraftStates = true
        case .tooLarge, .tooLargeAndListed: desk.engine.saveError = .DraftTooLarge
        case .rejected: desk.engine.saveError = .NotFound
        case .waiting: desk.engine.savesReachServer = false
        case .onServer, .replaced: break
        }
        typeIn("Hello", into: controller.composer.textView)
        await controller.keeper.finish()
        if self == .tooLargeAndListed {
            desk.engine.draftStates[controller.keeper.id]?.isListed = true
        }
        if self == .replaced {
            desk.engine.draftStates[controller.keeper.id]?.place = .replaced
        }
        desk.events.yield(.viewsChanged([desk.engine.inbox]))
        for _ in 0..<50 { await Task.yield() }
        await controller.keeper.finish()
        return controller
    }

    func asks(_ way: Way) -> Bool {
        switch (self, way) {
        case (.empty, _), (.emptyAndUnsayable, _), (.onServer, _): false
        case (.unwritable, _), (.unsayable, _): true
        // The count of what is unsent has these.
        case (_, .signOut): false
        case (_, .afterTheSignInEnded): true
        case (.tooLarge, _), (.rejected, _): true
        case (.tooLargeAndListed, _), (.waiting, _), (.replaced, _): false
        }
    }
}

@MainActor
@Test func aDraftThatShowsNowhereIsOpenedAgain() throws {
    let desk = try Desk()
    let content = DraftContent(to: "", cc: "", bcc: "", subject: "Long", text: "Hello")
    let id = UUID()
    desk.engine.draftStates[id] = DraftState(
        messageId: UUID(), place: .here, isListed: false, inTrash: false)
    desk.engine.stranded = [
        // Of the Mailbox, and of one that has gone.
        StrandedDraft(
            mailboxId: desk.engine.mailbox.id, draft: OpenDraft(id: id, content: content)),
        StrandedDraft(mailboxId: UUID(), draft: OpenDraft(id: UUID(), content: content)),
    ]

    desk.composers.openStranded()
    desk.composers.openStranded()

    #expect(desk.composers.windows.count == 2)
    #expect(desk.composers.windows[0].composer.from.stringValue == "joel@example.com")
    #expect(desk.composers.windows[0].keeper.loss == .wayBack)
    #expect(desk.composers.windows[1].composer.from.isHidden)
}

@MainActor
@Test func aWordThatIsGivenUpIsAChange() throws {
    let desk = try Desk()
    let composer = try desk.begin().composer
    let view = composer.textView
    typeIn("keep this", into: view)
    var changes = 0
    composer.onChange = { changes += 1 }
    // In place of what was selected, which goes with it.
    view.setSelectedRange(NSRange(location: 4, length: 5))
    composeWord("x", in: view)
    let before = changes
    composeWord("", in: view)
    #expect(view.string == "keep")
    #expect(changes == before + 1)
    composeWord("ん", in: view)
    view.unmarkText()
    #expect(changes > before + 1)
}

@MainActor
@Test func aDraftOpensAfreshOnceSomeoneHasSignedInAgain() async throws {
    let desk = try Desk()
    let mailbox = desk.engine.mailbox
    let message = desk.add("Hello")
    desk.composers.open(draft: message, in: mailbox.id)
    try await until { desk.shown.count == 1 }
    desk.events.yield(.signedOut(.signInAgain))
    try await until { desk.shown[0].keeper.status == .ended }

    // The same store opens again, in which the draft is still called what it was.
    let next = Desk.Next(mailbox: mailbox, labels: desk.engine.moreLabels, desk.engine.openable)
    desk.engines.onMake = { next.setUp($0) }
    try await desk.session.signIn(
        with: TokenPair(
            deviceId: UUID(), accessToken: "made-up", accessExpiresAt: "2026-12-05T12:00:00Z",
            refreshToken: "made-up", refreshExpiresAt: "2027-01-05T12:00:00Z"))
    desk.composers.open(draft: message, in: mailbox.id)
    try await until { desk.shown.count == 2 }

    #expect(desk.shown[1] !== desk.shown[0])
    #expect(desk.shown[1].composer.isEditable)
}

@MainActor
@Test func aSignInTheServerEndsLeavesTheTextToBeCopied() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    typeIn("Hello", into: controller.composer.textView)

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
    typeIn("More. ", into: desk.shown[0].composer.textView)

    controller.trashThread(nil)
    try await until { desk.composers.windows.isEmpty }
    await desk.session.actions.finish()

    #expect(
        desk.engine.threadMessages[draft.threadId]?[0].labels.contains(desk.trash.id) == true)
    // What was typed goes with it.
    #expect(desk.engine.draftCalls.suffix(2) == ["save", "trash"])
    #expect(desk.text(of: desk.shown[0])?.contains("More. ") == true)
}

@MainActor
@Test func deletingADraftFromItsWindowPutsItInTrashWhole() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    desk.composers.open(draft: draft.id, in: desk.engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    let composer = desk.shown[0]
    typeIn("More. ", into: composer.composer.textView)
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

/// Another Mac has saved the draft, which this one hasn't heard. What is deleted is what this Mac's
/// window has, which the server keeps as another Message.
@MainActor
@Test func deletingAnOpenDraftFromTheListLeavesWhatAnotherMacWrote() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    desk.composers.open(draft: draft.id, in: engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    typeIn("More. ", into: desk.shown[0].composer.textView)
    var ours = aMessage(labels: [desk.drafts.id])
    ours.threadId = ours.id
    let (id, copy) = (desk.shown[0].keeper.id, ours)
    engine.onSave = {
        engine.threadMessages[copy.threadId] = [copy]
        engine.draftStates[id]?.messageId = copy.id
    }

    controller.trashThread(nil)
    try await until { desk.composers.windows.isEmpty }
    await desk.session.actions.finish()

    #expect(engine.threadMessages[draft.threadId] == [draft])
    #expect(engine.threadMessages[copy.id]?[0].labels == [desk.drafts.id, desk.trash.id])
    #expect(desk.text(of: desk.shown[0])?.contains("More. ") == true)

    let undo = try #require(controller.window?.undoManager)
    undo.undo()
    await desk.session.actions.finish()
    #expect(engine.threadMessages[copy.id]?[0].labels == [desk.drafts.id])
    #expect(engine.threadMessages[draft.threadId] == [draft])
}

/// The list shows what another Mac made of the draft, and that is what the person points at.
@MainActor
@Test func deletingWhatAnotherMacMadeOfADraftLeavesItsWindow() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    desk.composers.open(draft: draft.id, in: engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    let composer = desk.shown[0]
    engine.draftStates[composer.keeper.id]?.place = .replaced
    desk.events.yield(.viewsChanged([engine.inbox]))
    try await until { composer.keeper.status == .replaced }

    controller.trashThread(nil)
    await desk.session.actions.finish()
    desk.events.yield(.viewsChanged([engine.inbox]))
    for _ in 0..<50 { await Task.yield() }

    #expect(engine.threadMessages[draft.threadId]?[0].labels == [desk.drafts.id, desk.trash.id])
    #expect(!engine.draftCalls.contains("trash"))
    #expect(desk.composers.windows.count == 1)
    #expect(composer.composer.isEditable, "what is in Trash isn't this one")
    #expect(composer.composer.textView.string == "Hello")
}

@MainActor
@Test func deletingAThreadTakesItsOtherMessagesAndItsOpenDraft() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    let other = aMessage(threadID: draft.threadId, labels: [engine.inboxLabel.id])
    engine.threadMessages[draft.threadId] = [other, draft]
    desk.composers.open(draft: draft.id, in: engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    typeIn("More. ", into: desk.shown[0].composer.textView)
    var moves: [[Uuid]] = []
    engine.onLabels = { moves.append($0.flatMap(\.messageIds)) }

    controller.trashThread(nil)
    try await until { desk.composers.windows.isEmpty }
    await desk.session.actions.finish()

    #expect(moves == [[other.id], [draft.id]])
    #expect(engine.draftCalls.contains("trash"))
    let thread = try #require(engine.threadMessages[draft.threadId])
    #expect(thread.allSatisfy { $0.labels.contains(desk.trash.id) })
}

/// One begun here and emptied since, whose text Drafts still shows.
@MainActor
@Test func anEmptiedDraftDeletedFromTheListStaysAway() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    let composer = try desk.begin()
    typeIn("oops", into: composer.composer.textView)
    await composer.keeper.finish()
    engine.draftStates[composer.keeper.id]?.messageId = draft.id
    composer.composer.textView.selectAll(nil)
    composer.composer.textView.delete(nil)

    controller.trashThread(nil)
    try await until { desk.composers.windows.isEmpty }
    await desk.session.actions.finish()

    #expect(engine.threadMessages[draft.threadId] == [])
    #expect(engine.draftStates[composer.keeper.id] == nil)
    #expect(desk.asked.isEmpty)
    #expect(engine.draftCalls.last == "delete emptied", "nothing saves it again")
}

/// Another Mac put it in Trash, and it is deleted for good here with its window open.
@MainActor
@Test func aDraftDeletedForGoodLeavesItsWindowWithItsText() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    desk.composers.open(draft: draft.id, in: engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    let composer = desk.shown[0]
    engine.threadMessages[draft.threadId]![0].labels.append(desk.trash.id)
    desk.events.yield(.viewsChanged([]))
    try await until { composer.keeper.status == .inTrash }
    controller.readerController.reader.open(
        mailboxID: engine.mailbox.id, threadID: draft.threadId, role: .trash)
    controller.window?.makeFirstResponder(controller.readerController.documentView)
    controller.ask = { alert, _, answered in
        answered(.init(rawValue: alert.buttons.last?.tag ?? 0))
    }

    controller.deleteForever(nil)
    await desk.session.actions.finish()
    // As the store says of one that has gone.
    engine.draftStates[composer.keeper.id]?.place = .replaced
    desk.events.yield(.viewsChanged([]))
    try await until { composer.keeper.status == .replaced }

    #expect(engine.deletions == [[draft.id]] && engine.writing == [composer.keeper.id])
    #expect(desk.composers.windows == [composer] && composer.window != nil)
    #expect(composer.composer.isEditable && composer.composer.textView.string == "Hello")
    // It was this Mac that deleted it.
    #expect(!composer.composer.statusLine.stringValue.contains("elsewhere"))
    #expect(!composer.keeper.canBeDeleted)
}

/// Only the text that was saved before can go to Trash. The rest would be lost.
@MainActor
@Test(arguments: [true, false], [true, false])
func deletingADraftWhoseLatestTextIsTooLargeAsks(fromList: Bool, agrees: Bool) async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    desk.composers.open(draft: draft.id, in: engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    let composer = desk.shown[0]
    engine.saveError = .DraftTooLarge
    typeIn("More. ", into: composer.composer.textView)
    desk.answer = .init(rawValue: agrees ? ComposerWindowController.agreed : 0)

    if fromList { controller.trashThread(nil) } else { composer.trashThread(nil) }
    try await until { desk.asked.count == 1 && desk.composers.windows.isEmpty == agrees }
    await desk.session.actions.finish()

    #expect(desk.asked == ["Delete this draft without its latest text?"])
    let isDeleted = engine.threadMessages[draft.threadId]?[0].labels.contains(desk.trash.id)
    #expect(isDeleted == agrees)
    #expect((engine.draftStates[composer.keeper.id] == nil) == agrees)
    if agrees {
        #expect(engine.draftCalls.last == "trash without the latest")
    } else {
        try await until { composer.composer.isEditable }
        #expect(!engine.draftCalls.contains { $0.hasPrefix("trash") || $0 == "discard" })
    }
}

/// Another Mac goes on with the draft while its window asks, or has already as its text is found to
/// be too large. Nothing of this one can go to Trash then.
@MainActor
@Test(arguments: [true, false])
func aDraftReplacedAsItIsDeletedKeepsItsWindow(isAsked: Bool) async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    desk.composers.open(draft: draft.id, in: engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    let composer = desk.shown[0]
    engine.saveError = .DraftTooLarge
    let question = ManualPause()
    composer.ask = { alert, _ in
        desk.asked.append(alert.messageText)
        try? await question.wait()
        return .init(rawValue: ComposerWindowController.agreed)
    }
    typeIn("More. ", into: composer.composer.textView)
    let theirs = {
        engine.takeAnothersText(draft.id)
        return engine.threadMessages[draft.threadId]
    }
    var after: [Message]?
    if !isAsked { after = theirs() }

    composer.trashThread(nil)
    if isAsked {
        try await until { question.count == 1 }
        after = theirs()
        question.end()
    }
    try await until { composer.keeper.status == .tooLarge && composer.composer.isEditable }
    await desk.session.actions.finish()

    #expect(desk.asked.count == (isAsked ? 1 : 0))
    #expect(desk.composers.windows.count == 1)
    #expect(engine.threadMessages[draft.threadId] == after)
    #expect(engine.drafts[composer.keeper.id]?.text.contains("More. ") == true)
    #expect(engine.draftStates[composer.keeper.id] != nil)
    #expect(!engine.draftCalls.contains { $0.hasPrefix("trash") || $0 == "discard" })
}

/// What happens to a draft whose delete waits for an earlier change.
enum Meanwhile: CaseIterable { case nothing, replaced, reopened, edited }

@MainActor
@Test(arguments: Meanwhile.allCases)
func aDeleteThatWaitsLosesOnlyWhatWasAgreedTo(meanwhile: Meanwhile) async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    let mailbox = engine.mailbox.id
    desk.composers.open(draft: draft.id, in: mailbox)
    try await until { desk.shown.count == 1 }
    let id = desk.shown[0].keeper.id
    engine.saveError = .DraftTooLarge
    typeIn("More. ", into: desk.shown[0].composer.textView)
    let gate = ManualPause()
    engine.onFlag = { try? await gate.wait() }
    desk.session.actions.mark(
        .starred, set: true, mailboxID: mailbox, threadID: draft.threadId, undo: nil)
    try await until { gate.count == 1 }
    desk.answer = .init(rawValue: ComposerWindowController.agreed)
    desk.shown[0].trashThread(nil)
    try await until { desk.composers.windows.isEmpty }
    let text = try #require(engine.drafts[id]?.text)

    switch meanwhile {
    case .nothing: break
    case .replaced: engine.takeAnothersText(draft.id)
    case .reopened, .edited:
        desk.composers.open(draft: draft.id, in: mailbox)
        try await until { desk.composers.windows.count == 1 }
        guard meanwhile == .edited else { break }
        typeIn("Even more. ", into: desk.composers.windows[0].composer.textView)
        await desk.composers.windows[0].keeper.finish()
    }
    gate.end()
    await desk.session.actions.finish()

    let labels = try #require(engine.threadMessages[draft.threadId]?[0]).labels
    let hasMoved = meanwhile == .nothing || meanwhile == .reopened
    #expect(labels.contains(desk.trash.id) == hasMoved)
    #expect((engine.draftStates[id] == nil) == hasMoved)
    guard meanwhile != .nothing else { return }
    if meanwhile == .replaced {
        let again = try await engine.openDraft(mailboxId: mailbox, messageId: draft.id)
        #expect(again.id == id && again.content.text == text)
        return
    }
    // What a window has on screen is never taken for safe once the store has let go of it.
    let window = desk.composers.windows[0]
    #expect(window.composer.textView.string.contains("More. "))
    if meanwhile == .reopened { #expect(window.loss == .text) }
}

/// A new one shows nowhere, so there is no Message to move. It mustn't come back at the next
/// launch.
@MainActor
@Test func aNewDraftTooLargeToSaveIsLetGoAsItIsDeleted() async throws {
    let desk = try Desk()
    let controller = try desk.begin()
    desk.engine.saveError = .DraftTooLarge
    typeIn("Hello", into: controller.composer.textView)
    desk.answer = .init(rawValue: ComposerWindowController.agreed)

    controller.trashThread(nil)
    try await until { desk.composers.windows.isEmpty }
    await desk.session.actions.finish()

    #expect(desk.asked == ["Close this draft for good?"])
    #expect(desk.engine.draftStates[controller.keeper.id] == nil)
    #expect(!desk.engine.draftCalls.contains { $0.hasPrefix("trash") })
}

/// What was chosen in the list was for the text it showed, not for another Mac's that came since.
@MainActor
@Test func aDeleteFromTheListLeavesTextThatCameSince() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    let engine = desk.engine
    let gate = ManualPause()
    engine.onFlag = { try? await gate.wait() }
    desk.session.actions.mark(
        .starred, set: true, mailboxID: engine.mailbox.id, threadID: draft.threadId, undo: nil)
    try await until { gate.count == 1 }
    controller.trashThread(nil)

    engine.takeAnothersText(draft.id)
    gate.end()
    await desk.session.actions.finish()

    #expect(engine.threadMessages[draft.threadId]?[0].labels == [desk.drafts.id])
    #expect(controller.window?.undoManager?.undoMenuItemTitle.contains("Delete") != true)

    // Chosen again, it is for what shows now.
    controller.listController.tableView.selectRowIndexes([0], byExtendingSelection: false)
    controller.trashThread(nil)
    await desk.session.actions.finish()
    #expect(engine.threadMessages[draft.threadId]?[0].labels == [desk.drafts.id, desk.trash.id])
}

/// The older text that Drafts has goes too, once the person has agreed to lose the newer.
@MainActor
@Test func deletingADraftWhoseLatestTextCantBeKeptDeletesWhatDraftsHas() async throws {
    let (controller, desk, draft) = try aWindowOnDrafts()
    defer { controller.close() }
    desk.composers.open(draft: draft.id, in: desk.engine.mailbox.id)
    try await until { desk.shown.count == 1 }
    desk.engine.writeError = .Bug(reason: "the disk is full")
    typeIn("More. ", into: desk.shown[0].composer.textView)
    let isDeleted = {
        desk.engine.threadMessages[draft.threadId]?[0].labels.contains(desk.trash.id) == true
    }

    desk.shown[0].trashThread(nil)
    try await until { desk.asked.count == 1 && desk.shown[0].composer.isEditable }
    #expect(!isDeleted())

    desk.answer = .init(rawValue: ComposerWindowController.agreed)
    desk.shown[0].trashThread(nil)
    try await until { desk.composers.windows.isEmpty }
    await desk.session.actions.finish()
    #expect(isDeleted())
}

// MARK: - Layout

/// However long the recipients and however large the text, there is room to write.
@MainActor
@Test(
    arguments: [13, 28] as [CGFloat],
    [NSSize(width: 380, height: 380), .init(width: 2000, height: 1200)])
func thereIsAlwaysRoomToWrite(points: CGFloat, size: NSSize) {
    _ = NSApplication.shared
    let people = (1...60).map { "person\($0)@example.org" }.joined(separator: ", ")
    let composer = ComposerViewController(
        content: DraftContent(
            to: people, cc: people, bcc: people, subject: String(repeating: "long ", count: 80),
            text: "Hello"),
        from: "a.rather.long.name.for.somebody@a-rather-long-domain-name.example.org",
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
