import AppKit
import Observation
import PosthouseShared

/// The windows drafts are written in. It opens each draft once, and brings its window forward after
/// that.
@MainActor
final class Composers {
    private(set) var windows: [ComposerWindowController] = []
    /// Shows a window, or brings it forward. Tests, whose windows never show, only note it.
    var show: (ComposerWindowController) -> Void = { $0.showWindow(nil) }
    /// Asks a question of a window. Tests give the answer.
    var ask: ((NSAlert, NSWindow) async -> NSApplication.ModalResponse)?
    /// Says that a draft couldn't be opened.
    var onFailure: (_ message: String, _ because: String) -> Void = { _, _ in }
    /// Where deleting a draft can be undone.
    var undoManager: () -> UndoManager? = { nil }
    var pauses = DraftKeeper.Pauses()

    private let session: Session
    /// The drafts on their way to being opened, by Mailbox and Message.
    private var opening: Set<[Uuid]> = []
    private var cascade = NSPoint.zero
    /// The person agreed to sign out, so the windows go with the mail.
    private var isSigningOut = false

    init(session: Session) {
        self.session = session
        session.finishDrafts = { [weak self] in await self?.finishForSignOut() }
        observe()
    }

    // MARK: - Opening

    /// Whether a message can be begun in the Mailbox, or in any if none is named.
    func canCompose(in mailboxID: Uuid?) -> Bool { mailbox(mailboxID) != nil }

    /// Opens a window for a new message from the Mailbox, or from the first if none is named.
    func newMessage(in mailboxID: Uuid?) {
        guard let mailbox = mailbox(mailboxID) else {
            NSSound.beep()
            return
        }
        open(UUID(), content: DraftContent(to: "", cc: "", bcc: "", subject: "", text: ""), mailbox)
    }

    private func mailbox(_ id: Uuid?) -> Mailbox? {
        guard session.takesChanges, let engine = session.engine,
            let mailboxes = try? engine.mailboxes(),
            let mailbox = id.map({ id in mailboxes.first { $0.id == id } }) ?? mailboxes.first,
            let labels = try? engine.labels(mailboxId: mailbox.id),
            // Without one, as before its first sync, the draft would be in no View.
            labels.contains(where: { $0.role == .drafts })
        else { return nil }
        return mailbox
    }

    /// Opens a draft, or brings its window forward.
    func open(draft messageID: Uuid, in mailboxID: Uuid) {
        guard let engine = session.engine, session.takesChanges else { return }
        if let window = window(for: messageID, in: mailboxID) {
            show(window)
            return
        }
        let key = [mailboxID, messageID]
        guard let mailbox = mailbox(mailboxID), opening.insert(key).inserted else { return }
        Task {
            defer { opening.remove(key) }
            do {
                let draft = try await engine.openDraft(mailboxId: mailboxID, messageId: messageID)
                guard session.engine === engine, session.takesChanges else { return }
                open(draft.id, content: draft.content, mailbox)
            } catch EngineError.SignedOut {
                // The app is returning to sign-in on its own.
            } catch {
                failed(error)
            }
        }
    }

    /// The window the draft is open in. Its Message is asked for, since it can have become another
    /// than the one the window was opened with.
    func window(for messageID: Uuid, in mailboxID: Uuid) -> ComposerWindowController? {
        let id = try? session.engine?.draftOf(mailboxId: mailboxID, messageId: messageID)
        return windows.first { $0.keeper.mailboxID == mailboxID && $0.keeper.id == id }
    }

    private func open(_ id: Uuid, content: DraftContent, _ mailbox: Mailbox) {
        if let open = windows.first(where: {
            $0.keeper.mailboxID == mailbox.id && $0.keeper.id == id
        }) {
            show(open)
            return
        }
        let keeper = DraftKeeper(
            session: session, mailboxID: mailbox.id, id: id, pauses: pauses)
        let controller = ComposerWindowController(
            keeper: keeper, content: content, address: mailbox.primaryAddress)
        if let ask { controller.ask = ask }
        controller.onNewMessage = { [weak self] in self?.newMessage(in: mailbox.id) }
        controller.onDelete = { [weak self, weak controller] in
            if let controller { self?.delete(controller) }
        }
        controller.onClose = { [weak self, weak controller] in
            self?.windows.removeAll { $0 === controller }
        }
        // Down and across from the last, so that no window hides another.
        if let window = controller.window {
            if windows.isEmpty { cascade = .zero }
            cascade = window.cascadeTopLeft(from: cascade)
        }
        windows.append(controller)
        show(controller)
    }

    private func failed(_ error: any Error) {
        switch error {
        case EngineError.DraftNotPlain:
            onFailure(
                "This draft can’t be edited here",
                "It has formatting, attachments or a quoted message, which this version of "
                    + "Posthouse can’t keep. Nothing in it has changed.")
        case EngineError.Offline:
            onFailure(
                "This draft isn’t on this Mac yet",
                "Posthouse downloads it when you open it. Try again once this Mac is online.")
        case EngineError.NotFound:
            onFailure(
                "This draft has gone", "It was changed, sent or deleted on another device.")
        default:
            session.report(.error, "couldn't open a draft: \(error)")
            onFailure("Posthouse couldn’t open that draft", "Something went wrong. Try again.")
        }
    }

    // MARK: - Closing

    /// Deletes a draft from its own window. All of it is kept first, so taking it out of Trash gives
    /// it back whole.
    private func delete(_ controller: ComposerWindowController) {
        Task {
            await controller.finish()
            let keeper = controller.keeper
            guard let engine = session.engine,
                let kept = try? engine.draftState(mailboxId: keeper.mailboxID, id: keeper.id),
                let threadID = try? engine.threadOf(
                    mailboxId: keeper.mailboxID, messageId: kept.messageId)
            else {
                NSSound.beep()
                return
            }
            session.actions.move(
                .delete, mailboxID: keeper.mailboxID, threadID: threadID,
                messageID: kept.messageId, undo: undoManager())
            await controller.finishAndClose()
        }
    }

    /// Closes the windows of drafts among these Messages, which are being deleted. What was typed
    /// goes to Trash with them: a save never takes one out.
    func close(_ messageIDs: [Uuid], in mailboxID: Uuid) {
        for id in messageIDs {
            guard let window = window(for: id, in: mailboxID) else { continue }
            Task { await window.finishAndClose() }
        }
    }

    /// Keeps and saves all that is open. Returns whether all of it is kept.
    func finish() async -> Bool {
        for window in windows { await window.finish() }
        return !windows.contains { $0.keeper.mayLoseText }
    }

    /// Asks about each window whose text would be lost. Returns whether the person agrees to it all.
    func mayLoseText() async -> Bool {
        for window in windows where await !window.mayClose() { return false }
        return true
    }

    private func finishForSignOut() async {
        isSigningOut = true
        for window in windows { window.composer.isEditable = false }
        for window in windows { await window.finish() }
    }

    /// Closes them all once the person has signed out. If the server ended the sign-in, they stay,
    /// so that the text can be copied. If the sign-out failed, writing goes on.
    private func observe() {
        withObservationTracking {
            _ = session.engine
            _ = session.isSigningOut
        } onChange: { [weak self] in
            Task { @MainActor in
                self?.signOutChanged()
                self?.observe()
            }
        }
    }

    private func signOutChanged() {
        guard isSigningOut, !session.isSigningOut else { return }
        isSigningOut = false
        let hasEnded = session.engine == nil
        for window in windows {
            if hasEnded { window.window?.close() } else { window.composer.isEditable = true }
        }
    }
}
