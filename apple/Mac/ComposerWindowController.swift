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
    /// It is closing, once what was typed is kept.
    private var isClosing = false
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
        keeper.content = { [weak composer] in composer?.content }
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
        composer.show(keeper.status)
        if keeper.status == .ended { composer.isEditable = false }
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

    /// Returns whether it closed.
    @discardableResult
    func finishAndClose() async -> Bool {
        isClosing = true
        await finish()
        guard await mayClose() else {
            isClosing = false
            return false
        }
        window?.close()
        return true
    }

    /// Whether nothing would be lost, or the person agrees that it is.
    func mayClose() async -> Bool {
        guard keeper.mayLoseText, let window else { return true }
        window.makeKeyAndOrderFront(nil)
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Close this draft without saving it?"
        alert.informativeText =
            "Posthouse couldn’t save all of it. To keep your text, cancel, and copy it somewhere "
            + "safe."
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        let button = alert.addButton(withTitle: "Close Without Saving")
        button.hasDestructiveAction = true
        button.tag = Self.agreed
        return await ask(alert, window).rawValue == Self.agreed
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
        Task { await keeper.finish() }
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
