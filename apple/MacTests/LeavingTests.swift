import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// How the app's windows end: closing, quitting, signing out, and a sign-in that ends by itself.

/// Whether windows may show, as in a Tart guest (bin/test-mac-vm), which is told where its
/// snapshots are. Nowhere else, since that would be on somebody's screen.
let windowsMayShow = ProcessInfo.processInfo.environment["POSTHOUSE_SNAPSHOTS"] != nil

/// The whole app but its menus and AppKit's part in quitting, signed in to a Mailbox with Drafts.
@MainActor
final class Office {
    let session: Session
    private(set) var engine: FakeEngine
    private(set) var events: AsyncStream<EngineEvent>.Continuation
    let engines = FakeEngines()
    let windows: AppWindows
    private let isReal: Bool
    /// Each window shown or brought forward.
    var shown: [NSWindowController] = []
    /// The questions up, but for real ones.
    private var pretend: [Question] = []
    /// The title of each question asked.
    var asked: [String] = []
    /// Runs as something is asked of a window, but for real questions.
    var onAsk: (NSWindow) -> Void = { _ in }
    /// Runs as a draft's window is shown.
    var onShow: (ComposerWindowController) -> Void = { _ in }

    var composers: Composers { windows.composers }
    var leaving: Leaving { windows.leaving }

    /// `isReal` has AppKit show the windows and the questions.
    init(isReal: Bool = false, pauses: DraftKeeper.Pauses = DraftKeeper.Pauses()) throws {
        _ = NSApplication.shared
        self.isReal = isReal
        (session, engine, events) = try aSignedInSession(engines: engines)
        windows = AppWindows(session: session, device: NewDevice(name: "Mac", platform: .mac))
        composers.pauses = pauses
        leaving.patience = .zero
        engine.moreLabels = Self.labels
        let show = windows.show
        windows.show = { [weak self] in
            self?.shown.append($0)
            if isReal { show($0) }
        }
        composers.show = { [weak self] in
            self?.shown.append($0)
            self?.onShow($0)
            if isReal { show($0) }
        }
        if !isReal {
            windows.ask = { [weak self] in await self?.ask($0, on: $1) ?? .stop }
            composers.ask = { [weak self] in await self?.ask($0, on: $1) ?? .stop }
        }
        windows.showForState()
    }

    static let labels = [aLabel("Drafts", .drafts), aLabel("Trash", .trash)]

    func begin() throws -> ComposerWindowController {
        composers.newMessage(in: nil)
        return try #require(composers.windows.last)
    }

    /// Begins a draft with this in it, that can't be kept.
    func beginUnkept(_ text: String = "Hello") throws -> ComposerWindowController {
        engine.writeError = .Bug(reason: "the disk is full")
        let controller = try begin()
        typeIn(text, into: controller.composer.textView)
        return controller
    }

    /// The server ends the sign-in, or answers that the person has signed out.
    func endSignIn(_ reason: SignedOutReason = .deviceRevoked(lost: nil)) {
        engine.isStoreClosed = true
        events.yield(.signedOut(reason))
    }

    func signInAgain(setUp: @escaping (FakeEngine) -> Void = { _ in }) async throws {
        engines.onMake = {
            $0.moreLabels = Office.labels
            setUp($0)
        }
        try await session.signIn(
            with: TokenPair(
                deviceId: UUID(), accessToken: "made-up", accessExpiresAt: "2026-12-05T12:00:00Z",
                refreshToken: "made-up", refreshExpiresAt: "2027-01-05T12:00:00Z"))
        let opened = try #require(engines.opened)
        (engine, events) = (opened.engine, opened.events)
    }

    // MARK: Questions

    @MainActor
    final class Question {
        let window: NSWindow
        fileprivate var answered: CheckedContinuation<NSApplication.ModalResponse, Never>?
        /// What agreeing answers, or nil if there is nothing to agree to.
        let yes: Int?
        /// Whether it is the plain one about signing out, which says that nothing would be lost.
        let isPlain: Bool
        fileprivate init(_ window: NSWindow, says texts: [String], yes: Int?) {
            (self.window, self.yes) = (window, yes)
            isPlain = texts.contains(SignOutAlert.make(unsent: 0).messageText)
        }
    }

    /// As a sheet does: closing its window ends it, which `closeWithItsSheets` sees to.
    private func ask(_ alert: NSAlert, on window: NSWindow) async -> NSApplication.ModalResponse {
        asked.append(alert.messageText)
        onAsk(window)
        let question = Question(
            window, says: [alert.messageText], yes: alert.buttons.map(\.tag).first { $0 == 1 })
        pretend.append(question)
        let closing = NotificationCenter.default.addObserver(
            forName: NSWindow.willCloseNotification, object: window, queue: nil
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.end(question, with: .stop) }
        }
        defer { NotificationCenter.default.removeObserver(closing) }
        return await withCheckedContinuation { question.answered = $0 }
    }

    private func end(_ question: Question, with response: NSApplication.ModalResponse) {
        pretend.removeAll { $0 === question }
        question.answered?.resume(returning: response)
        question.answered = nil
    }

    /// The questions up, real ones too.
    var questions: [Question] {
        guard isReal else { return pretend }
        let open = composers.windows.map(\.window) + [windows.main?.window]
        return open.compactMap { $0 }.filter { $0.attachedSheet != nil }.map {
            Question(
                $0, says: parts(of: $0.attachedSheet, NSTextField.self).map(\.stringValue),
                yes: button(agreeing: true, on: $0)?.tag)
        }
    }

    func answer(_ question: Question, _ agrees: Bool) {
        if isReal {
            button(agreeing: agrees && question.yes != nil, on: question.window)?.performClick(nil)
        } else {
            end(question, with: agrees ? .init(rawValue: question.yes ?? 0) : .cancel)
        }
    }

    /// Answers the first question up, once there is one.
    func answer(_ agrees: Bool) async throws {
        try await until { !questions.isEmpty }
        answer(try #require(questions.first), agrees)
    }
}

/// Types into a view as the keyboard does.
@MainActor
func typeIn(_ text: String, into view: NSTextView) {
    view.insertText(text, replacementRange: NSRange(location: NSNotFound, length: 0))
}

/// Shows a word that an input method is part-way through.
@MainActor
func composeWord(_ word: String, in view: NSTextView) {
    view.setMarkedText(
        word, selectedRange: NSRange(location: (word as NSString).length, length: 0),
        replacementRange: NSRange(location: NSNotFound, length: 0))
}

/// Work under way, which a test can wait for without waiting for ever.
@MainActor
final class Work<Result> {
    private(set) var result: Result?
    init(_ work: @escaping @MainActor () async -> Result) {
        Task { result = await work() }
    }
    var isDone: Bool { result != nil }

    func end(sourceLocation: SourceLocation = #_sourceLocation) async throws -> Result {
        try await until(sourceLocation: sourceLocation) { isDone }
        return try #require(result, "still waiting", sourceLocation: sourceLocation)
    }
}

// MARK: - Real questions

/// The button of a question AppKit shows on the window.
@MainActor
private func button(agreeing: Bool, on window: NSWindow) -> NSButton? {
    parts(of: window.attachedSheet, NSButton.self)
        .first { ($0.tag == ComposerWindowController.agreed) == agreeing }
}

/// The views of a kind in a window.
@MainActor
private func parts<Part: NSView>(of window: NSWindow?, _ kind: Part.Type) -> [Part] {
    func parts(in view: NSView) -> [Part] {
        (view as? Part).map { [$0] } ?? view.subviews.flatMap(parts)
    }
    return window?.contentView.map(parts) ?? []
}

@MainActor
@Test(.enabled(if: windowsMayShow), arguments: [true, false])
func aRealQuestionAboutADraftHasAnAnswer(agrees: Bool) async throws {
    let office = try Office(isReal: true)
    let controller = try office.beginUnkept()
    let window = try #require(controller.window)
    let closing = Work { await controller.finishAndClose() }
    try await until { window.attachedSheet != nil }

    try #require(button(agreeing: agrees, on: window)).performClick(nil)

    #expect(try await closing.end() == agrees)
    #expect(office.composers.windows.isEmpty == agrees)
    #expect(window.isVisible != agrees)
    office.windows.main?.close()
    window.close()
}

/// The server ends the sign-in while the person is asked whether to sign out. AppKit never answers
/// for a sheet whose window has closed.
@MainActor
@Test(.enabled(if: windowsMayShow))
func signOutWorksAgainAfterItsQuestionGoesWithTheMainWindow() async throws {
    let office = try Office(isReal: true)
    let main = try #require(office.windows.main?.window)
    let signingOut = Work { await office.leaving.signOut() }
    try await until { main.attachedSheet != nil }

    office.endSignIn()
    _ = try await signingOut.end()
    #expect(!main.isVisible)

    try await office.signInAgain()
    try await until { office.windows.main != nil }
    let again = Work { await office.leaving.signOut() }
    let next = try #require(office.windows.main?.window)
    try await until { next.attachedSheet != nil }
    try #require(button(agreeing: false, on: next)).performClick(nil)
    _ = try await again.end()
    next.close()
}

/// Signing out closes the window that a quit is asking about.
@MainActor
@Test(.enabled(if: windowsMayShow))
func aQuestionGoesWithTheDraftThatSigningOutCloses() async throws {
    let office = try Office(isReal: true)
    office.engine.saveError = .DraftTooLarge
    let controller = try office.begin()
    typeIn("Hello", into: controller.composer.textView)
    let quitting = Work { await office.leaving.quit() }
    try await until { controller.window?.attachedSheet != nil }

    let signingOut = Work { await office.leaving.signOut() }
    let main = try #require(office.windows.main?.window)
    try await until { main.attachedSheet != nil }
    try #require(button(agreeing: true, on: main)).performClick(nil)
    try await until { office.engine.signOutCalls == 1 }
    office.endSignIn(.signedOut)

    _ = try await signingOut.end()
    #expect(try await quitting.end(), "nothing is left to ask about")
    #expect(office.composers.windows.isEmpty)
    office.windows.small?.close()
}

/// With its window closed or in the Dock, the question brings it back.
@MainActor
@Test(.enabled(if: windowsMayShow), arguments: [true, false])
func signingOutAsksWhereItCanBeSeen(isMinimised: Bool) async throws {
    let office = try Office(isReal: true)
    let main = try #require(office.windows.main?.window)
    if isMinimised { main.miniaturize(nil) } else { main.close() }
    try await until { !main.isVisible }

    let signingOut = Work { await office.leaving.signOut() }
    try await until { main.attachedSheet?.isVisible == true }
    #expect(main.isVisible && !main.isMiniaturized)
    try #require(button(agreeing: false, on: main)).performClick(nil)
    _ = try await signingOut.end()
    main.close()
}

// MARK: - What is asked about

@MainActor
@Test func aDraftThatHasClosedIsNotAskedAbout() async throws {
    let office = try Office()
    let (first, second) = (try office.beginUnkept("one"), try office.beginUnkept("two"))
    let quitting = Work { await office.leaving.quit() }
    try await until { office.questions.count == 1 }
    #expect(office.questions[0].window === first.window)

    let closing = Work { await second.finishAndClose() }
    try await until { office.questions.count == 2 }
    office.answer(office.questions[1], true)
    #expect(try await closing.end())
    office.shown = []
    try await office.answer(true)

    #expect(try await quitting.end())
    #expect(office.asked.count == 2)
    #expect(office.shown.isEmpty, "it isn't shown again")
}

/// The sign-in ends just before the window goes, with the last save still on its way. The app hears
/// of that only once the engine has deleted its data.
@MainActor
@Test func aWindowStaysIfItWouldLoseTextAfterAll() async throws {
    let office = try Office()
    office.engine.savesReachServer = false
    let controller = try office.begin()
    typeIn("Hello", into: controller.composer.textView)

    let closing = Work {
        await controller.finishAndClose { office.engine.isStoreClosed = true }
    }

    #expect(try await !closing.end())
    #expect(office.composers.windows.count == 1)
    let again = Work { await controller.finishAndClose() }
    try await office.answer(true)
    #expect(try await again.end(), "it can be closed again")
}

@MainActor
@Test func closingAsksOnceTheStoreHasGoneWithTheSignIn() async throws {
    let office = try Office()
    office.engine.savesReachServer = false
    let controller = try office.begin()
    typeIn("Hello", into: controller.composer.textView)
    await controller.keeper.finish()
    #expect(controller.loss == .nothing)
    office.engine.isStoreClosed = true

    let closing = Work { await controller.finishAndClose() }
    try await office.answer(false)

    #expect(try await !closing.end())
    #expect(!controller.composer.isEditable)
    #expect(controller.composer.textView.string == "Hello")
}

/// The engine stops only once it has deleted its data, which goes with a sign-in that ends
/// meanwhile. The app can hear of that before the engine has stopped, or after.
@MainActor
@Test(arguments: [true, false], [true, false])
func aSignInThatEndsAsTheEngineStopsIsAskedAbout(isHeardFirst: Bool, agrees: Bool) async throws {
    let office = try Office()
    office.engine.savesReachServer = false
    let controller = try office.begin()
    typeIn("Hello", into: controller.composer.textView)
    let stop = ManualPause()
    office.engine.onStop = { try? await stop.wait() }
    let quitting = Work { await office.leaving.quit() }
    try await until { stop.count == 1 }
    #expect(office.asked.isEmpty)

    if isHeardFirst {
        office.endSignIn()
        try await until { office.session.engine == nil }
    } else {
        office.engine.isStoreClosed = true
    }
    stop.end()
    try await office.answer(agrees)

    #expect(try await quitting.end() == agrees)
    #expect(controller.composer.textView.string == "Hello")
    guard !agrees else { return }
    office.endSignIn()
    try await until { office.windows.small != nil }
    try await office.signInAgain()
    #expect(office.composers.canCompose(in: nil), "drafts open again")
    #expect(!office.leaving.isQuitting)
}

/// All that a quit held is let go, whoever was asked before the person said no.
@MainActor
@Test func aQuitGivenUpLetsWritingGoOn() async throws {
    let office = try Office()
    let drafts = [try office.beginUnkept("one"), try office.beginUnkept("two")]
    let quitting = Work { await office.leaving.quit() }
    try await office.answer(true)
    try await until { office.asked.count == 2 }
    #expect(drafts.allSatisfy { !$0.composer.isEditable })
    try await office.answer(false)

    #expect(try await !quitting.end())
    #expect(drafts.allSatisfy { $0.composer.isEditable })
    #expect(!office.leaving.isQuitting)
    #expect(office.composers.canCompose(in: nil))
}

/// The last saves take a few seconds, in which another draft can be begun, or the sign-in can end.
@MainActor
@Test(arguments: [true, false])
func whatHappensAsTheLastSavesGoIsAskedAbout(signInEnds: Bool) async throws {
    let office = try Office()
    let first = try office.begin()
    office.engine.savesReachServer = false
    typeIn("one", into: first.composer.textView)
    let saves = ManualPause()
    office.engine.onFinishSaves = { try? await saves.wait() }
    let quitting = Work { await office.leaving.quit() }
    try await until { saves.count == 1 }
    #expect(office.asked.isEmpty)

    if signInEnds {
        office.endSignIn()
        try await until { first.keeper.status == .ended }
    } else {
        _ = try office.beginUnkept("two")
    }
    saves.end()
    try await office.answer(false)

    #expect(try await !quitting.end())
}

@MainActor
@Test func noDraftOpensOnceTheAppIsToQuit() async throws {
    let office = try Office()
    let stop = ManualPause()
    office.engine.onStop = { try? await stop.wait() }
    let quitting = Work { await office.leaving.quit() }
    try await until { stop.count == 1 }

    #expect(!office.composers.canCompose(in: nil))
    stop.end()
    #expect(try await quitting.end())
}

/// AppKit ends the app at once if it is told to quit while it waits to hear whether it may.
@MainActor
@Test func aQuitButtonDoesNothingDuringAQuit() async throws {
    let office = try Office()
    var quits = 0
    office.windows.terminate = { quits += 1 }
    _ = try office.beginUnkept()
    let quitting = Work { await office.leaving.quit() }
    try await until { office.questions.count == 1 }
    office.windows.quit()
    #expect(quits == 0)
    try await office.answer(false)
    _ = try await quitting.end()
    office.windows.quit()
    #expect(quits == 1)
}

/// AppKit takes the word as it shows once nothing can be typed.
@MainActor
@Test func aHalfComposedWordOutlivesTheSignIn() async throws {
    let office = try Office()
    let controller = try office.begin()
    let view = controller.composer.textView
    typeIn("Hello ", into: view)
    await controller.keeper.finish()
    composeWord("にほん", in: view)

    office.endSignIn()
    try await until { controller.keeper.status == .ended }
    let closing = Work { await controller.finishAndClose() }
    try await office.answer(false)

    #expect(try await !closing.end())
    #expect(view.string == "Hello にほん")
}

/// An undo while nothing can be typed would change nothing, and couldn't be done again after.
@MainActor
@Test func undoWaitsWhileADraftIsHeld() throws {
    let office = try Office()
    let controller = try office.begin()
    let view = controller.composer.textView
    let window = try #require(controller.window)
    let undo = NSMenuItem(title: "Undo", action: Selector(("undo:")), keyEquivalent: "z")
    window.makeFirstResponder(view)
    typeIn("Hello", into: view)
    #expect(window.validateMenuItem(undo))
    controller.hold()
    #expect(!window.validateMenuItem(undo))
    controller.release()
    #expect(window.validateMenuItem(undo))
}

/// The server has ended the sign-in, and the store closes as the last save is on its way. The app
/// hears of that only later, and until then nothing seems to be unsent.
@MainActor
@Test(arguments: [true, false])
func signingOutAsksAboutTextOnceTheStoreHasGone(agrees: Bool) async throws {
    let office = try Office()
    let engine = office.engine
    engine.countsDrafts = true
    engine.savesReachServer = false
    engine.onFinishSaves = { engine.isStoreClosed = true }
    let controller = try office.begin()
    typeIn("Hello", into: controller.composer.textView)

    let signingOut = Work { await office.leaving.signOut() }
    try await until { !office.questions.isEmpty }
    #expect(office.asked == ["Close this draft without saving it?"])
    office.answer(try #require(office.questions.first), agrees)
    if agrees {
        try await office.answer(true)
        try await until { engine.signOutCalls == 1 }
        office.endSignIn()
    }
    _ = try await signingOut.end()

    #expect(office.composers.windows.isEmpty == agrees)
    #expect(controller.composer.textView.string == "Hello")
}

/// The server rejects the save of one draft while another, which the person agreed to lose, is
/// being forgotten.
@MainActor
@Test func quittingForgetsOnlyWhatWasAgreedTo() async throws {
    let office = try Office()
    let engine = office.engine
    engine.savesReachServer = false
    let (lost, other) = (try office.begin(), try office.begin())
    engine.saveErrors[lost.keeper.id] = .DraftTooLarge
    typeIn("too long", into: lost.composer.textView)
    typeIn("Hello", into: other.composer.textView)
    let id = other.keeper.id
    engine.onDiscard = {
        engine.draftStates[id]?.place = .here
        engine.draftStates[id]?.isListed = false
    }

    let quitting = Work { await office.leaving.quit() }
    try await office.answer(true)

    #expect(try await quitting.end())
    #expect(office.asked == ["Close this draft for good?"])
    #expect(engine.draftStates[lost.keeper.id] == nil)
    #expect(engine.draftStates[id]?.place == .here, "it opens again at the next launch")
}

// MARK: - The window for the session's state

/// As by a click in the Dock, while the person writes a draft and the mail is minimised.
@MainActor
@Test(.enabled(if: windowsMayShow))
func reopeningLeavesTheMailInTheDock() async throws {
    let office = try Office(isReal: true)
    let main = try #require(office.windows.main?.window)
    let draft = try #require(office.begin().window)
    main.miniaturize(nil)
    try await until { main.isMiniaturized }

    office.windows.reopen()
    #expect(main.isMiniaturized)
    main.close()
    try await until { !main.isMiniaturized }
    office.windows.reopen()
    #expect(main.isVisible)
    main.close()
    draft.close()
}

@MainActor
@Test func signInComesBackWhileADraftIsOpen() async throws {
    let office = try Office()
    let controller = try office.beginUnkept()
    #expect(office.shown.first === office.windows.main)
    office.endSignIn()
    try await until { office.windows.small != nil }
    #expect(office.windows.main == nil)
    let signIn = try #require(office.windows.small)
    signIn.close()
    office.shown = []

    office.windows.reopen()
    #expect(office.shown.count == 1 && office.shown.first === signIn)

    try await office.signInAgain()
    try await until { office.windows.main != nil }
    #expect(office.windows.small == nil)
    #expect(office.shown.last === office.windows.main)
    #expect(office.composers.windows.contains { $0 === controller })
}
