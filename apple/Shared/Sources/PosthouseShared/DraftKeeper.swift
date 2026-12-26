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
    case saved
    /// Saved, and in Trash, as when another Mac deleted it.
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
        case .waiting: "Kept on this Mac. Posthouse can’t sync right now."
        case .here: "Kept on this Mac only. Choose File > Save to try again."
        case .saved: "Saved in Drafts"
        case .inTrash: "Saved. This draft is in Trash."
        case .tooLarge: "Too large to sync. It’s kept on this Mac only."
        case .failed: "Couldn’t be saved. Copy your text somewhere safe."
        case .ended: "You’re signed out, so this can’t be saved. Copy what you need."
        }
    }

    /// Whether the person has something to do about it.
    public var isWarning: Bool {
        switch self {
        case .here, .tooLarge, .failed, .ended: true
        default: false
        }
    }
}

/// Keeps what is typed into one draft. It is on this Mac within a second or so of a change, and
/// saved to the server after a pause, or at once when its window closes.
///
/// It only ever reads what the person has typed. Nothing that syncs is put in its place.
@MainActor
public final class DraftKeeper {
    /// How long it waits. Tests end each wait when they like.
    public struct Pauses: Sendable {
        /// From the first change not kept, until it is.
        public var keep: @Sendable () async throws -> Void
        /// From the last change, until the draft is saved to the server.
        public var save: @Sendable () async throws -> Void

        public init(
            keep: @escaping @Sendable () async throws -> Void = {
                try await Task.sleep(for: .milliseconds(700))
            },
            save: @escaping @Sendable () async throws -> Void = {
                try await Task.sleep(for: .seconds(4))
            }
        ) {
            self.keep = keep
            self.save = save
        }
    }

    public let mailboxID: Uuid
    /// What the engine calls the draft, which stays the same whatever becomes of its Message.
    public let id: Uuid
    /// Gives what has been typed, without any word an input method is part-way through, which isn't
    /// what the person means yet. Such a word is another change once it is done.
    public var content: () -> DraftContent = {
        DraftContent(to: "", cc: "", bcc: "", subject: "", text: "")
    }
    public private(set) var status = DraftStatus.new
    /// Called when `status` changes.
    public var onStatus: () -> Void = {}

    private weak var session: Session?
    /// The one it was begun with. The next sign-in's is never given this text: it may be someone
    /// else's.
    private weak var engine: Engine?
    private let pauses: Pauses
    /// Typed since it was last kept here.
    private var isChanged = false
    /// Kept here since it was last saved.
    private var isUnsaved = false
    /// What the engine last said of it. Kept when the engine can't say.
    private var kept: DraftState?
    private var isTooLarge = false
    private var hasFailed = false
    private var hasEnded = false
    /// Whether the server had all of it as the sign-in ended, whose store may have been deleted.
    private var wasSafe = true
    private var keeping: Task<Void, Never>?
    private var saving: Task<Void, Never>?
    /// What was last asked of the engine. The next waits for it, so the last change is kept last.
    private var last: Task<Void, Never>?

    public init(session: Session, mailboxID: Uuid, id: Uuid, pauses: Pauses = Pauses()) {
        self.session = session
        engine = session.engine
        self.mailboxID = mailboxID
        self.id = id
        self.pauses = pauses
        refresh()
        observe()
    }

    /// What closing the window now would lose.
    public enum Loss: Equatable, Sendable {
        case nothing
        /// Something typed isn't kept, or may not be since the sign-in ended.
        case text
        /// All of it is kept here, but it shows nowhere, so it couldn't be opened again.
        case wayBack
    }

    public var loss: Loss {
        if hasEnded { return wasSafe ? .nothing : .text }
        if isChanged || hasFailed { return .text }
        if let kept, kept.place == .here, !kept.isListed { return .wayBack }
        return .nothing
    }

    /// The person has typed something.
    public func changed() {
        guard !hasEnded else { return }
        (isChanged, isUnsaved) = (true, true)
        // Not put off by the next change, so that someone who never pauses loses little.
        if keeping == nil { keepLater() }
        saveLater()
        refresh()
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
        saving = Task { [weak self, pauses] in
            guard (try? await pauses.save()) != nil, !Task.isCancelled else { return }
            await self?.enqueue { await $0.save() }.value
        }
    }

    /// Keeps and saves all of it now, what is typed meanwhile included, and returns once that is
    /// done or can't be.
    public func finish() async {
        repeat {
            keeping?.cancel()
            keeping = nil
            saving?.cancel()
            await enqueue { await $0.save() }.value
        } while isChanged && !hasFailed && !hasEnded
    }

    /// The person asks for it to be saved, even if the last try got nowhere.
    public func saveAgain() async {
        if kept?.place == .here { isUnsaved = true }
        await finish()
    }

    /// Forgets what is kept here, once the person has agreed to lose the way back to it.
    public func discard() async {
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
        guard isChanged, !hasEnded else { return }
        guard let engine else { return end() }
        let content = content()
        isChanged = false
        do {
            try await engine.writeDraft(mailboxId: mailboxID, id: id, content: content)
            hasFailed = false
        } catch EngineError.SignedOut {
            isChanged = true
            end()
        } catch {
            isChanged = true
            fail(error)
        }
    }

    private func save() async {
        await keep()
        guard !hasEnded, !isChanged, isUnsaved, let engine else { return }
        isUnsaved = false
        do {
            try await engine.saveDraft(mailboxId: mailboxID, id: id)
            (isTooLarge, hasFailed) = (false, false)
        } catch EngineError.DraftTooLarge {
            isTooLarge = true
        } catch EngineError.SignedOut {
            end()
        } catch EngineError.NotFound {
            // Its Mailbox has gone. The text is kept here, and is saved if that comes back.
        } catch {
            isUnsaved = true
            fail(error)
        }
    }

    private func fail(_ error: any Error) {
        if !hasFailed { session?.report(.error, "couldn't keep a draft: \(error)") }
        hasFailed = true
        saveLater()
    }

    private func end() {
        guard !hasEnded else { return }
        hasEnded = true
        let isOnServer = kept.map { $0.place == .server } ?? true
        wasSafe = !isChanged && !isUnsaved && !hasFailed && isOnServer
        keeping?.cancel()
        saving?.cancel()
    }

    private func observe() {
        withObservationTracking {
            _ = session?.viewsChange
            _ = session?.status
            _ = session?.engine
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self else { return }
                if self.session?.engine !== self.engine || self.engine == nil { self.end() }
                self.refresh()
                if !self.hasEnded { self.observe() }
            }
        }
    }

    private func refresh() {
        do {
            if let engine, !hasEnded {
                kept = try engine.draftState(mailboxId: mailboxID, id: id)
            }
        } catch {
            // It is as it last was, for all anyone knows.
        }
        let now = statusNow
        guard now != status else { return }
        status = now
        onStatus()
    }

    private var statusNow: DraftStatus {
        if hasEnded { return .ended }
        if hasFailed { return .failed }
        if isTooLarge { return .tooLarge }
        guard let kept else { return isChanged ? .edited : .new }
        if isChanged || isUnsaved { return .edited }
        switch kept.place {
        case .server: return kept.inTrash ? .inTrash : .saved
        case .here: return .here
        case .waiting: break
        }
        return switch session?.status {
        case .offline: .offline
        case .failing, .upgradeRequired: .waiting
        default: .saving
        }
    }
}
