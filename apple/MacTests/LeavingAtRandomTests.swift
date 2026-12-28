import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// A person writes a few drafts and leaves them in every way there is, at random and all at once,
// while the disk and the server fail. Whatever the order: no text goes that nobody agreed to lose,
// every window still open can be typed in unless its sign-in ended, every command works again, and
// nothing is still waiting.
//
// POSTHOUSE_RANDOM_RUNS is how many runs there are, and POSTHOUSE_RANDOM_SEED the first one's seed.
// xcodebuild hands them to the tests with TEST_RUNNER_ before each. A failure names its seed, but
// the same seed can go another way: what a step can do depends on how far the work under way has
// got.

private let environment = ProcessInfo.processInfo.environment
private let firstSeed = environment["POSTHOUSE_RANDOM_SEED"].flatMap(UInt64.init) ?? 1
private let runs = environment["POSTHOUSE_RANDOM_RUNS"].flatMap(Int.init)

@MainActor
@Test func leavingAtRandomLosesNothingAndEndsEverything() async throws {
    for seed in firstSeed..<firstSeed + UInt64(runs ?? 8) {
        guard try await Leaver(seed: seed).run() else { return }
    }
}

/// With AppKit's own windows and questions, which are slower.
@MainActor
@Test(.enabled(if: windowsMayShow))
func leavingRealWindowsAtRandomLosesNothing() async throws {
    for seed in firstSeed..<firstSeed + UInt64(runs.map { max($0 / 10, 1) } ?? 1) {
        guard try await Leaver(seed: seed, isReal: true).run() else { return }
    }
}

/// The same numbers each time for a seed.
private struct Dice: RandomNumberGenerator {
    var state: UInt64
    mutating func next() -> UInt64 {
        state &+= 0x9E37_79B9_7F4A_7C15
        var z = state
        z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
        z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
        return z ^ (z >> 31)
    }
}

/// Holds up the engine's work while it is on.
private final class Slowness: @unchecked Sendable {
    private let lock = NSLock()
    private var _isOn = false
    private var waiting: [CheckedContinuation<Void, Never>] = []
    var isOn: Bool {
        get { lock.withLock { _isOn } }
        set {
            lock.withLock { _isOn = newValue }
            if !newValue { end() }
        }
    }

    func wait() async {
        await withCheckedContinuation { continuation in
            // Asked under the lock, or it could begin to wait just after the last wait was ended.
            let waits = lock.withLock {
                if _isOn { waiting.append(continuation) }
                return _isOn
            }
            if !waits { continuation.resume() }
        }
    }

    /// Ends each wait so far.
    func end() {
        let all = lock.withLock {
            defer { waiting = [] }
            return waiting
        }
        for continuation in all { continuation.resume() }
    }
}

/// One run: a person at the windows, and what they have a right to expect of them.
@MainActor
private final class Leaver {
    /// A draft's window, and what is known of it.
    @MainActor
    private final class Draft {
        let controller: ComposerWindowController
        /// The sign-in it was begun with.
        let engine: FakeEngine
        /// The text that the person agreed to lose, for as long as that attempt lasts.
        var agreed: String?
        var hasClosed = false
        init(_ controller: ComposerWindowController, _ engine: FakeEngine) {
            (self.controller, self.engine) = (controller, engine)
        }
        var view: NSTextView { controller.composer.textView }
        var hasEnded: Bool { controller.keeper.status == .ended }
    }

    private let seed: UInt64
    private var dice: Dice
    private let office: Office
    private let slow = Slowness()
    private let (keep, save) = (ManualPause(), ManualPause())
    private var drafts: [Draft] = []
    private var closes: [Work<Bool>] = []
    private var signOuts: [Work<Void>] = []
    private var quit: Work<Bool>?
    /// The one whose sign-in the server has ended, which the session may not have heard yet.
    private var ending: FakeEngine?
    private var hasStopped = false
    /// The person agreed to sign out and lose what hasn't reached the server, having been told that
    /// something hadn't.
    private var agreedToSignOut = false
    private var steps: [String] = []
    private var failure: String?
    private var observer: (any NSObjectProtocol)?

    init(seed: UInt64, isReal: Bool = false) throws {
        self.seed = seed
        dice = Dice(state: seed)
        office = try Office(
            isReal: isReal,
            pauses: .init(
                keep: { [keep] in try await keep.wait() },
                save: { [save] _ in try await save.wait() }
            ))
        setUp(office.engine)
        office.onShow = { [weak self] in self?.wasShown($0) }
        office.onAsk = { [weak self] window in
            guard let self,
                drafts.contains(where: { $0.controller.window === window && $0.hasClosed })
            else { return }
            fail("a window that has closed was asked about")
        }
        observer = NotificationCenter.default.addObserver(
            forName: NSWindow.willCloseNotification, object: nil, queue: nil
        ) { [weak self] notification in
            let window = notification.object as? NSWindow
            MainActor.assumeIsolated { self?.willClose(window) }
        }
    }

    private func setUp(_ engine: FakeEngine) {
        engine.countsDrafts = true
        engine.savesReachServer = chance(60)
        engine.onWrite = { [slow] in await slow.wait() }
        engine.onSave = { [slow] in await slow.wait() }
        // The last saves take a moment, in which the server can end the sign-in.
        engine.onFinishSaves = { [slow] in
            try? await Task.sleep(for: .milliseconds(3))
            await slow.wait()
        }
        // Stopping waits for the delete that goes with a sign-in's end, and what the app is told
        // then.
        engine.onStop = { [weak self, slow] in
            try? await Task.sleep(for: .milliseconds(3))
            await slow.wait()
            await self?.engineHasStopped()
        }
        engine.onSignOut = { [slow] in await slow.wait() }
    }

    private func engineHasStopped() {
        sayWhatEnded()
        hasStopped = true
    }

    /// The server ends the sign-in, and the store closes at once. Nothing does once the engine has
    /// stopped.
    private func endSignIn() {
        guard !hasStopped, let engine else { return }
        steps.append("sign-in ends")
        ending = engine
        engine.isStoreClosed = true
    }

    /// The engine tells the app that the sign-in is over, some time after its store closed.
    private func sayWhatEnded() {
        guard let ending, engine === ending else { return }
        office.endSignIn()
    }

    private func fail(_ what: String) {
        if failure == nil { failure = what }
    }

    private func pick<T>(_ all: [T]) -> T? { all.randomElement(using: &dice) }
    private func chance(_ percent: Int) -> Bool { Int.random(in: 0..<100, using: &dice) < percent }

    private var open: [Draft] { drafts.filter { !$0.hasClosed } }
    private var engine: FakeEngine? { office.session.engine as? FakeEngine }
    private var hasQuit: Bool { quit?.result == true }

    // MARK: What must hold

    private func wasShown(_ controller: ComposerWindowController) {
        if let draft = drafts.first(where: { $0.controller === controller }) {
            if draft.hasClosed { fail("a window that has closed was shown again") }
        } else {
            drafts.append(Draft(controller, office.engine))
        }
    }

    private func willClose(_ window: NSWindow?) {
        guard let draft = drafts.first(where: { $0.controller.window === window }) else { return }
        if !isSafe(draft) { fail("closing lost “\(draft.view.string)”") }
        draft.hasClosed = true
    }

    /// Whether the text on screen may go: it can be had again, or the person agreed to lose it.
    private func isSafe(_ draft: Draft) -> Bool {
        let text = draft.view.string
        if text.isEmpty || draft.agreed == text { return true }
        let id = draft.controller.keeper.id
        guard draft.engine.drafts[id]?.text == text, let state = draft.engine.draftStates[id]
        else { return false }
        if state.place == .server || agreedToSignOut { return true }
        return state.isListed && engine === draft.engine && !draft.engine.isStoreClosed
    }

    /// Agreeing is for one attempt, which is over once the text can be changed.
    private func forgetWhatIsOver() {
        let isIdle = closes.allSatisfy(\.isDone) && signOuts.allSatisfy(\.isDone) && quit == nil
        for draft in drafts where draft.controller.composer.isEditable || isIdle {
            draft.agreed = nil
        }
        if signOuts.allSatisfy(\.isDone) { agreedToSignOut = false }
        if quit?.result == false { quit = nil }
    }

    // MARK: What the person and the world do

    private func answer(_ question: Office.Question, _ agrees: Bool) {
        if agrees {
            if let draft = drafts.first(where: { $0.controller.window === question.window }) {
                draft.agreed = draft.view.string
            } else if question.yes != nil, !question.isPlain {
                agreedToSignOut = true
            }
        }
        office.answer(question, agrees)
    }

    private func isAsked(_ draft: Draft) -> Bool {
        office.questions.contains { $0.window === draft.controller.window }
    }

    private func close(_ draft: Draft) {
        // Its own button does nothing under a question.
        guard !isAsked(draft) else { return }
        closes.append(Work { await draft.controller.finishAndClose() })
    }

    /// AppKit refuses while a question is up, and doesn't ask twice.
    private func beginToQuit() {
        guard quit == nil, office.questions.isEmpty else { return }
        quit = Work { [office] in await office.leaving.quit() }
    }

    private func beginToSignOut() {
        guard office.session.canSignOut else { return }
        signOuts.append(Work { [office] in await office.leaving.signOut() })
    }

    private func serverAnswers() {
        guard let engine, engine.signOutCalls > 0, office.session.isSigningOut else { return }
        office.endSignIn(.signedOut)
    }

    private func serverTakesWhatWaits() {
        for (id, state) in office.engine.draftStates where state.place == .waiting {
            office.engine.draftStates[id]?.place = .server
        }
        office.events.yield(.viewsChanged([office.engine.inbox]))
    }

    private func signInAgain() async throws {
        guard office.session.engine == nil, case .signedOut = office.session.state else { return }
        try await office.signInAgain { [weak self] in self?.setUp($0) }
    }

    private func step() async throws {
        let editable = open.filter { $0.controller.composer.isEditable }
        let engine = office.engine
        // The rarest moments, and ones that lose text if nobody looks again.
        let isLeaving = quit?.isDone == false || !signOuts.allSatisfy(\.isDone)
        if isLeaving, chance(20) { return endSignIn() }
        switch Int.random(in: 0..<105, using: &dice) {
        case ..<8:
            guard open.count < 3, office.composers.canCompose(in: nil) else { return }
            steps.append("begin")
            office.composers.newMessage(in: nil)
        case ..<26:
            guard let draft = pick(editable) else { return }
            steps.append("type")
            typeIn(pick(["a", "b", "c "]) ?? "", into: draft.view)
        case ..<32:
            guard let draft = pick(editable) else { return }
            steps.append("compose")
            composeWord("にほ", in: draft.view)
        case ..<35:
            guard let draft = pick(editable) else { return }
            steps.append("undo")
            draft.view.unmarkText()
            draft.view.undoManager?.undo()
        case ..<44:
            guard let draft = pick(open) else { return }
            steps.append("close")
            close(draft)
        case ..<46:
            // A question takes the keyboard and the menus from its window.
            guard let draft = pick(open), !isAsked(draft) else { return }
            steps.append("delete")
            let item = NSMenuItem(
                title: "", action: #selector(ComposerWindowController.trashThread(_:)),
                keyEquivalent: "")
            guard draft.controller.validateMenuItem(item) else { return }
            draft.controller.trashThread(nil)
            // Joins the close that begins, to know when it ends.
            close(draft)
        case ..<51:
            steps.append("quit")
            beginToQuit()
        case ..<57:
            steps.append("sign out")
            beginToSignOut()
        case ..<59:
            endSignIn()
        case ..<61:
            steps.append("app hears")
            sayWhatEnded()
        case ..<65:
            steps.append("sign in")
            try await signInAgain()
        case ..<69:
            steps.append("disk")
            engine.writeError = engine.writeError == nil ? .Bug(reason: "the disk is full") : nil
        case ..<72:
            steps.append("save")
            engine.saveError = pick([nil, .DraftTooLarge, .NotFound, .Bug(reason: "busy")])!
        case ..<74:
            steps.append("states")
            engine.failDraftStates.toggle()
        case ..<76:
            steps.append("offline")
            engine.savesReachServer.toggle()
            engine.signOutError = chance(50) ? .Offline : nil
        case ..<79:
            steps.append("slow")
            slow.isOn.toggle()
        case ..<82:
            steps.append("slow ends")
            slow.end()
        case ..<85:
            steps.append("pauses end")
            keep.end()
            if chance(50) { save.end() }
        case ..<87:
            steps.append("server")
            serverTakesWhatWaits()
        case ..<90:
            steps.append("server answers")
            serverAnswers()
        case ..<96:
            guard let draft = pick(open) else { return }
            steps.append("⌘S")
            draft.controller.saveDraft(nil)
        default:
            guard let question = pick(office.questions) else { return }
            let agrees = chance(60)
            steps.append(agrees ? "yes" : "no")
            answer(question, agrees)
        }
    }

    /// Lets what is under way go on, for a moment that differs each time.
    private func pass() async throws {
        for _ in 0..<Int.random(in: 0...4, using: &dice) { await Task.yield() }
        if chance(40) { try await Task.sleep(for: .milliseconds(1)) }
    }

    // MARK: The run

    /// Returns whether all was well.
    func run() async throws -> Bool {
        defer { cleanUp() }
        for _ in 0..<Int.random(in: 10...70, using: &dice) {
            forgetWhatIsOver()
            try await step()
            try await pass()
            if hasQuit || failure != nil { break }
        }
        if failure == nil { try await end() }
        guard let failure else { return true }
        Issue.record("seed \(seed): \(failure), after \(steps.joined(separator: ", "))")
        return false
    }

    /// Answers whatever is asked until `isDone`. Returns false if it never is.
    private func settle(
        _ agrees: () -> Bool, until isDone: () -> Bool
    ) async throws -> Bool {
        let deadline = ContinuousClock.now + .seconds(10)
        while !isDone() {
            guard ContinuousClock.now < deadline, failure == nil else { return false }
            if let question = office.questions.first { answer(question, agrees()) }
            sayWhatEnded()
            serverAnswers()
            try await Task.sleep(for: .milliseconds(1))
        }
        return true
    }

    private var isIdle: Bool {
        closes.allSatisfy(\.isDone) && signOuts.allSatisfy(\.isDone) && quit?.isDone != false
            && office.questions.isEmpty && !office.session.isSigningOut
    }

    private func end() async throws {
        slow.isOn = false
        let hasHeard = { self.engine == nil || self.engine !== self.ending }
        guard try await settle({ self.chance(50) }, until: { isIdle && hasHeard() }) else {
            return fail("something is still waiting")
        }
        if hasQuit {
            for draft in open where !isSafe(draft) { fail("quitting lost “\(draft.view.string)”") }
            return
        }
        forgetWhatIsOver()
        // A window hears a moment later that its sign-in has ended.
        try await until { self.open.allSatisfy { $0.hasEnded == ($0.engine !== self.engine) } }
        for draft in open {
            guard draft.controller.composer.isEditable != draft.hasEnded else {
                return fail("a window \(draft.hasEnded ? "takes" : "takes no") text")
            }
        }
        try await useEveryCommand()
    }

    /// Everything works again, whatever came before.
    private func useEveryCommand() async throws {
        steps.append("then every command")
        try await signInAgain()
        try await until { self.office.windows.main != nil }
        office.engine.writeError = nil
        office.engine.failDraftStates = false
        office.engine.signOutError = nil
        guard office.session.canSignOut, office.composers.canCompose(in: nil) else {
            return fail("a command is off")
        }
        // Each is asked about, and answered with a no.
        office.composers.newMessage(in: nil)
        guard let draft = drafts.last else { return fail("no window opened") }
        beginToSignOut()
        try await until { !self.office.questions.isEmpty }
        guard try await settle({ false }, until: { isIdle }) else { return fail("sign-out hangs") }
        office.engine.writeError = .Bug(reason: "the disk is full")
        typeIn("last", into: draft.view)
        guard draft.view.string == "last" else { return fail("nothing can be typed") }
        beginToQuit()
        guard try await settle({ false }, until: { isIdle }), quit?.result == false else {
            return fail("quitting neither asks nor ends")
        }
        forgetWhatIsOver()
        for draft in open {
            close(draft)
            guard try await settle({ true }, until: { isIdle }), draft.hasClosed else {
                return fail("a window won’t close")
            }
        }
        beginToSignOut()
        guard try await settle({ true }, until: { isIdle && self.office.session.engine == nil })
        else { return fail("signing out doesn’t") }
    }

    private func cleanUp() {
        observer.map(NotificationCenter.default.removeObserver)
        slow.isOn = false
        keep.end()
        save.end()
        for draft in open { draft.controller.window?.closeWithItsSheets() }
        for window in [office.windows.main, office.windows.small] {
            window?.window?.closeWithItsSheets()
        }
    }
}
