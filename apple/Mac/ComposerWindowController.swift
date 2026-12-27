import AppKit
import PosthouseShared

/// The window a draft is written in.
@MainActor
final class ComposerWindowController: NSWindowController, NSWindowDelegate, NSMenuItemValidation,
    NSToolbarDelegate, NSToolbarItemValidation
{
    let keeper: DraftKeeper
    let composer: ComposerViewController
    /// Called once it has closed.
    var onClose: () -> Void = {}
    var onNewMessage: () -> Void = {}
    /// Deletes the draft's Message, as deleting it from the list does.
    var onDelete: () -> Void = {}
    /// Asks on the window, and hands over the answer. Tests give one. Without `@MainActor`, it
    /// would ask off the main thread, which AppKit ends the app for.
    var ask: @MainActor (NSAlert, NSWindow) async -> NSApplication.ModalResponse = {
        await $0.ask(on: $1)
    }
    /// How many attempts to close it, quit or sign out are under way. Nothing can be typed
    /// meanwhile, so that what each finds is still so as it ends.
    private var holds = 0 { didSet { showEditable() } }
    private var closing: Task<Bool, Never>?
    private var hasClosed = false
    /// The one question up, whose answer is for everyone who asks meanwhile.
    private var question: Task<Bool, Never>?
    /// Whether the person has said that it goes with no subject, so it isn't asked again.
    private var goesWithoutSubject = false
    /// Why what is typed can't be sent, if that can be told before it is kept.
    private let refusal: (DraftContent) -> SendRefusal?
    /// Says a line through VoiceOver.
    var announce: (String) -> Void = { VoiceOver.say($0, quietly: false) }
    /// The event under way, which a test gives.
    var currentEvent: () -> NSEvent? = { NSApplication.shared.currentEvent }
    private static let size = NSSize(width: 640, height: 520)

    /// `address` is the one it is from, if its Mailbox is still here.
    init(
        keeper: DraftKeeper, content: DraftContent, address: String?,
        refusal: @escaping (DraftContent) -> SendRefusal? = { _ in nil }
    ) {
        self.keeper = keeper
        self.refusal = refusal
        composer = ComposerViewController(content: content, from: address)
        let window = MailWindow(contentViewController: composer)
        // An undo asked for meanwhile would change nothing, and be used up.
        window.takesChanges = { [composer] in composer.isEditable }
        window.styleMask = [.titled, .closable, .miniaturizable, .resizable]
        window.minSize = NSSize(width: 380, height: 380)
        window.setContentSize(Self.size)
        window.tabbingIdentifier = "Composer"
        window.isReleasedWhenClosed = false
        super.init(window: window)
        window.delegate = self
        let toolbar = NSToolbar(identifier: "Composer")
        toolbar.delegate = self
        toolbar.displayMode = .iconOnly
        window.toolbarStyle = .unified
        window.toolbar = toolbar
        window.center()
        window.setFrameUsingName("Composer")
        window.initialFirstResponder = composer.firstResponder
        // Held while the window closes, so there is always something to ask.
        keeper.content = { [composer] in composer.content }
        keeper.isComposing = { [composer] in composer.isComposing }
        keeper.onStatus = { [weak self] in self?.showStatus() }
        composer.onChange = { [weak self] in
            self?.keeper.changed()
            self?.showTitle()
        }
        showTitle()
        showStatus()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    private func showTitle() {
        let subject = composer.subject.textView.string
            .trimmingCharacters(in: .whitespacesAndNewlines)
        window?.title = subject.isEmpty ? "New Message" : subject
    }

    private func showStatus() {
        composer.show(keeper.status, isInTrash: keeper.isInTrash)
        showEditable()
    }

    /// As it stops taking text, a word still being composed is taken as it shows.
    private func showEditable() {
        let editable = holds == 0 && keeper.status != .ended && !keeper.isInTrash
        guard composer.isEditable != editable else { return }
        // AppKit takes the word as editing goes off. This tells the input method too.
        if !editable { composer.endComposing() }
        composer.isEditable = editable
        window?.toolbar?.validateVisibleItems()
    }

    /// Lets nothing more be typed until as many `release()`s.
    func hold() { holds += 1 }

    func release() { holds -= 1 }

    // MARK: - Closing

    /// It closes once all of it is kept, which takes a moment. If that can't be, it asks.
    func windowShouldClose(_ sender: NSWindow) -> Bool {
        Task { await finishAndClose() }
        return false
    }

    /// Closes it once all that has been typed is kept, or the person agrees to lose what can't be.
    /// Returns whether it closed. `beforeClosing` runs after the answer, and only for whoever began
    /// to close it. If that is to delete the draft, text too large to save is lost too, and the
    /// window stays if there is nothing of the draft to delete by then: its line says why.
    @discardableResult
    func finishAndClose(
        deleting: Bool = false, beforeClosing: @escaping @MainActor () -> Void = {}
    ) async -> Bool {
        if let closing { return await closing.value }
        let task = Task {
            hold()
            await keeper.finishToLeave()
            // Read before the question, since what comes later wasn't agreed to.
            let agreed = loss != .nothing
            // Another Device can replace it as it is saved, or while the question is up.
            let mayGo = { [keeper] in !deleting || keeper.canGoToTrash }
            if mayGo(), await answer(deleting: deleting), hasClosed || mayGo() {
                // Signing out can have closed it meanwhile.
                guard !hasClosed else { return true }
                let mayLose = agreed || deleting && keeper.status == .tooLarge
                beforeClosing()
                if agreed { await forgetIfUnreachable() }
                // If the sign-in has just ended, text that was on its way may be lost after all.
                let closes = await window?.closeFromRunLoop { mayLose || self.loss == .nothing }
                if closes != false { return true }
            }
            // First, since the toolbar is looked at again as the window takes text.
            closing = nil
            release()
            return false
        }
        closing = task
        return await task.value
    }

    /// Forgets a draft that nobody could find again, once the person has agreed to that. Otherwise
    /// it would count for ever among what signing out loses.
    func forgetIfUnreachable() async {
        if loss == .wayBack { await keeper.discard() }
    }

    /// What closing it now would lose. One that has closed has nothing left to ask about.
    var loss: DraftKeeper.Loss { hasClosed ? .nothing : keeper.loss }

    /// Whether nothing would be lost, or the person agrees that it is. They agree to this one
    /// attempt: another asks again. If it is being closed already, what comes of that is the
    /// answer.
    func agreesToLoss() async -> Bool {
        if let closing { return await closing.value }
        return await answer()
    }

    private func answer(deleting: Bool = false) async -> Bool {
        guard loss != .nothing || deleting && keeper.status == .tooLarge else { return true }
        if let question { return await question.value }
        let task = Task {
            defer { question = nil }
            // Closing it ends the question, and leaves nothing to lose.
            return await ask(deleting: deleting) || hasClosed
        }
        question = task
        return await task.value
    }

    private func ask(deleting: Bool) async -> Bool {
        // It can have closed since it was to be asked.
        guard let window, !hasClosed else { return true }
        let alert = NSAlert()
        alert.alertStyle = .warning
        var action = "Close Without Saving"
        switch keeper.loss {
        case .nothing:
            guard deleting else { return true }
            alert.messageText = "Delete this draft without its latest text?"
            alert.informativeText =
                "The latest text is too large to save, so it will be lost. What was saved before "
                + "goes to Trash. To keep your text, cancel, and make it shorter or copy it "
                + "somewhere safe."
            action = "Delete Draft"
        case .wayBack:
            alert.messageText = "Close this draft for good?"
            alert.informativeText =
                "It couldn’t be saved to Drafts, so you can’t open it again once it’s closed. To "
                + "keep your text, cancel, and make it shorter or copy it somewhere safe."
        case .text:
            alert.messageText = "Close this draft without saving it?"
            alert.informativeText =
                "Posthouse couldn’t save all of it. To keep your text, cancel, and copy it "
                + "somewhere safe."
        }
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        let button = alert.addButton(withTitle: action)
        button.hasDestructiveAction = true
        button.tag = Self.agreed
        return await ask(alert, window).rawValue == Self.agreed
    }

    /// A button's tag is what the alert answers with.
    static let agreed = 1

    func windowWillClose(_ notification: Notification) {
        hasClosed = true
        window?.saveFrame(usingName: "Composer")
        onClose()
    }

    // MARK: - Sending

    private var canSend: Bool {
        closing == nil && composer.isEditable && window?.attachedSheet == nil
    }

    /// Sends it from the menu or the toolbar. A key held down goes on asking, and the second click
    /// of a double one asks again, so only the first is heard.
    @objc func sendDraft(_ sender: Any?) {
        if let event = currentEvent(), event.type == .keyDown, event.isARepeat { return }
        send()
    }

    /// Sends it, and closes the window at once. If it can't go, the window stays and says why. From
    /// here on nothing can be typed, so what goes is what the person saw. Returns whether it was
    /// sent, or nil if it can't be asked for now.
    @discardableResult
    func send() -> Task<Bool, Never>? {
        guard canSend else { return nil }
        composer.forgetProblems()
        guard !composer.isComposing else {
            // As it shows, the word may be half of what the person means.
            composer.explain("Finish the word you’re typing, then send.")
            return nil
        }
        hold()
        let sending = Task {
            let problem = await sendNow()
            if problem == nil {
                announce(keeper.sentText)
                await window?.closeFromRunLoop()
                return true
            }
            closing = nil
            release()
            problem?()
            return false
        }
        closing = sending
        window?.toolbar?.validateVisibleItems()
        return sending
    }

    /// Sends it, and returns nil, or what says why it wasn't once the window takes text again.
    private func sendNow() async -> (() -> Void)? {
        let content = composer.content
        if let refusal = refusal(content) { return { [composer] in composer.show(refusal) } }
        let subject = content.subject.trimmingCharacters(in: .whitespacesAndNewlines)
        if subject.isEmpty, !goesWithoutSubject {
            guard await agreesToNoSubject() else {
                return { [composer] in
                    composer.view.window?.makeFirstResponder(composer.subject.textView)
                }
            }
            goesWithoutSubject = true
        }
        let before = keeper.status
        switch await keeper.send() {
        case .sent: return nil
        case .refused(let refusal): return { [composer] in composer.show(refusal) }
        case .failed:
            // The line below may say something worse, such as that the text isn't safe. VoiceOver
            // has heard it, unless it was there already.
            if keeper.status.isWarning, keeper.status != .here {
                let isNew = keeper.status != before
                return { [composer] in if !isNew { composer.repeatWarning() } }
            }
            return { [composer] in
                composer.explain("Posthouse couldn’t send this. It’s still here, so try again.")
            }
        }
    }

    private func agreesToNoSubject() async -> Bool {
        guard let window, !hasClosed else { return false }
        let alert = NSAlert()
        alert.messageText = "Send this message without a subject?"
        alert.informativeText = "A subject helps people find your message and see what it’s about."
        alert.addButton(withTitle: "Send Without Subject").tag = Self.agreed
        alert.addButton(withTitle: "Cancel")
        alert.ignoreHeldSpace()
        return await ask(alert, window).rawValue == Self.agreed
    }

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [.flexibleSpace, .send]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        toolbarDefaultItemIdentifiers(toolbar)
    }

    func toolbar(
        _ toolbar: NSToolbar, itemForItemIdentifier itemIdentifier: NSToolbarItem.Identifier,
        willBeInsertedIntoToolbar flag: Bool
    ) -> NSToolbarItem? {
        guard itemIdentifier == .send else { return nil }
        let item = NSToolbarItem(itemIdentifier: itemIdentifier)
        item.label = "Send"
        item.toolTip = "Send"
        item.image = NSImage(systemSymbolName: "paperplane", accessibilityDescription: "Send")
        item.isBordered = true
        // The one thing to do here once it is written.
        item.style = .prominent
        item.target = self
        item.action = #selector(sendDraft(_:))
        return item
    }

    func validateToolbarItem(_ item: NSToolbarItem) -> Bool { canSend }

    // MARK: - Commands

    @objc func newMessage(_ sender: Any?) { onNewMessage() }

    /// Saves it now, for those who are used to asking.
    @objc func saveDraft(_ sender: Any?) {
        Task { await keeper.finish() }
    }

    /// The Message menu's Delete, which here is for the draft.
    @objc func trashThread(_ sender: Any?) {
        guard canDelete else { return }
        onDelete()
    }

    private var canDelete: Bool { closing == nil && keeper.canBeDeleted }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        switch menuItem.action {
        case #selector(sendDraft(_:)): return canSend
        case #selector(saveDraft(_:)): return ![.new, .ended].contains(keeper.status)
        case #selector(trashThread(_:)):
            menuItem.title = "Delete Draft"
            return canDelete
        default: return true
        }
    }
}

extension NSToolbarItem.Identifier {
    static let send = Self("Send")
}
