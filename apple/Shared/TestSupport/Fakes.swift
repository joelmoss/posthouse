import Foundation

@testable import PosthouseShared

// Fakes for the tests of PosthouseShared and of the Mac app's views. It
// imports PosthouseShared for testing, so it builds only in Debug.

/// Opens a `FakeEngine` in place of the real one, and keeps what it was
/// opened with, so a test can save tokens and send events through it.
public final class FakeEngines: @unchecked Sendable {
    public struct Opened {
        public let config: EngineConfig
        public let tokens: TokenPair
        public let saveTokens: @Sendable (TokenPair) throws -> Void
        public let events: AsyncStream<EngineEvent>.Continuation
        public let engine: FakeEngine
    }

    public private(set) var opened: Opened?
    /// Runs as the engine opens, before it returns.
    public var onOpen: () -> Void = {}
    /// Runs as the engine starts.
    public var onStart: () -> Void = {}
    /// What the next opens fail with, in order, before one works. The session may open the engine
    /// off the main actor, while a test polls this from it.
    public var openErrors: [EngineError] {
        get { lock.withLock { _openErrors } }
        set { lock.withLock { _openErrors = newValue } }
    }
    private let lock = NSLock()
    private var _openErrors: [EngineError] = []

    public init() {}

    public var open: Session.OpenEngine {
        { config, tokens, saveTokens, _ in
            self.onOpen()
            let error = self.lock.withLock {
                self._openErrors.isEmpty ? nil : self._openErrors.removeFirst()
            }
            if let error { throw error }
            let engine = FakeEngine()
            engine.onStart = { self.onStart() }
            let (events, continuation) = AsyncStream.makeStream(of: EngineEvent.self)
            self.opened = Opened(
                config: config, tokens: tokens, saveTokens: saveTokens,
                events: continuation, engine: engine)
            return (engine, events)
        }
    }
}

/// An `Auth` that says whose mail is kept, and records who it signs out.
public final class FakeAuth: Auth, @unchecked Sendable {
    /// The User every sign-in is for, and the server's History.
    public static let signedIn = SignedIn(userId: UUID(), history: UUID())
    /// What `keptStore` answers.
    public var kept: Result<KeptStore, EngineError> = .success(.usable(signedIn: signedIn))
    /// The session signs out off the main actor, while a test polls this from it.
    public var signedOut: [TokenPair] { lock.withLock { _signedOut } }
    private let lock = NSLock()
    private var _signedOut: [TokenPair] = []

    public init() {
        super.init(noHandle: NoHandle())
    }

    public required init(unsafeFromHandle handle: UInt64) {
        fatalError("a fake has no handle")
    }

    /// How many times `keptStore` was asked.
    public var checks: Int { lock.withLock { _checks } }
    private var _checks = 0

    public override func keptStore(dataDir: String, tokens: TokenPair) async throws -> KeptStore {
        lock.withLock { _checks += 1 }
        return try kept.get()
    }

    public override func signOut(tokens: TokenPair) async throws {
        lock.withLock { _signedOut.append(tokens) }
    }
}

public final class FakeEngine: Engine, @unchecked Sendable {
    public private(set) var started = false
    public var signOutError: EngineError?
    public private(set) var signOutCalls = 0

    public init() {
        super.init(noHandle: NoHandle())
    }

    public required init(unsafeFromHandle handle: UInt64) {
        fatalError("a fake has no handle")
    }

    public var onStart: () -> Void = {}

    public override func start() {
        started = true
        onStart()
    }

    public override func stop() async {}

    public private(set) var wokeCalls = 0

    public override func woke() {
        wokeCalls += 1
    }

    public override func signOut() async throws {
        signOutCalls += 1
        if let signOutError { throw signOutError }
    }

    // MARK: Mail

    /// One Mailbox, unless `hasMailbox` is false, with an Inbox whose
    /// Threads are `inboxRows`.
    public let mailbox = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "joel@example.com", version: 1)
    public var hasMailbox = true
    public var inboxLabel = MailLabel(id: UUID(), version: 1, name: "Inbox", role: .inbox)
    public var inbox: MailView { MailView(mailboxId: mailbox.id, labelId: inboxLabel.id) }
    public var firstSyncDone = true
    public var inboxRows: [Row] = []
    /// The first Mailbox's other Labels, after its Inbox.
    public var moreLabels: [MailLabel] = []
    /// Mailboxes after the first, with their Labels.
    public var moreMailboxes: [(Mailbox, [MailLabel])] = []
    /// The Threads of Views other than the Inbox.
    public var viewRows: [MailView: [Row]] = [:]
    /// The next page read throws, as a busy store's can.
    public var failNextRows = false
    /// The next Label read throws.
    public var failNextLabels = false
    /// Runs just after the row count is read, as sync can write then.
    public var afterRowCount: () -> Void = {}

    public override func mailboxes() throws -> [Mailbox] {
        hasMailbox ? [mailbox] + moreMailboxes.map(\.0) : []
    }

    public override func firstSyncDone(mailboxId: Uuid) throws -> Bool {
        mailboxId == mailbox.id && firstSyncDone
    }

    public override func labels(mailboxId: Uuid) throws -> [MailLabel] {
        if failNextLabels {
            failNextLabels = false
            throw EngineError.Bug(reason: "the store is busy")
        }
        if mailboxId == mailbox.id { return [inboxLabel] + moreLabels }
        return moreMailboxes.first { $0.0.id == mailboxId }?.1 ?? []
    }

    public override func rowCount(view: MailView) throws -> UInt32 {
        defer { afterRowCount() }
        return UInt32(threads(in: view).count)
    }

    public override func threadIndex(view: MailView, threadId: Uuid) throws -> UInt32? {
        threads(in: view).firstIndex { $0.threadId == threadId }.map(UInt32.init)
    }

    public override func rows(view: MailView, offset: UInt32, limit: UInt32) throws -> [Row] {
        if failNextRows {
            failNextRows = false
            throw EngineError.Bug(reason: "the store is busy")
        }
        return Array(threads(in: view).dropFirst(Int(offset)).prefix(Int(limit)))
    }

    private func threads(in view: MailView) -> [Row] {
        view == inbox ? inboxRows : viewRows[view] ?? []
    }

    // MARK: Reading

    /// Each Thread's Messages, oldest first, by Thread ID.
    public var threadMessages: [Uuid: [Message]] = [:]
    /// Each Message's body. One with none can't be downloaded: `Offline`.
    public var bodies: [Uuid: Body] = [:]
    /// The bodies asked for, in order, with whether remote content was
    /// allowed.
    public var bodyRequests: [(messageID: Uuid, allowRemote: Bool)] {
        lock.withLock { _bodyRequests }
    }
    private var _bodyRequests: [(messageID: Uuid, allowRemote: Bool)] = []
    /// `body` runs off the main actor, so two can run at once.
    private let lock = NSLock()
    /// The parts `part` serves, by Message ID and part number.
    public var parts: [Uuid: [String: Part]] = [:]

    public override func thread(mailboxId: Uuid, threadId: Uuid) throws -> [Message] {
        mailboxId == mailbox.id ? threadMessages[threadId] ?? [] : []
    }

    public override func body(messageId: Uuid, allowRemote: Bool) async throws -> Body {
        lock.withLock { _bodyRequests.append((messageId, allowRemote)) }
        guard let body = bodies[messageId] else { throw EngineError.Offline }
        return body
    }

    public override func part(messageId: Uuid, part: String) async throws -> Part {
        guard let found = parts[messageId]?[part] else { throw EngineError.NotFound }
        return found
    }
}

/// A Message from Ada to joel@example.com, `FakeEngine`'s primary address.
public func aMessage(
    threadID: Uuid = UUID(),
    receivedAt: Date = .now,
    from: Person = Person(name: "Ada Lovelace", address: "ada@example.org"),
    subject: String = "Hello"
) -> Message {
    Message(
        id: UUID(), threadId: threadID, version: 1, size: 100, receivedAt: receivedAt,
        date: receivedAt, from: [from], to: [Person(name: nil, address: "joel@example.com")],
        cc: [], replyTo: [], subject: subject, messageId: nil, snippet: "Hi there",
        attachments: [], labels: [], flags: [])
}

/// A Session signed in to a `FakeEngine`, with its tokens in an in-memory
/// Keychain, so a test never touches the real one.
@MainActor
public func aSignedInSession(engines: FakeEngines = FakeEngines()) throws -> (
    Session, FakeEngine, AsyncStream<EngineEvent>.Continuation
) {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: InMemorySecItems())
    try keychain.save(
        TokenPair(
            deviceId: UUID(), accessToken: "made-up-access",
            accessExpiresAt: "2026-12-05T12:00:00Z", refreshToken: "made-up-refresh",
            refreshExpiresAt: "2027-01-05T12:00:00Z"))
    let session = Session(
        settings: Session.Settings(
            dataDirectory: URL(fileURLWithPath: "/nonexistent/Engine"),
            serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")
        ),
        keychain: keychain,
        report: { _, _ in },
        open: engines.open
    )
    session.restore()
    guard let opened = engines.opened else { fatalError("a saved pair opens the engine") }
    return (session, opened.engine, opened.events)
}

/// The Keychain's item calls, holding one item in memory.
final class InMemorySecItems: SecItems, @unchecked Sendable {
    private let lock = NSLock()
    private var stored: Data?

    func copyMatching(_ query: [String: Any]) -> (OSStatus, Data?) {
        lock.withLock { stored.map { (errSecSuccess, $0) } ?? (errSecItemNotFound, nil) }
    }

    func update(_ query: [String: Any], _ attributes: [String: Any]) -> OSStatus {
        lock.withLock {
            guard stored != nil else { return errSecItemNotFound }
            stored = attributes[kSecValueData as String] as? Data
            return errSecSuccess
        }
    }

    func add(_ attributes: [String: Any]) -> OSStatus {
        lock.withLock {
            guard stored == nil else { return errSecDuplicateItem }
            stored = attributes[kSecValueData as String] as? Data
            return errSecSuccess
        }
    }

    func delete(_ query: [String: Any]) -> OSStatus {
        lock.withLock {
            guard stored != nil else { return errSecItemNotFound }
            stored = nil
            return errSecSuccess
        }
    }
}
