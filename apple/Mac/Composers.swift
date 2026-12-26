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
    /// Shows the window that stands in for a draft on its way, or brings it forward.
    var showOpening: (OpeningDraftWindowController) -> Void = { $0.showWindow(nil) }
    /// How long a draft may take to open before that window shows. Tests end it when they like.
    var openingPause: @Sendable () async throws -> Void = {
        try await Task.sleep(for: .milliseconds(400))
    }
    /// Says that a draft couldn't be opened.
    var onFailure: (_ message: String, _ because: String) -> Void = { _, _ in }
    /// Where deleting a draft can be undone.
    var undoManager: () -> UndoManager? = { nil }
    var pauses = DraftKeeper.Pauses()

    private let session: Session
    /// The drafts on their way to being opened, by Mailbox and Message.
    private var opening: [[Uuid]: OpeningDraftWindowController] = [:]
    private var cascade = NSPoint.zero
    /// The person agreed to sign out, so the windows go with the mail.
    private var isSigningOut = false

    init(session: Session) {
        self.session = session
        session.finishDrafts = { [weak self] in await self?.finishForSignOut() ?? true }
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
        if let window = opening[key] {
            // Asked for twice, so the wait is worth showing now.
            window.isShown = true
            showOpening(window)
            return
        }
        guard let mailbox = mailbox(mailboxID) else { return }
        let window = OpeningDraftWindowController()
        // Closing it gives up on the draft.
        window.onClose = { [weak self] in self?.opening[key] = nil }
        opening[key] = window
        let waiting = Task { [weak self, openingPause] in
            guard (try? await openingPause()) != nil, !Task.isCancelled, let self,
                self.opening[key] === window, !window.isShown
            else { return }
            window.isShown = true
            self.showOpening(window)
        }
        Task {
            var failure: (any Error)?
            do {
                let draft = try await engine.openDraft(mailboxId: mailboxID, messageId: messageID)
                if opening[key] === window, session.engine === engine, session.takesChanges {
                    // Before the other closes, since the last window to close quits the app.
                    open(draft.id, content: draft.content, mailbox)
                }
            } catch EngineError.SignedOut {
                // The app is returning to sign-in on its own.
            } catch {
                failure = error
            }
            waiting.cancel()
            guard opening[key] === window else { return }
            opening[key] = nil
            window.close()
            if let failure { failed(failure) }
        }
    }

    /// The window the draft is open in. Its Message is asked for, since it can have become another
    /// than the one the window was opened with.
    func window(for messageID: Uuid, in mailboxID: Uuid) -> ComposerWindowController? {
        let id = try? session.engine?.draftOf(mailboxId: mailboxID, messageId: messageID)
        return id.flatMap { window(of: $0, in: mailboxID) }
    }

    /// The window writing what the engine calls this. Not one whose sign-in has ended: that keeps
    /// nothing, and is there only for its text to be copied.
    private func window(of id: Uuid, in mailboxID: Uuid) -> ComposerWindowController? {
        windows.first {
            $0.keeper.mailboxID == mailboxID && $0.keeper.id == id && $0.keeper.status != .ended
        }
    }

    private func open(_ id: Uuid, content: DraftContent, _ mailbox: Mailbox) {
        if let open = window(of: id, in: mailbox.id) {
            show(open)
            return
        }
        let keeper = DraftKeeper(
            session: session, mailboxID: mailbox.id, id: id, pauses: pauses)
        let controller = ComposerWindowController(
            keeper: keeper, content: content, address: mailbox.primaryAddress)
        if let ask { controller.ask = ask }
        controller.bringForward = { [weak self, weak controller] in
            if let controller { self?.show(controller) }
        }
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
        let keeper = controller.keeper
        Task {
            await controller.finishAndClose { [session, undoManager] in
                // One that shows nowhere has nothing to delete, and closing it asks.
                guard keeper.loss == .nothing, let engine = session.engine,
                    let kept = try? engine.draftState(mailboxId: keeper.mailboxID, id: keeper.id),
                    let threadID = try? engine.threadOf(
                        mailboxId: keeper.mailboxID, messageId: kept.messageId)
                else { return }
                session.actions.move(
                    .delete, mailboxID: keeper.mailboxID, threadID: threadID,
                    messageID: kept.messageId, undo: undoManager())
            }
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

    /// Before the app quits: keeps and saves all that is open, and lets nothing more be typed.
    /// Returns whether nothing would be lost, or the person has agreed to it. If not, ask with
    /// `agreeToQuit()`.
    func finishToQuit() async -> Bool {
        await finishAll()
        guard windows.allSatisfy({ $0.keeper.loss == .nothing || $0.agreedToLose }) else {
            return false
        }
        for window in windows { await window.discardIfAgreed() }
        return true
    }

    /// Asks about each draft that quitting would lose, or lose the way back to. Returns whether the
    /// person agrees to it all. If not, writing goes on.
    func agreeToQuit() async -> Bool {
        for window in windows where await !window.mayClose() {
            hold(false)
            return false
        }
        return true
    }

    /// Before the person is asked to sign out: keeps and saves all that is open, and asks about any
    /// draft that can't be kept, which no count of what is unsent has in it. Returns whether to go
    /// on.
    func agreeToSignOut() async -> Bool {
        for window in windows { await window.finish() }
        for window in windows where window.keeper.loss == .text {
            guard await window.mayClose() else { return false }
        }
        return true
    }

    private func finishForSignOut() async -> Bool {
        isSigningOut = true
        await finishAll()
        return windows.allSatisfy { $0.keeper.loss != .text || $0.agreedToLose }
    }

    private func finishAll() async {
        for window in windows { window.composer.endComposing() }
        hold(true)
        for window in windows { await window.finish() }
    }

    private func hold(_ held: Bool) {
        for window in windows { window.isHeld = held }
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
        guard hasEnded else {
            hold(false)
            return
        }
        for window in windows { window.window?.close() }
    }
}
