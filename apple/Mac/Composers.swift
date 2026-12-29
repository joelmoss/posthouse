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
    var ask: (@MainActor (NSAlert, NSWindow) async -> NSApplication.ModalResponse)?
    /// Shows the window that stands in for a draft on its way, or brings it forward.
    var showOpening: (OpeningDraftWindowController) -> Void = { $0.showWindow(nil) }
    /// How long a draft may take to open before that window shows. Tests end it when they like.
    var openingPause: @Sendable () async throws -> Void = {
        try await Task.sleep(for: .milliseconds(400))
    }
    /// Where deleting a draft can be undone.
    var undoManager: () -> UndoManager? = { nil }
    var pauses = DraftKeeper.Pauses()
    /// The files of received mail on their way to where the person put them, a draft for one.
    let files = FilesUnderWay()
    /// Whether it opens no more for now, as the app is about to quit.
    var isStopped = false

    private let session: Session
    /// The drafts on their way to being opened.
    private var opening: [Wanted: OpeningDraftWindowController] = [:]
    /// The windows that say why one couldn't be opened, until the person closes them or tries again.
    private var failed: [Wanted: OpeningDraftWindowController] = [:]

    /// What was asked for, by Mailbox and Message.
    private enum Wanted: Hashable {
        case draft(Uuid, Uuid)
        case answer(Answer, Uuid, Uuid)
    }
    private var cascade = NSPoint.zero

    init(session: Session) {
        self.session = session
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
        open(
            OpenDraft(id: UUID(), content: DraftKeeper.nothing), in: mailbox.id,
            address: mailbox.primaryAddress)
    }

    private func mailbox(_ id: Uuid?) -> Mailbox? {
        guard !isStopped, session.takesChanges, let engine = session.engine,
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
        guard session.takesChanges else { return }
        if let window = window(for: messageID, in: mailboxID) {
            show(window)
            return
        }
        open(.draft(mailboxID, messageID), in: mailboxID) {
            try await $0.openDraft(mailboxId: mailboxID, messageId: messageID)
        }
    }

    /// Whether replying to everyone would reach somebody that replying to the sender doesn't.
    func canReplyToEveryone(of messageID: Uuid, in mailboxID: Uuid) -> Bool {
        let can = try? session.engine?.canReplyToEveryone(
            mailboxId: mailboxID, messageId: messageID)
        return can ?? false
    }

    /// Begins a reply or a forward, in a window of its own. Each asked for is another, but for one
    /// asked for again while the message it is of downloads.
    func begin(_ answer: Answer, of message: Message, in mailboxID: Uuid) {
        let (id, date) = (UUID(), message.date ?? message.receivedAt)
        let offset = Int32(TimeZone.current.secondsFromGMT(for: date))
        open(.answer(answer, mailboxID, message.id), as: id, in: mailboxID) { engine in
            func reply(to who: ReplyTo) async throws -> OpenDraft {
                try await engine.beginReply(
                    mailboxId: mailboxID, id: id, messageId: message.id, to: who, utcOffset: offset)
            }
            return switch answer {
            case .reply: try await reply(to: .sender)
            case .replyAll: try await reply(to: .everyone)
            case .forward:
                try await engine.beginForward(
                    mailboxId: mailboxID, id: id, messageId: message.id, utcOffset: offset)
            }
        }
    }

    /// Opens what `get` gives, once it does. A small window says that it is on its way if that
    /// takes a while, or why it can't be had. `id` is what one that has yet to begin is called.
    private func open(
        _ wanted: Wanted, as id: Uuid? = nil, in mailboxID: Uuid,
        by get: @escaping @MainActor (Engine) async throws -> OpenDraft
    ) {
        if let window = opening[wanted] {
            // Asked for twice, so the wait is worth showing now.
            window.isShown = true
            showOpening(window)
            return
        }
        guard let engine = session.engine, let mailbox = mailbox(mailboxID) else { return }
        failed[wanted]?.close()
        let answer: Answer? = if case .answer(let answer, _, _) = wanted { answer } else { nil }
        let window = OpeningDraftWindowController(
            title: answer.map { $0 == .forward ? "Forward" : "Reply" } ?? "Draft",
            says: answer == nil ? "Opening draft…" : "Getting the original message…", draftID: id)
        // Closing it gives up on the draft, and on what it waits for.
        window.onClose = { [weak self, weak engine] in
            self?.opening[wanted] = nil
            if let id { engine?.cancelBeginning(id: id) }
        }
        opening[wanted] = window
        if id != nil { watchDownloads() }
        let waiting = Task { [weak self, openingPause] in
            guard (try? await openingPause()) != nil, !Task.isCancelled, let self,
                self.opening[wanted] === window, !window.isShown
            else { return }
            window.isShown = true
            self.showOpening(window)
        }
        Task {
            var failure: (any Error)?
            do {
                let draft = try await get(engine)
                var isOpen = false
                if opening[wanted] === window, session.engine === engine, session.takesChanges {
                    // Before the other closes, since the last window to close quits the app.
                    isOpen = open(
                        draft, in: mailbox.id, address: mailbox.primaryAddress,
                        isJustBegun: answer != nil)
                }
                // The engine holds what a reply quotes until its window closes, and it has none.
                if !isOpen, self.window(of: draft.id, in: mailbox.id) == nil {
                    try? await engine.forgetRemovedFiles(id: draft.id)
                }
            } catch EngineError.SignedOut {
                // The app is returning to sign-in on its own.
            } catch {
                failure = error
            }
            waiting.cancel()
            guard opening[wanted] === window else { return }
            opening[wanted] = nil
            if let failure {
                let why = answer.map { no($0, for: failure) } ?? explanation(of: failure)
                say(why, in: window, for: wanted)
            } else {
                await window.window?.closeFromRunLoop()
            }
        }
    }

    /// Whether the downloads that windows wait for are watched.
    private var isWatchingDownloads = false

    /// Has each window that waits for a reply or a forward say how far that has got, for as long as
    /// there is one.
    private func watchDownloads() {
        guard !isWatchingDownloads else { return }
        isWatchingDownloads = true
        withObservationTracking {
            _ = session.downloadsChange
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self else { return }
                self.isWatchingDownloads = false
                if !self.opening.isEmpty { self.watchDownloads() }
            }
        }
        let beginnings = session.engine?.beginnings() ?? []
        for window in opening.values {
            window.show(beginnings.first { $0.id == window.draftID })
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

    /// Opens the drafts that show nowhere, such as one too large for the server that was open as
    /// the app was killed. Nobody could find them otherwise.
    func openStranded() {
        guard let engine = session.engine, let stranded = try? engine.strandedDrafts() else {
            return
        }
        let mailboxes = (try? engine.mailboxes()) ?? []
        for found in stranded {
            // The Mailbox may be what has gone.
            let mailbox = mailboxes.first { $0.id == found.mailboxId }
            open(found.draft, in: found.mailboxId, address: mailbox?.primaryAddress)
        }
    }

    /// Opens the draft that has the text of a message that wasn't sent, given which change it was.
    /// The engine is asked for it, since it may have been written in after the person was told.
    func open(unsent position: Int64) {
        let dropped = try? session.engine?.droppedActions().first { $0.position == position }
        guard session.takesChanges, let found = dropped?.unsent?.draft else {
            NSSound.beep()
            return
        }
        let mailboxes = (try? session.engine?.mailboxes()) ?? []
        let address = mailboxes.first { $0.id == found.mailboxId }?.primaryAddress
        open(found.draft, in: found.mailboxId, address: address)
    }

    /// Opens a window for the draft, or brings its window forward. Returns whether it has one.
    @discardableResult
    private func open(
        _ draft: OpenDraft, in mailboxID: Uuid, address: String?, isJustBegun: Bool = false
    ) -> Bool {
        guard !isStopped else { return false }
        if let open = window(of: draft.id, in: mailboxID) {
            show(open)
            return true
        }
        let keeper = DraftKeeper(
            session: session, mailboxID: mailboxID, id: draft.id, opened: draft.content,
            files: draft.files, isJustBegun: isJustBegun, pauses: pauses)
        let quote = draft.quote.flatMap { quote in
            session.makeQuoteWebView(for: draft.id, in: mailboxID).map { (quote, $0) }
        }
        let controller = ComposerWindowController(
            keeper: keeper, content: draft.content, quote: quote, leftOut: draft.leftOut,
            address: address,
            refusal: { [weak session] in session?.engine?.sendRefusal(content: $0) })
        if let ask { controller.ask = ask }
        // A file dragged from a message here has as long as its download goes on.
        let pause = controller.promisePause
        controller.promisePause = { [files] in
            repeat { try await pause() } while await files.count > 0
        }
        controller.onNewMessage = { [weak self] in self?.newMessage(in: mailboxID) }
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
        controller.composer.announceLeftOut()
        return true
    }

    /// Says in the window that stood in for the draft why it can't be opened.
    private func say(
        _ why: (failure: String, reason: String), in window: OpeningDraftWindowController,
        for wanted: Wanted
    ) {
        window.onClose = { [weak self] in self?.failed[wanted] = nil }
        failed[wanted] = window
        window.show(failure: why.failure, because: why.reason)
        window.isShown = true
        showOpening(window)
    }

    /// Why a reply or a forward can't be begun.
    private func no(_ answer: Answer, for error: any Error) -> (failure: String, reason: String) {
        let isForward = answer == .forward
        switch error {
        case EngineError.Offline where isForward:
            return (
                "Not all of this message is on this Mac yet",
                "Posthouse downloads it and its attachments to forward them. Try again once this "
                    + "Mac is online.")
        case EngineError.Offline:
            return (
                "This message isn’t on this Mac yet",
                "Posthouse downloads it to quote it in your reply. Try again once this Mac is "
                    + "online.")
        case EngineError.NotFound:
            return ("This message has gone", "It was deleted or moved to Trash.")
        case EngineError.DiskFull:
            return (
                "There isn’t enough space on this Mac",
                "Posthouse keeps what it \(isForward ? "forwards" : "quotes") here. Make some space "
                    + "and try again.")
        default:
            session.report(.error, "couldn't begin a \(isForward ? "forward" : "reply"): \(error)")
            return (
                "Posthouse couldn’t \(isForward ? "forward this message" : "begin your reply")",
                "Something went wrong. Try again.")
        }
    }

    private func explanation(of error: any Error) -> (failure: String, reason: String) {
        switch error {
        case EngineError.DraftNotPlain:
            return (
                "This draft can’t be edited here",
                "It has formatting, or a quoted message, that this version of Posthouse can’t "
                    + "keep. Nothing in it has changed.")
        case EngineError.DraftSending:
            return (
                "This message is waiting to be sent",
                "You can read it in Drafts, but not change it. To stop it from being sent, delete "
                    + "it.")
        case EngineError.Offline:
            return (
                "This draft isn’t on this Mac yet",
                "Posthouse downloads it when you open it. Try again once this Mac is online.")
        case EngineError.NotFound:
            return (
                "This draft has gone", "It was changed, sent or deleted on another device.")
        default:
            session.report(.error, "couldn't open a draft: \(error)")
            return ("Posthouse couldn’t open that draft", "Something went wrong. Try again.")
        }
    }

    // MARK: - Closing

    /// Deletes a draft that has a window, which closes. All of it is kept first, so taking it out
    /// of Trash gives it back whole. If some of it can't be, that is asked about first, and what
    /// Drafts has goes. `then` runs once it is on its way to Trash.
    func delete(_ controller: ComposerWindowController, then: @escaping () -> Void = {}) {
        let keeper = controller.keeper
        var isDeleted = false
        func trash(givingUp agreed: GivenUp?) {
            session.actions.trash(
                draft: keeper.id, mailboxID: keeper.mailboxID, givingUp: agreed,
                undo: undoManager())
            isDeleted = true
            then()
        }
        Task {
            let hasClosed = await controller.finishAndClose(deleting: true) {
                trash(givingUp: keeper.status == .tooLarge ? keeper.allOfIt : nil)
            }
            // It was closing already, and nobody was asked about losing any of it.
            if hasClosed, !isDeleted { trash(givingUp: nil) }
        }
    }

    /// The windows of the drafts among these Messages, by Message. Not one whose Message is what
    /// another Device made of the draft, since that isn't what the window has, nor one in Trash.
    func windows(for messageIDs: [Uuid], in mailboxID: Uuid) -> [Uuid: ComposerWindowController] {
        var found: [Uuid: ComposerWindowController] = [:]
        for id in messageIDs {
            guard let window = window(for: id, in: mailboxID), !window.keeper.isReplaced,
                !window.keeper.isInTrash
            else { continue }
            found[id] = window
        }
        return found
    }
}
