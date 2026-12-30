import Foundation
import Observation

/// The Thread the reader shows: its Messages, oldest first, which of them
/// are open, and each open one's body.
///
/// A Thread is shown from when it is opened until another is, or the reader is closed, even after it
/// leaves its View. Its Messages are read again whenever a View changes, so new mail in it appears.
/// If they have all gone to another Thread, as when one is marked as Junk, it shows that Thread. So
/// it does if the list follows one there, in the View the reader's Thread was opened from.
/// The newest Message is open; earlier ones open when clicked. A body is asked of the engine only
/// once its Message opens.
///
/// A Thread opened from the Trash View shows its Messages in Trash, and one opened from any other
/// shows the rest. Those it leaves out are counted on one line, which shows them too when clicked.
/// If all the Thread's mail is on the other side, it shows that instead.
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
    /// The Messages on show, oldest first.
    public private(set) var messages: [Message] = []
    /// Whether the Thread is shown for its Messages in Trash, rather than for the rest.
    public private(set) var inTrash = false
    /// Those Messages, oldest first.
    public private(set) var mainMessages: [Message] = []
    /// The part of the Thread that a command on it is for. One opened from the Junk View is for its
    /// Messages in Junk, while it has any, and one opened from any other is for the rest.
    public var part: ThreadPart {
        if inTrash { return .trash }
        let inJunk = mainMessages.filter(isInJunk)
        if inJunk.isEmpty { return .rest }
        return openedRole == .junk || inJunk.count == mainMessages.count ? .junk : .rest
    }
    /// The Messages of that part, oldest first.
    public var partMessages: [Message] {
        switch part {
        case .trash: mainMessages
        case .junk: mainMessages.filter(isInJunk)
        case .rest: mainMessages.filter { !isInJunk($0) }
        }
    }
    /// How many Messages of the Thread are on the other side of Trash.
    public var otherCount: Int { thread.count - mainMessages.count }
    /// Whether those are on show too.
    public private(set) var showsOthers = false
    /// The shown Mailbox's primary address, which headers call "me".
    public private(set) var primaryAddress: String?
    /// Called when the Thread shown, or its Messages, change.
    public var onReload: (() -> Void)?
    /// The Thread that the list is about to select in place of the one shown, if any. The two hear
    /// of a change in either order.
    public var successor: ((_ threadID: Uuid, _ view: MailView) -> Uuid?)?
    /// Called when one Message opens or closes, or its body changes.
    public var onMessageChange: ((Uuid) -> Void)?

    /// The Messages whose bodies are on screen now, as the view says. One that stays for a second
    /// becomes Read.
    public var onScreen: Set<Uuid> = [] {
        didSet { if onScreen != oldValue { watchReading() } }
    }

    /// What those Messages have attached.
    public let attachments: MessageAttachments
    private let session: Session
    /// All the Thread's Messages, oldest first.
    private var thread: [Message] = []
    /// The Mailbox's Trash, if it has one.
    private var trash: Uuid?
    /// Its Junk.
    private var junk: Uuid?
    /// Its Drafts.
    private var drafts: Uuid?
    /// Whether it was opened from the Trash View. `inTrash` can change while the Thread is read.
    public var openedFromTrash: Bool { openedRole == .trash }
    /// The View it was opened from, and what that View's Label is, if it is a System label.
    private var openedView: MailView?
    private var openedRole: LabelRole?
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
    /// Which raw message each body is of.
    private var bodyRaws: [Uuid: String] = [:]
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
        attachments = MessageAttachments(session: session)
        observe()
    }

    /// The subject of the newest Message the Thread is shown for.
    public var subject: String? {
        mainMessages.last.map { $0.subject.isEmpty ? "No Subject" : $0.subject }
    }

    /// The line that stands for the other Messages, such as "3 messages in Trash", or nil for none.
    public var othersText: String? {
        guard otherCount > 0 else { return nil }
        let messages = otherCount == 1 ? "1 message" : "\(otherCount) messages"
        return inTrash ? "\(messages) not in Trash" : "\(messages) in Trash"
    }

    public func isInTrash(_ message: Message) -> Bool {
        message.isIn(trash)
    }

    public func isInJunk(_ message: Message) -> Bool {
        message.isIn(junk)
    }

    /// Whether the Message is a draft, which its writer can go on with. One in Trash must come out
    /// first, and one that waits to be sent can only be read.
    public func isDraft(_ message: Message) -> Bool {
        message.isIn(drafts) && !isInTrash(message) && !message.isSending
    }

    /// What to say over a Message that waits to be sent, or nil for any other.
    public func sendingText(of message: Message) -> String? {
        guard message.isSending else { return nil }
        let why =
            switch session.status {
            case .idle, .syncing, .connecting: ""
            case .offline: "It goes once you’re back online."
            case .upgradeRequired: "It goes once you update Posthouse."
            case .draftsWaiting, .failing: "Posthouse can’t send it right now."
            }
        guard !why.isEmpty else { return "Waiting to send" }
        return "Waiting to send. \(why) To stop it, delete it."
    }

    /// Whether the Mailbox has a Junk to mark mail as.
    public var hasJunk: Bool { junk != nil }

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
    /// shown stays as it is, with the Messages opened and images loaded. `role` is that of the
    /// View's Label.
    public func open(
        mailboxID: Uuid, threadID: Uuid, view: MailView? = nil, role: LabelRole? = nil
    ) {
        // A read that came back empty, as a busy store's can, reads again.
        if let shown, shown == (mailboxID, threadID), openedFromTrash == (role == .trash),
            !messages.isEmpty
        {
            guard openedView != view || openedRole != role else { return }
            (openedView, openedRole) = (view, role)
            onReload?()
            return
        }
        forgetThread()
        shown = (mailboxID, threadID)
        (openedView, openedRole) = (view, role)
        primaryAddress = readPrimaryAddress(of: mailboxID)
        if let read = read(mailboxID: mailboxID, threadID: threadID) {
            (thread, trash, junk, drafts) = read
        }
        arrange()
        openNewestIfNoneIs()
        onReload?()
    }

    /// Shows the Messages on the other side of Trash among the rest, or hides them again. Where
    /// they are doesn't change.
    public func toggleOthers() {
        guard otherCount > 0 else { return }
        showsOthers.toggle()
        arrange()
        openNewestIfNoneIs()
        onReload?()
    }

    /// Works out which Messages are on show.
    private func arrange() {
        let (trashed, kept) = (thread.filter(isInTrash), thread.filter { !isInTrash($0) })
        inTrash = openedFromTrash ? !trashed.isEmpty : kept.isEmpty && !thread.isEmpty
        mainMessages = inTrash ? trashed : kept
        if otherCount == 0 { showsOthers = false }
        messages = showsOthers ? thread : mainMessages
    }

    /// The newest is open whenever none on show is, as when the open one went.
    private func openNewestIfNoneIs() {
        guard !messages.contains(where: { isOpen($0.id) }), let newest = mainMessages.last else {
            return
        }
        openMessage(newest.id)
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
        (openedView, openedRole) = (nil, nil)
        thread = []
        (trash, junk, drafts) = (nil, nil, nil)
        showsOthers = false
        arrange()
        open = []
        bodies = [:]
        bodyRaws = [:]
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
        guard let engine = session.engine, let mailboxID = shown?.mailboxID else { return }
        nextRequest += 1
        let request = nextRequest
        requests[messageID] = request
        let allowRemote = remoteAllowed.contains(messageID)
        let raw = thread.first { $0.id == messageID }?.raw
        Task { [weak self] in
            let state: BodyState
            do {
                state = .loaded(
                    try await engine.body(
                        mailboxId: mailboxID, messageId: messageID, allowRemote: allowRemote))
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
            // A body that couldn't load images keeps the one it has, unless that is of a draft that
            // has been saved again since, and says something else now.
            if case .failed = state, case .loaded = self.bodies[messageID],
                self.bodyRaws[messageID] == raw
            {
                self.remoteAllowed.remove(messageID)
                self.onMessageChange?(messageID)
                return
            }
            self.bodies[messageID] = state
            self.bodyRaws[messageID] = raw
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
        // What is said of these goes by the status.
        for message in messages where message.isSending { onMessageChange?(message.id) }
        watchReading()
        // Back online: bodies that couldn't download try again.
        switch session.status {
        case .idle, .connecting, .draftsWaiting:
            for id in open where bodies[id] == .failed(.offline) {
                retry(id)
            }
        case .syncing, .offline, .upgradeRequired, .failing: break
        }
    }

    /// Reads the Thread again. New Messages open, as the newest does, and
    /// Messages that went are dropped; the rest keep their state, whichever side of Trash they are.
    private func threadChanged() {
        guard let shown, let read = read(mailboxID: shown.mailboxID, threadID: shown.threadID),
            read != (thread, trash, junk, drafts)
        else { return }
        let emptied = read.thread.isEmpty ? threadNow(in: shown.mailboxID) : nil
        let next = openedView.flatMap { successor?(shown.threadID, $0) ?? nil }
        if let moved = next ?? emptied, moved != shown.threadID {
            follow(to: moved, in: shown.mailboxID)
        } else {
            show(read, followed: false)
        }
    }

    /// The Thread its newest Message is in now.
    private func threadNow(in mailboxID: Uuid) -> Uuid? {
        try? session.engine?.thread(of: mainMessages.last?.id, in: mailboxID)
    }

    /// Follows the list to the Thread it has selected in place of this one, if that is the one
    /// shown and was opened from this View.
    public func follow(in view: MailView, from: Uuid, to threadID: Uuid) {
        guard let shown, shown.threadID == from, openedView == view else { return }
        follow(to: threadID, in: shown.mailboxID)
    }

    /// Shows the Thread that the server has moved a Message of the one shown to. The Message stays
    /// as it is, and those it has joined are closed.
    private func follow(to threadID: Uuid, in mailboxID: Uuid) {
        guard let read = read(mailboxID: mailboxID, threadID: threadID), !read.thread.isEmpty
        else { return }
        self.shown = (mailboxID, threadID)
        show(read, followed: true)
    }

    private func show(_ read: Read, followed: Bool) {
        let before = Set(thread.map(\.id))
        let after = Set(read.thread.map(\.id))
        let wasInTrash = inTrash
        let raws = Dictionary(uniqueKeysWithValues: thread.map { ($0.id, $0.raw) })
        (thread, trash, junk, drafts) = read
        arrange()
        if !before.isEmpty, inTrash != wasInTrash, inTrash == openedFromTrash, otherCount > 0 {
            // It had only mail from the other side to show. New mail joins that, rather than take
            // what is being read off the screen.
            showsOthers = true
            arrange()
        }
        for gone in before.subtracting(after) {
            open.remove(gone)
            bodies[gone] = nil
            remoteAllowed.remove(gone)
            requests[gone] = nil
        }
        // After a read that came back empty, as a busy store's can, none of it is new.
        if !before.isEmpty, !followed {
            for message in messages where !before.contains(message.id) {
                openMessage(message.id)
            }
        }
        // A draft that has been saved again says something else. What it said stays until that
        // comes.
        for message in thread where raws[message.id].map({ $0 != message.raw }) ?? false {
            if open.contains(message.id) {
                loadBody(message.id)
            } else {
                bodies[message.id] = nil
                requests[message.id] = nil
            }
        }
        openNewestIfNoneIs()
        onReload?()
    }

    private func readPrimaryAddress(of mailboxID: Uuid) -> String? {
        guard let engine = session.engine else { return nil }
        let mailboxes = try? engine.mailboxes()
        return mailboxes?.first { $0.id == mailboxID }?.primaryAddress
    }

    private typealias Read = (thread: [Message], trash: Uuid?, junk: Uuid?, drafts: Uuid?)

    /// The Thread's Messages and its Mailbox's Trash, Junk and Drafts, or nil when a read failed.
    private func read(mailboxID: Uuid, threadID: Uuid) -> Read? {
        guard let engine = session.engine else { return nil }
        do {
            let thread = try engine.thread(mailboxId: mailboxID, threadId: threadID)
            let labels = try engine.systemLabels(of: mailboxID)
            return (thread, labels.trash, labels.junk, labels.drafts)
        } catch EngineError.SignedOut {
            return nil
        } catch {
            session.report(.error, "couldn't read a Thread: \(error)")
            return nil
        }
    }
}
