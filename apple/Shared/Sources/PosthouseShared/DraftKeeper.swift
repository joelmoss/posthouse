import Foundation
import Observation

/// How far a draft being written has got, for the line under it.
public enum DraftStatus: Equatable, Sendable {
    /// Nothing has been typed.
    case new
    /// Typed, and kept on this Mac a moment later.
    case edited
    /// On its way to the server.
    case saving
    /// Kept on this Mac, for when the server can be reached.
    case offline
    /// Kept on this Mac, and the server can't take it for now.
    case waiting
    /// Kept on this Mac, and not on its way anywhere, as when the server rejected it.
    case here
    /// The server had it, and another Device has replaced or deleted it since, or it was deleted
    /// for good here.
    case replaced
    case saved
    /// In Trash with all of its text, as when another Mac deleted it. It can't be edited there.
    case inTrash
    /// The server takes no message this large. It is kept on this Mac.
    case tooLarge
    /// It couldn't be kept, even on this Mac.
    case failed
    /// The sign-in has ended, so nothing more is kept.
    case ended

    /// What the line says. Empty when there is nothing to say.
    public var text: String {
        switch self {
        case .new: ""
        case .edited: "Edited"
        case .saving: "Saving…"
        case .offline: "Kept on this Mac until you’re back online"
        case .waiting: "Kept on this Mac. Posthouse can’t save it to the server right now."
        case .here: "Kept on this Mac only. Choose File > Save to try again."
        case .replaced: "Changed or deleted outside this window. Keep writing to keep this too."
        case .saved: "Saved in Drafts"
        case .inTrash:
            "This draft is in Trash, with all you typed. Move it out of Trash to edit it."
        case .tooLarge: "Too large to save or send. It’s kept on this Mac only."
        case .failed: "Couldn’t be saved. Copy your text somewhere safe."
        case .ended: "You’re signed out, so this can’t be saved. Copy what you need."
        }
    }

    /// Whether the person has something to do about it.
    public var isWarning: Bool {
        switch self {
        case .here, .inTrash, .tooLarge, .failed, .ended: true
        default: false
        }
    }
}

/// Keeps what is typed into one draft, and its files. It is on this Mac within a second or so of a
/// change, and saved to the server after a pause, or at once when its window closes.
///
/// It only ever reads what the person has typed. Nothing that syncs is put in its place.
///
/// Whether the text is safe is never noted. `loss` works it out, from what is on screen and what
/// the engine has said it holds.
@MainActor
public final class DraftKeeper {
    /// How long it waits. Tests end each wait when they like.
    public struct Pauses: Sendable {
        /// From the first change not kept, until it is.
        public var keep: @Sendable () async throws -> Void
        /// From the last change, until the draft is saved to the server, given how many bytes that
        /// would upload.
        public var save: @Sendable (UInt64) async throws -> Void

        public init(
            keep: @escaping @Sendable () async throws -> Void = {
                try await Task.sleep(for: .milliseconds(700))
            },
            save: @escaping @Sendable (UInt64) async throws -> Void = {
                try await Task.sleep(for: Pauses.beforeSaving($0))
            }
        ) {
            self.keep = keep
            self.save = save
        }

        /// Four seconds, and one more for each 250 KB over the first. Every change to the text
        /// uploads all of the draft again, so 25 MB waits for a pause of over a minute and a half.
        /// It is on this Mac within a second whatever its size.
        public static func beforeSaving(_ bytes: UInt64) -> Duration {
            .seconds(4) + .seconds(Int64(clamping: bytes / 250_000))
        }
    }

    public let mailboxID: Uuid
    /// What the engine calls the draft, which stays the same whatever becomes of its Message.
    public let id: Uuid
    /// Gives what is on screen, with any word an input method is part-way through as it shows.
    public var content: () -> DraftContent
    /// Whether an input method is part-way through a word. It is kept on this Mac, but isn't what
    /// the person means yet, so nothing is saved to the server until it is done, which is a change
    /// too.
    public var isComposing: () -> Bool = { false }
    public private(set) var status = DraftStatus.new
    /// Whether it is in Trash, where it can't be edited (ADR 0038). `status` says so unless it has
    /// a problem to tell of. One that another Device has replaced isn't there: what is there is the
    /// other's.
    public private(set) var isInTrash = false
    /// Called when `status` or `isInTrash` changes.
    public var onStatus: () -> Void = {}
    /// The files attached to it, in order.
    public private(set) var files: [AttachedFile] {
        didSet { if files != oldValue { onFiles() } }
    }
    /// Called when `files` changes.
    public var onFiles: () -> Void = {}
    /// How far its upload has got, if that is large and under way.
    public private(set) var upload: DraftUpload? {
        didSet { if upload != oldValue { onUpload() } }
    }
    public var onUpload: () -> Void = {}
    /// How many changes to `files` show already, and have yet to be made or to fail.
    private var changing = 0
    /// The files being copied in. It isn't sent, nor its window closed, until they are there.
    private var adding: [Task<Void, Never>] = []

    private weak var session: Session?
    /// The one it was begun with. The next sign-in's is never given this text: it may be someone
    /// else's.
    private weak var engine: Engine?
    private let pauses: Pauses
    /// It was begun with this, not opened from Drafts.
    private var isNew = false
    /// What it was begun with: nothing, or for a reply, who it is to and its subject. A forward has a
    /// subject, and files. While that is all it has, it isn't worth keeping.
    private let begun: DraftContent
    private let begunFiles: [AttachedFile]
    /// What the engine has confirmed that it holds.
    private var written: DraftContent
    /// Where it said that is, unless it has been given something since and hasn't said.
    private var state: State = .unknown
    /// The engine has said that the sign-in is over, which the session hears some time later: the
    /// store closes before the engine deletes its data, and that can take a while.
    private var isRefused = false
    /// What the last write or save failed with, if it did.
    private var problem: Problem?
    private var keeping: Task<Void, Never>?
    private var saving: Task<Void, Never>?
    /// What was last asked of the engine. The next waits for it, so the last change is kept last.
    private var last: Task<Void, Never>?

    /// The person has agreed to lose what it says, so it isn't kept again unless they go on with
    /// it.
    private var isLetGo = false

    /// It is on its way to being sent, so nothing else is asked of the engine meanwhile.
    private var isSending = false
    /// It has been sent, and is the outbox's now. Whatever the window still shows is kept no more,
    /// or it would become a second draft.
    private var isSent = false

    /// What came of sending it.
    public enum Sending: Equatable, Sendable {
        /// It goes once the server can be reached, or its text comes back as a draft.
        case sent
        /// It can't be sent as it is, and nothing has changed.
        case refused(SendRefusal)
        /// It couldn't be kept, or the sign-in has ended. `status` says more.
        case failed
    }

    private enum State {
        case unknown
        /// The engine holds nothing of it.
        case none
        case kept(DraftState)
    }

    private enum Problem {
        case tooLarge, failed
        /// Its Mailbox has gone, so nothing can be saved.
        case noMailbox
    }

    public nonisolated static let nothing = DraftContent(
        to: "", cc: "", bcc: "", subject: "", text: "")

    /// `opened` is what the engine has just given for it, or what a new one begins with: nothing.
    /// `isJustBegun` is whether that is a reply or a forward that has only begun, of which the engine
    /// keeps nothing yet.
    public init(
        session: Session, mailboxID: Uuid, id: Uuid, opened: DraftContent,
        files: [AttachedFile] = [], isJustBegun: Bool = false, pauses: Pauses = Pauses()
    ) {
        self.session = session
        engine = session.engine
        self.mailboxID = mailboxID
        self.id = id
        begun = isJustBegun ? opened : Self.nothing
        begunFiles = isJustBegun ? files : []
        written = opened
        self.files = files
        content = { opened }
        self.pauses = pauses
        readState()
        switch state {
        case .none: isNew = true
        // Its last save got nowhere, as when it is too large. Only another says why, or works.
        case .kept(let kept) where kept.place == .here: saveLater()
        case .kept, .unknown: break
        }
        showStatus()
        observe()
    }

    /// What closing the window now would lose.
    public enum Loss: Equatable, Sendable {
        case nothing
        /// Something on screen isn't kept, or may not be.
        case text
        /// All of it is kept here, but it shows nowhere, so it couldn't be opened again.
        case wayBack
    }

    /// It asks the engine afresh, since the sign-in can have ended since it last did.
    public var loss: Loss {
        readState()
        return lossNow
    }

    private var lossNow: Loss {
        if isSent { return .nothing }
        guard content().isSame(as: written) else { return .text }
        switch state {
        case .unknown: return isAsBegun(written) ? .nothing : .text
        case .none: return .nothing
        case .kept(let kept):
            // The store may go with the sign-in, so only the server's copy counts.
            if hasEnded { return kept.place == .server ? .nothing : .text }
            return kept.place == .here && !kept.isListed ? .wayBack : .nothing
        }
    }

    /// Whether the person has put nothing in it.
    private func isAsBegun(_ content: DraftContent) -> Bool {
        files == begunFiles && content.isSame(as: begun)
    }

    /// What it says and has, for whoever agrees to lose it.
    public var allOfIt: GivenUp { GivenUp(content: content(), files: files.map(\.id)) }

    /// Whether what Drafts has is another Device's now, and nothing written here since is saved
    /// apart from it. Then there is nothing of this one to delete.
    public var isReplaced: Bool {
        guard case .kept(let kept) = state else { return false }
        return kept.isReplaced
    }

    /// Whether deleting it would move it to Trash. Not once another Device has replaced it, with
    /// nothing written here saved apart from that, nor once it is there. It asks the engine afresh,
    /// and `status` then says which.
    public var canGoToTrash: Bool {
        refresh()
        return !isReplaced && !isInTrash
    }

    /// Whether deleting it is worth offering, as far as is known without asking the engine, for a
    /// menu. One that another Device has replaced must have text to be saved apart from that first.
    public var canBeDeleted: Bool {
        guard !hasEnded, !isInTrash, status != .new else { return false }
        guard isReplaced else { return true }
        guard status != .tooLarge, problem != .noMailbox else { return false }
        if case .kept(let kept) = state, kept.place == .here { return true }
        return !content().isSame(as: written)
    }

    // MARK: - Files

    /// The size of the largest file there is room for.
    public var room: UInt64 {
        guard case .kept(let kept) = state else { return Self.mostRoom }
        return kept.room
    }

    /// The room in a draft with nothing in it: 25 MB, less what base64 adds.
    private static let mostRoom: UInt64 = 19_150_000

    /// Attaches a file, once what it holds has been copied. Nothing else waits for that, unless it
    /// is part of what `add` does. Fails with an `EngineError`, and then the draft is as it was.
    @discardableResult
    public func attach(
        _ source: FileSource, name: String, contentType: String
    ) async throws -> AttachedFile {
        guard !hasEnded, !isSent, !isSending, let engine else { throw EngineError.SignedOut }
        let file = try await engine.attachFile(
            mailboxId: mailboxID, id: id, name: name, contentType: contentType, source: source)
        files.append(file)
        hasNewFiles()
        return file
    }

    /// Adds several files by one piece of work, which sending the draft and closing its window wait
    /// for.
    @discardableResult
    public func add(by work: @escaping @MainActor () async -> Void) -> Task<Void, Never> {
        let last = adding.last
        let task = Task {
            await last?.value
            await work()
        }
        adding.append(task)
        Task {
            await task.value
            adding.removeAll { $0 == task }
        }
        return task
    }

    /// Takes a file out. `restore` puts it back, until the window closes.
    @discardableResult
    public func remove(_ file: AttachedFile) -> Task<Void, Never>? {
        guard !hasEnded, !isSent, let engine, let at = files.firstIndex(of: file) else {
            return nil
        }
        files.remove(at: at)
        return change {
            try await engine.removeFile(mailboxId: $0.mailboxID, id: $0.id, file: file.id)
        } undo: {
            if !$0.files.contains(file) { $0.files.insert(file, at: min(at, $0.files.count)) }
        }
    }

    /// Puts back a file that was taken out, where it was.
    @discardableResult
    public func restore(_ file: AttachedFile, at index: Int) -> Task<Void, Never>? {
        guard !hasEnded, !isSent, let engine, !files.contains(file) else { return nil }
        files.insert(file, at: min(index, files.count))
        return change {
            try await engine.restoreFile(mailboxId: $0.mailboxID, id: $0.id, file: file.id)
        } undo: {
            $0.files.removeAll { $0 == file }
        }
    }

    /// Where what a file holds is, to be copied and never written.
    public func path(of file: AttachedFile) -> String? {
        guard !hasEnded, let engine else { return nil }
        return try? engine.filePath(mailboxId: mailboxID, id: id, file: file.id)
    }

    /// Makes a change to the files that shows already. If it can't be made, `undo` takes it back,
    /// and nothing that has been done to them since.
    private func change(
        _ work: @escaping @MainActor (DraftKeeper) async throws -> Void,
        undo: @escaping @MainActor (DraftKeeper) -> Void
    ) -> Task<Void, Never> {
        changing += 1
        // It says "Edited" from now on.
        saveLater()
        showStatus()
        return enqueue { keeper in
            do {
                try await work(keeper)
            } catch {
                undo(keeper)
                keeper.fail(error)
            }
            keeper.changing -= 1
            keeper.hasNewFiles()
        }
    }

    private func hasNewFiles() {
        isLetGo = false
        // Where the draft without them was no longer matters.
        state = .unknown
        readState()
        saveLater()
        showStatus()
    }

    /// Returns once no file is being copied in.
    public func addAll() async {
        while let last = adding.last {
            await last.value
            adding.removeAll { $0 == last }
        }
    }

    private var hasEnded: Bool {
        guard let engine, !isRefused else { return true }
        return session?.engine !== engine
    }

    /// The person has typed something.
    public func changed() {
        guard !hasEnded, !isSent else { return }
        isLetGo = false
        // Not put off by the next change, so that someone who never pauses loses little.
        if keeping == nil { keepLater() }
        saveLater()
        // Where the text before this was no longer matters.
        showStatus()
    }

    private func keepLater() {
        keeping = Task { [weak self, pauses] in
            guard (try? await pauses.keep()) != nil, !Task.isCancelled else { return }
            self?.keeping = nil
            await self?.enqueue { await $0.keep() }.value
        }
    }

    private func saveLater() {
        saving?.cancel()
        let size = if case .kept(let kept) = state { kept.length } else { UInt64(0) }
        saving = Task { [weak self, pauses] in
            guard (try? await pauses.save(size)) != nil, !Task.isCancelled else { return }
            self?.saving = nil
            await self?.enqueue { await $0.save() }.value
        }
    }

    /// Keeps and saves all of it now, what is typed meanwhile included, even if the last try got
    /// nowhere. Returns once that is done or can't be.
    public func finish() async {
        await addAll()
        repeat {
            endPauses()
            await enqueue { await $0.save() }.value
        } while !content().isSame(as: written) && problem == nil && !hasEnded && !isSent
    }

    /// Sends it, with what is on screen now. The window is to take no more text by then, nor to
    /// have a word that an input method is part-way through. `again` says that the person has agreed
    /// that a message that went already goes a second time.
    public func send(again: Bool = false) async -> Sending {
        await addAll()
        endPauses()
        isSending = true
        var outcome = Sending.failed
        await enqueue { outcome = await $0.sendNow(again: again) }.value
        isSending = false
        return outcome
    }

    /// What VoiceOver says once it has been sent, as its window closes.
    public var sentText: String {
        switch session?.status {
        case .offline: "It will be sent once you’re back online"
        case .upgradeRequired: "It will be sent once you update Posthouse"
        case .draftsWaiting, .failing: "It’s waiting to be sent"
        case .idle, .syncing, .connecting, nil: "Sending message"
        }
    }

    private func sendNow(again: Bool) async -> Sending {
        guard !hasEnded, !isSent, !isComposing(), let engine else { return .failed }
        await keep()
        guard content().isSame(as: written) else { return .failed }
        do {
            if again {
                try await engine.sendDraftAgain(mailboxId: mailboxID, id: id)
            } else {
                try await engine.sendDraft(mailboxId: mailboxID, id: id)
            }
            isSent = true
            endPauses()
            session?.reviewDroppedActions()
            return .sent
        } catch EngineError.SendRefused(let refusal) {
            return .refused(refusal)
        } catch EngineError.NotFound {
            problem = .noMailbox
        } catch {
            fail(error)
        }
        return .failed
    }

    /// As `finish()`, for a window that is about to go. A draft begun in it, with nothing in it
    /// now but what it was begun with, is deleted for good instead, as if it had never been begun.
    public func finishToLeave() async {
        await addAll()
        guard isNew, isAsBegun(content()) else { return await finish() }
        endPauses()
        await enqueue { await $0.takeOut() }.value
    }

    private func endPauses() {
        keeping?.cancel()
        saving?.cancel()
        (keeping, saving) = (nil, nil)
    }

    private func takeOut() async {
        readState()
        guard isAsBegun(content()), !hasEnded, !isSent, let engine, let session,
            case .kept = state
        else { return }
        // The engine sees that only what was saved here goes, and not what another Device has made
        // of it.
        do {
            if await !session.actions.deleteEmptied(draft: id, mailboxID: mailboxID) {
                // As while signing out. What has been typed since is still erased.
                try await engine.discardDraft(mailboxId: mailboxID, id: id)
            }
            written = begun
            problem = nil
        } catch {
            fail(error)
        }
        readState()
    }

    /// Lets go of the files that were taken out, as the window closes and with it the way to put
    /// them back.
    public func forgetRemovedFiles() async {
        try? await engine?.forgetRemovedFiles(id: id)
    }

    /// Forgets what is kept here, once the person has agreed to lose the way back to it.
    public func discard() async {
        isLetGo = true
        await enqueue { keeper in
            try? await keeper.engine?.discardDraft(mailboxId: keeper.mailboxID, id: keeper.id)
        }.value
    }

    private func enqueue(
        _ work: @escaping @MainActor (DraftKeeper) async -> Void
    ) -> Task<Void, Never> {
        let task = Task { [last] in
            await last?.value
            await work(self)
            refresh()
        }
        last = task
        return task
    }

    private func keep() async {
        let content = content()
        guard !content.isSame(as: written), !hasEnded, !isSent, let engine else { return }
        do {
            try await engine.writeDraft(mailboxId: mailboxID, id: id, content: content)
            written = content
            problem = nil
        } catch {
            fail(error)
        }
        // Whatever was said meanwhile may be of the text before.
        state = .unknown
        readState()
    }

    private func save() async {
        await keep()
        guard content().isSame(as: written), !isComposing(), !hasEnded, !isSent, let engine
        else { return }
        // Only what the engine has said is here alone, or hasn't said, needs a save.
        let needsSave =
            switch state {
            case .kept(let kept): kept.place == .here
            case .none: false
            case .unknown: true
            }
        guard needsSave else {
            // As once a change that couldn't be kept has been undone.
            problem = nil
            return
        }
        do {
            try await engine.saveDraft(mailboxId: mailboxID, id: id)
            problem = nil
        } catch EngineError.DraftTooLarge {
            problem = .tooLarge
        } catch EngineError.NotFound {
            // The text is kept here, and is saved if that comes back.
            problem = .noMailbox
        } catch {
            fail(error)
        }
        readState()
    }

    private func fail(_ error: any Error) {
        // If the sign-in is over, the session is about to say so.
        if problem != .failed, error as? EngineError != .SignedOut {
            session?.report(.error, "couldn't keep a draft: \(error)")
        }
        problem = .failed
        saveLater()
    }

    private func observe() {
        withObservationTracking {
            _ = session?.viewsChange
            _ = session?.status
            _ = session?.engine
            _ = session?.uploadsChange
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self else { return }
                self.refresh()
                if self.hasEnded || self.isSent { self.endPauses() } else { self.observe() }
            }
        }
    }

    /// Asks the engine where the draft is. If it can't say, what it last said stands.
    private func readState() {
        guard !hasEnded, !isSent, let engine else { return }
        do {
            let kept = try engine.draftState(mailboxId: mailboxID, id: id)
            state = kept.map { .kept($0) } ?? .none
            // It can have been forgotten under a window opened on it again meanwhile, whose text is
            // then nowhere else. Then it is what it began with, as before its first change.
            if kept == nil {
                written = begun
                // Unless the first change to them is still on its way there.
                if changing == 0 { files = begunFiles }
            }
            upload = kept.flatMap { kept in
                engine.uploads().first {
                    $0.mailboxId == mailboxID && $0.messageId == kept.messageId
                }
            }
        } catch EngineError.SignedOut {
            isRefused = true
        } catch {
            session?.report(.warn, "couldn't read how far a draft has got: \(error)")
        }
    }

    private func refresh() {
        guard !isSent else { return }
        readState()
        if case .none = state, !isLetGo, !isSending, saving == nil, !content().isSame(as: written) {
            saveLater()
        }
        showStatus()
    }

    private func showStatus() {
        let wasInTrash = isInTrash
        isInTrash = isInTrashNow
        let now = statusNow
        guard now != status || isInTrash != wasInTrash else { return }
        status = now
        onStatus()
        // No more can be typed, so what was goes to Trash with it, without waiting for a pause.
        if isInTrash, !wasInTrash { Task { await finish() } }
    }

    private var isInTrashNow: Bool {
        guard !hasEnded else { return false }
        return switch state {
        case .unknown: isInTrash
        case .none: false
        case .kept(let kept): kept.inTrash && !kept.isReplaced
        }
    }

    private var statusNow: DraftStatus {
        if hasEnded { return .ended }
        // Not once the text is back to what is kept.
        if problem == .failed, lossNow == .text { return .failed }
        // Said at once, since only taking something out helps.
        if case .kept(let kept) = state, kept.isTooLarge { return .tooLarge }
        // Until the pause is over there is nothing to say of where it is. The text is compared
        // last, since there may be a great deal of it.
        if keeping != nil || saving != nil || isComposing() || !content().isSame(as: written) {
            return .edited
        }
        if problem == .tooLarge { return .tooLarge }
        switch state {
        case .unknown: return .edited
        case .none: return .new
        case .kept(let kept):
            if isInTrash, kept.place != .here { return .inTrash }
            // What Drafts has is the other's, wherever this one's text got to.
            if kept.isReplaced, kept.place != .here { return .replaced }
            switch kept.place {
            case .server: return .saved
            case .here: return .here
            case .replaced: return .replaced
            case .waiting: break
            }
        }
        return switch session?.status {
        case .offline: .offline
        case .draftsWaiting, .failing, .upgradeRequired: .waiting
        default: .saving
        }
    }
}

extension DraftContent {
    /// Whether every character is the same. `==` is slow over a very long text that AppKit holds,
    /// since it looks for characters written in two ways.
    func isSame(as other: DraftContent) -> Bool {
        [\DraftContent.subject, \.to, \.cc, \.bcc, \.text].allSatisfy {
            (self[keyPath: $0] as NSString).isEqual(other[keyPath: $0] as NSString)
        }
    }
}
