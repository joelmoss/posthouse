import Foundation
import Observation

/// The Thread the reader shows: its Messages, oldest first, which of them
/// are open, and each open one's body.
///
/// A Thread is shown from when it is opened until another is, or the reader is closed, even after it
/// leaves its View. Its Messages are read again whenever a View changes, so new mail in it appears.
/// The newest Message is open; earlier ones open when clicked. A body is asked of the engine only
/// once its Message opens.
@MainActor
public final class Reader {
    /// A body, as far as the reader has it.
    public enum BodyState: Equatable, Sendable {
        case loading
        case loaded(Body)
        case failed(BodyFailure)
    }

    /// Why a body couldn't be shown.
    public enum BodyFailure: Equatable, Sendable {
        /// Not downloaded yet, and the server can't be reached.
        case offline
        /// The Message has gone from the server.
        case gone
        /// Something else went wrong, and has been reported.
        case broken
    }

    /// The Mailbox and Thread shown, or nil before one is opened.
    public private(set) var shown: (mailboxID: Uuid, threadID: Uuid)?
    /// The shown Thread's Messages, oldest first.
    public private(set) var messages: [Message] = []
    /// The shown Mailbox's primary address, which headers call "me".
    public private(set) var primaryAddress: String?
    /// Called when the Thread shown, or its Messages, change.
    public var onReload: (() -> Void)?
    /// Called when one Message opens or closes, or its body changes.
    public var onMessageChange: ((Uuid) -> Void)?

    /// The Messages whose bodies are on screen now, as the view says. One that stays for a second
    /// becomes Read.
    public var onScreen: Set<Uuid> = [] {
        didSet { if onScreen != oldValue { watchReading() } }
    }

    private let session: Session
    /// Waits for as long as a body must be on screen. Tests end it when they like.
    private let readingTime: @Sendable () async throws -> Void
    /// The unread Messages on screen, each waiting to become Read, or whose wait is over. One that
    /// couldn't be marked waits again once it has left the screen and come back.
    private var reading: [Uuid: Task<Void, Never>] = [:]
    /// Messages that have been Read since they were opened, on screen or not. If one is unread now,
    /// someone marked it so, and it stays that way.
    private var beenRead: Set<Uuid> = []
    private var open: Set<Uuid> = []
    private var bodies: [Uuid: BodyState] = [:]
    /// Messages whose remote content is allowed, for this open only.
    private var remoteAllowed: Set<Uuid> = []
    /// Each Message's latest body request, so an older one that ends late
    /// is dropped.
    private var requests: [Uuid: Int] = [:]
    private var nextRequest = 0

    /// A reader with no Thread shown, which follows the session's changes.
    public init(
        session: Session,
        readingTime: @escaping @Sendable () async throws -> Void = {
            try await Task.sleep(for: .seconds(1))
        }
    ) {
        self.session = session
        self.readingTime = readingTime
        observe()
    }

    /// The subject of the Thread's newest Message.
    public var subject: String? {
        messages.last.map { $0.subject.isEmpty ? "No Subject" : $0.subject }
    }

    /// Whether the Message shows its body, rather than one line.
    public func isOpen(_ messageID: Uuid) -> Bool {
        open.contains(messageID)
    }

    /// The Message's body, or nil while it is closed.
    public func body(of messageID: Uuid) -> BodyState? {
        bodies[messageID]
    }

    /// Whether the Message's body asked for remote content the reader hid.
    public func hidesRemoteContent(of messageID: Uuid) -> Bool {
        guard case .loaded(let body) = bodies[messageID] else { return false }
        return body.hasRemoteContent && !remoteAllowed.contains(messageID)
    }

    /// Shows a Thread, with its newest Message open. The Thread already
    /// shown stays as it is, with the Messages opened and images loaded.
    public func open(mailboxID: Uuid, threadID: Uuid) {
        // A read that came back empty, as a busy store's can, reads again.
        if let shown, shown == (mailboxID, threadID), !messages.isEmpty { return }
        forgetThread()
        shown = (mailboxID, threadID)
        primaryAddress = readPrimaryAddress(of: mailboxID)
        messages = read(mailboxID: mailboxID, threadID: threadID) ?? []
        if let newest = messages.last {
            openMessage(newest.id)
        }
        onReload?()
    }

    /// Shows no Thread, as before one is opened.
    public func close() {
        guard shown != nil else { return }
        forgetThread()
        onReload?()
    }

    private func forgetThread() {
        shown = nil
        primaryAddress = nil
        messages = []
        open = []
        bodies = [:]
        remoteAllowed = []
        requests = [:]
        onScreen = []
    }

    /// Opens a closed Message, or closes an open one. The only Message of a
    /// Thread stays open.
    public func toggle(_ messageID: Uuid) {
        guard messages.contains(where: { $0.id == messageID }) else { return }
        if open.contains(messageID) {
            guard messages.count > 1 else { return }
            open.remove(messageID)
            onMessageChange?(messageID)
        } else {
            openMessage(messageID)
        }
    }

    /// Loads the Message's remote images, for this open only.
    public func loadImages(of messageID: Uuid) {
        guard open.contains(messageID), !remoteAllowed.contains(messageID) else { return }
        remoteAllowed.insert(messageID)
        // The body without them stays until the one with them arrives.
        loadBody(messageID)
        onMessageChange?(messageID)
    }

    /// Asks for a body that failed again.
    public func retry(_ messageID: Uuid) {
        guard open.contains(messageID), case .failed = bodies[messageID] else { return }
        bodies[messageID] = .loading
        onMessageChange?(messageID)
        loadBody(messageID)
    }

    // MARK: - Bodies

    private func openMessage(_ messageID: Uuid) {
        open.insert(messageID)
        beenRead.remove(messageID)
        noteRead()
        if bodies[messageID] == nil || bodies[messageID] == .failed(.offline) {
            bodies[messageID] = .loading
            loadBody(messageID)
        }
        onMessageChange?(messageID)
    }

    private func loadBody(_ messageID: Uuid) {
        guard let engine = session.engine else { return }
        nextRequest += 1
        let request = nextRequest
        requests[messageID] = request
        let allowRemote = remoteAllowed.contains(messageID)
        Task { [weak self] in
            let state: BodyState
            do {
                state = .loaded(
                    try await engine.body(messageId: messageID, allowRemote: allowRemote))
            } catch EngineError.Offline {
                state = .failed(.offline)
            } catch EngineError.NotFound {
                state = .failed(.gone)
            } catch EngineError.SignedOut {
                return
            } catch {
                self?.session.report(.error, "couldn't read a body: \(error)")
                state = .failed(.broken)
            }
            guard let self, self.requests[messageID] == request else { return }
            self.requests[messageID] = nil
            // A body that couldn't load images keeps the one it has.
            if case .failed = state, case .loaded = self.bodies[messageID] {
                self.remoteAllowed.remove(messageID)
                self.onMessageChange?(messageID)
                return
            }
            self.bodies[messageID] = state
            self.onMessageChange?(messageID)
        }
    }

    // MARK: - Marking as Read

    /// Notes which open Messages are Read.
    private func noteRead() {
        for message in messages where message.flags.contains(.read) && open.contains(message.id) {
            beenRead.insert(message.id)
        }
    }

    /// Starts the wait for each unread Message whose body has come on screen, and ends it for each
    /// that has left, or has been Read. All end while signing out, and start again if that fails.
    private func watchReading() {
        noteRead()
        let waiting = session.takesChanges ? onScreen.subtracting(beenRead) : []
        for (id, wait) in reading where !waiting.contains(id) {
            wait.cancel()
            reading[id] = nil
        }
        guard let mailboxID = shown?.mailboxID else { return }
        for id in waiting where reading[id] == nil {
            reading[id] = Task { [weak self, readingTime] in
                guard (try? await readingTime()) != nil, !Task.isCancelled, let self else { return }
                let kept = await self.session.actions.markRead(
                    mailboxID: mailboxID, messageID: id)
                if kept, !Task.isCancelled { self.beenRead.insert(id) }
            }
        }
    }

    // MARK: - Hearing the engine

    private func observe() {
        withObservationTracking {
            _ = session.viewsChange
            _ = session.status
            _ = session.isSigningOut
        } onChange: { [weak self] in
            Task { @MainActor in self?.sessionChanged() }
        }
    }

    private func sessionChanged() {
        defer { observe() }
        threadChanged()
        watchReading()
        // Back online: bodies that couldn't download try again.
        if case .idle = session.status {
            for id in open where bodies[id] == .failed(.offline) {
                retry(id)
            }
        }
    }

    /// Reads the Thread again. New Messages open, as the newest does, and
    /// Messages that went are dropped; the rest keep their state.
    private func threadChanged() {
        guard let shown, let read = read(mailboxID: shown.mailboxID, threadID: shown.threadID),
            read != messages
        else { return }
        let before = Set(messages.map(\.id))
        let after = Set(read.map(\.id))
        messages = read
        for gone in before.subtracting(after) {
            open.remove(gone)
            bodies[gone] = nil
            remoteAllowed.remove(gone)
            requests[gone] = nil
        }
        for message in read where !before.contains(message.id) {
            openMessage(message.id)
        }
        // The newest is open whenever none is, as when the open one went.
        if open.isEmpty, let newest = read.last {
            openMessage(newest.id)
        }
        onReload?()
    }

    private func readPrimaryAddress(of mailboxID: Uuid) -> String? {
        guard let engine = session.engine else { return nil }
        let mailboxes = try? engine.mailboxes()
        return mailboxes?.first { $0.id == mailboxID }?.primaryAddress
    }

    /// The Thread's Messages, or nil when the read failed.
    private func read(mailboxID: Uuid, threadID: Uuid) -> [Message]? {
        guard let engine = session.engine else { return nil }
        do {
            return try engine.thread(mailboxId: mailboxID, threadId: threadID)
        } catch EngineError.SignedOut {
            return nil
        } catch {
            session.report(.error, "couldn't read a Thread: \(error)")
            return nil
        }
    }
}
