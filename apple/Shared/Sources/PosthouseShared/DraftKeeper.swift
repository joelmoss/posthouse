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
        case .tooLarge, .failed, .ended: true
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
    /// Gives what has been typed, or nil while an input method is part-way through a word, whose
    /// text isn't what the person means yet.
    public var content: () -> DraftContent? = { nil }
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

    /// Whether closing it now may lose something typed.
    public var mayLoseText: Bool { hasFailed || hasEnded && !wasSafe }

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

    /// Keeps and saves all of it now, and returns once that is done.
    public func finish() async {
        keeping?.cancel()
        keeping = nil
        saving?.cancel()
        await enqueue { await $0.save() }.value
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
        guard let content = content() else {
            // Once the word is done, or at the next change.
            if keeping == nil { keepLater() }
            return
        }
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
        guard !hasEnded, !isChanged, isUnsaved, let engine else {
            // A word still being composed, or a disk that is full: soon again.
            if isChanged, !hasEnded { saveLater() }
            return
        }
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
        wasSafe = !isChanged && [.new, .saved, .inTrash].contains(status)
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
        let now = statusNow
        guard now != status else { return }
        status = now
        onStatus()
    }

    private var statusNow: DraftStatus {
        if hasEnded { return .ended }
        if hasFailed { return .failed }
        if isTooLarge { return .tooLarge }
        let kept = (try? engine?.draftState(mailboxId: mailboxID, id: id)) ?? nil
        guard let kept else { return isChanged ? .edited : .new }
        if isChanged || isUnsaved { return .edited }
        if kept.inTrash { return .inTrash }
        if kept.onServer { return .saved }
        return switch session?.status {
        case .offline: .offline
        case .failing, .upgradeRequired: .waiting
        default: .saving
        }
    }
}
