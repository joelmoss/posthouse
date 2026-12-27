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
    /// The server had it, and another Device has replaced or deleted it since.
    case replaced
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
        case .replaced: "Changed or deleted on another device. Keep writing to keep this too."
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
///
/// Whether the text is safe is never noted. `loss` works it out, from what is on screen and what the
/// engine has said it holds.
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
    /// Gives what is on screen, without any word an input method is part-way through, which isn't
    /// what the person means yet. Such a word is another change once it is done.
    public var content: () -> DraftContent
    public private(set) var status = DraftStatus.new
    /// Called when `status` changes.
    public var onStatus: () -> Void = {}

    private weak var session: Session?
    /// The one it was begun with. The next sign-in's is never given this text: it may be someone
    /// else's.
    private weak var engine: Engine?
    private let pauses: Pauses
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

    private enum State {
        case unknown
        /// The engine holds nothing of it.
        case none
        case kept(DraftState)
    }

    private enum Problem { case tooLarge, failed }

    public static let nothing = DraftContent(to: "", cc: "", bcc: "", subject: "", text: "")

    /// `opened` is what the engine has just given for it, or what a new one begins with: nothing.
    public init(
        session: Session, mailboxID: Uuid, id: Uuid, opened: DraftContent,
        pauses: Pauses = Pauses()
    ) {
        self.session = session
        engine = session.engine
        self.mailboxID = mailboxID
        self.id = id
        written = opened
        content = { opened }
        self.pauses = pauses
        refresh()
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
        guard content() == written else { return .text }
        switch state {
        case .unknown: return written == Self.nothing ? .nothing : .text
        case .none: return .nothing
        case .kept(let kept):
            // The store may go with the sign-in, so only the server's copy counts.
            if hasEnded { return kept.place == .server ? .nothing : .text }
            return kept.place == .here && !kept.isListed ? .wayBack : .nothing
        }
    }

    private var hasEnded: Bool {
        guard let engine, !isRefused else { return true }
        return session?.engine !== engine
    }

    /// The person has typed something.
    public func changed() {
        guard !hasEnded else { return }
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
            self?.saving = nil
            await self?.enqueue { await $0.save() }.value
        }
    }

    /// Keeps and saves all of it now, what is typed meanwhile included, even if the last try got
    /// nowhere. Returns once that is done or can't be.
    public func finish() async {
        repeat {
            keeping?.cancel()
            saving?.cancel()
            (keeping, saving) = (nil, nil)
            await enqueue { await $0.save() }.value
        } while content() != written && problem == nil && !hasEnded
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
        let content = content()
        guard content != written, !hasEnded, let engine else { return }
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
        guard content() == written, !hasEnded, let engine else { return }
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
            // Its Mailbox has gone. The text is kept here, and is saved if that comes back.
            problem = nil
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
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self else { return }
                self.refresh()
                if self.hasEnded {
                    self.keeping?.cancel()
                    self.saving?.cancel()
                } else {
                    self.observe()
                }
            }
        }
    }

    /// Asks the engine where the draft is. If it can't say, what it last said stands.
    private func readState() {
        guard !hasEnded, let engine else { return }
        do {
            let kept = try engine.draftState(mailboxId: mailboxID, id: id)
            state = kept.map { .kept($0) } ?? .none
        } catch EngineError.SignedOut {
            isRefused = true
        } catch {
            session?.report(.warn, "couldn't read how far a draft has got: \(error)")
        }
    }

    private func refresh() {
        readState()
        let now = statusNow
        guard now != status else { return }
        status = now
        onStatus()
    }

    private var statusNow: DraftStatus {
        if hasEnded { return .ended }
        switch problem {
        // Not once the text is back to what is kept.
        case .failed where lossNow == .text: return .failed
        case .tooLarge where content() == written: return .tooLarge
        case .failed, .tooLarge, nil: break
        }
        // Until the pause is over there is nothing to say of where it is.
        if content() != written || keeping != nil || saving != nil { return .edited }
        switch state {
        case .unknown: return .edited
        case .none: return .new
        case .kept(let kept):
            switch kept.place {
            case .server: return kept.inTrash ? .inTrash : .saved
            case .here: return .here
            case .replaced: return .replaced
            case .waiting: break
            }
        }
        return switch session?.status {
        case .offline: .offline
        case .failing, .upgradeRequired: .waiting
        default: .saving
        }
    }
}
