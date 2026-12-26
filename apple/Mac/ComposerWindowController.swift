import AppKit
import PosthouseShared

/// The window a draft is written in.
@MainActor
final class ComposerWindowController: NSWindowController, NSWindowDelegate, NSMenuItemValidation {
    let keeper: DraftKeeper
    let composer: ComposerViewController
    /// Called once it has closed.
    var onClose: () -> Void = {}
    var onNewMessage: () -> Void = {}
    /// Deletes the draft's Message, as deleting it from the list does.
    var onDelete: () -> Void = {}
    /// Asks on the window, and hands over the answer. Tests give one.
    var ask: (NSAlert, NSWindow) async -> NSApplication.ModalResponse = { alert, window in
        await alert.beginSheetModal(for: window)
    }
    /// Brings its window forward, to ask something of it.
    var bringForward: () -> Void = {}
    /// It is closing, once what was typed is kept.
    private var isClosing = false { didSet { showEditable() } }
    /// The app is quitting or signing out, so nothing more can be typed.
    var isHeld = false { didSet { showEditable() } }
    /// The person would rather lose what can't be kept. Typing more takes that back.
    private(set) var agreedToLose = false
    private static let size = NSSize(width: 640, height: 520)

    /// `address` is the one it is from, to tell drafts of two Mailboxes apart.
    init(keeper: DraftKeeper, content: DraftContent, address: String?) {
        self.keeper = keeper
        composer = ComposerViewController(content: content)
        let window = NSWindow(contentViewController: composer)
        window.styleMask = [.titled, .closable, .miniaturizable, .resizable]
        window.minSize = NSSize(width: 380, height: 380)
        window.setContentSize(Self.size)
        window.tabbingIdentifier = "Composer"
        window.subtitle = address.map { "From \($0)" } ?? ""
        window.isReleasedWhenClosed = false
        super.init(window: window)
        window.delegate = self
        window.center()
        window.setFrameUsingName("Composer")
        window.initialFirstResponder = composer.firstResponder
        // Held while the window closes, so there is always something to ask.
        keeper.content = { [composer] in composer.content }
        keeper.onStatus = { [weak self] in self?.showStatus() }
        composer.onChange = { [weak self] in
            self?.agreedToLose = false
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
        composer.show(keeper.status)
        showEditable()
    }

    private func showEditable() {
        let editable = !isClosing && !isHeld && keeper.status != .ended
        if composer.isEditable != editable { composer.isEditable = editable }
    }

    /// Keeps and saves all that has been typed, with a word still being composed as it shows.
    func finish() async {
        composer.endComposing()
        await keeper.finish()
    }

    // MARK: - Closing

    /// It closes once all of it is kept, which takes a moment. If that can't be, it asks.
    func windowShouldClose(_ sender: NSWindow) -> Bool {
        guard !isClosing else { return false }
        Task { await finishAndClose() }
        return false
    }

    /// Returns whether it closed. Nothing can be typed meanwhile. `beforeClosing` runs once all of
    /// it is kept.
    @discardableResult
    func finishAndClose(beforeClosing: () -> Void = {}) async -> Bool {
        guard !isClosing else { return false }
        // First, since a word can't be taken from a view that can't be edited.
        composer.endComposing()
        isClosing = true
        await finish()
        beforeClosing()
        guard await mayClose() else {
            isClosing = false
            return false
        }
        await discardIfAgreed()
        await closeWindow()
        return true
    }

    /// Closes the window from the run loop. The last one to close quits the app, which waits for
    /// its own work to finish, and none would run while a task still held the main actor.
    private func closeWindow() async {
        await withCheckedContinuation { continuation in
            RunLoop.main.perform(inModes: [.common]) { [window] in
                MainActor.assumeIsolated { window?.close() }
                continuation.resume()
            }
        }
    }

    /// Forgets a draft that nobody could find again, once the person has said so. Otherwise it
    /// would count for ever among what signing out loses.
    func discardIfAgreed() async {
        if agreedToLose, keeper.loss == .wayBack { await keeper.discard() }
    }

    /// Whether nothing would be lost, or the person agrees that it is.
    func mayClose() async -> Bool {
        guard keeper.loss != .nothing, !agreedToLose, let window else { return true }
        bringForward()
        let alert = NSAlert()
        alert.alertStyle = .warning
        if keeper.loss == .wayBack {
            alert.messageText = "Close this draft for good?"
            alert.informativeText =
                "It couldn’t be saved to Drafts, so you can’t open it again once it’s closed. To "
                + "keep your text, cancel, and make it shorter or copy it somewhere safe."
        } else {
            alert.messageText = "Close this draft without saving it?"
            alert.informativeText =
                "Posthouse couldn’t save all of it. To keep your text, cancel, and copy it "
                + "somewhere safe."
        }
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        let button = alert.addButton(withTitle: "Close Without Saving")
        button.hasDestructiveAction = true
        button.tag = Self.agreed
        agreedToLose = await ask(alert, window).rawValue == Self.agreed
        return agreedToLose
    }

    /// A button's tag is what the alert answers with.
    static let agreed = 1

    func windowWillClose(_ notification: Notification) {
        window?.saveFrame(usingName: "Composer")
        onClose()
    }

    // MARK: - Commands

    @objc func newMessage(_ sender: Any?) { onNewMessage() }

    /// Saves it now, for those who are used to asking.
    @objc func saveDraft(_ sender: Any?) {
        Task { await keeper.saveAgain() }
    }

    /// The Message menu's Delete, which here is for the draft.
    @objc func trashThread(_ sender: Any?) {
        guard canDelete else { return }
        onDelete()
    }

    private var canDelete: Bool {
        switch keeper.status {
        case .new, .inTrash, .ended: false
        default: !isClosing
        }
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        switch menuItem.action {
        case #selector(saveDraft(_:)): return ![.new, .ended].contains(keeper.status)
        case #selector(trashThread(_:)):
            menuItem.title = "Delete Draft"
            return canDelete
        default: return true
        }
    }
}
