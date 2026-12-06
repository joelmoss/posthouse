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
    /// How many opens fail, as a store that won't open does, before one works.
    public var failures = 0

    public init() {}

    public var open: Session.OpenEngine {
        { config, tokens, saveTokens, _ in
            self.onOpen()
            if self.failures > 0 {
                self.failures -= 1
                throw EngineError.Bug(reason: "the store won't open")
            }
            let engine = FakeEngine()
            let (events, continuation) = AsyncStream.makeStream(of: EngineEvent.self)
            self.opened = Opened(
                config: config, tokens: tokens, saveTokens: saveTokens,
                events: continuation, engine: engine)
            return (engine, events)
        }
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

    public override func start() {
        started = true
    }

    public override func stop() async {}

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
    /// The next page read throws, as a busy store's can.
    public var failNextRows = false
    /// Runs just after the row count is read, as sync can write then.
    public var afterRowCount: () -> Void = {}

    public override func mailboxes() throws -> [Mailbox] {
        hasMailbox ? [mailbox] : []
    }

    public override func firstSyncDone(mailboxId: Uuid) throws -> Bool {
        mailboxId == mailbox.id && firstSyncDone
    }

    public override func labels(mailboxId: Uuid) throws -> [MailLabel] {
        mailboxId == mailbox.id ? [inboxLabel] : []
    }

    public override func rowCount(view: MailView) throws -> UInt32 {
        defer { afterRowCount() }
        return view == inbox ? UInt32(inboxRows.count) : 0
    }

    public override func threadIndex(view: MailView, threadId: Uuid) throws -> UInt32? {
        guard view == inbox else { return nil }
        return inboxRows.firstIndex { $0.threadId == threadId }.map(UInt32.init)
    }

    public override func rows(view: MailView, offset: UInt32, limit: UInt32) throws -> [Row] {
        if failNextRows {
            failNextRows = false
            throw EngineError.Bug(reason: "the store is busy")
        }
        guard view == inbox else { return [] }
        return Array(inboxRows.dropFirst(Int(offset)).prefix(Int(limit)))
    }
}

/// A Session signed in to a `FakeEngine`, with its tokens in an in-memory
/// Keychain, so a test never touches the real one.
@MainActor
public func aSignedInSession(engines: FakeEngines = FakeEngines()) throws -> (
    Session, FakeEngine, AsyncStream<EngineEvent>.Continuation
) {
    let session = Session(
        settings: Session.Settings(
            dataDirectory: URL(fileURLWithPath: "/nonexistent/Engine"),
            serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")
        ),
        keychain: TokenKeychain(accessGroup: "TEAMID.group", items: InMemorySecItems()),
        report: { _, _ in },
        open: engines.open
    )
    try session.signIn(
        with: TokenPair(
            deviceId: UUID(), accessToken: "made-up-access",
            accessExpiresAt: "2026-12-05T12:00:00Z", refreshToken: "made-up-refresh",
            refreshExpiresAt: "2027-01-05T12:00:00Z"))
    guard let opened = engines.opened else { fatalError("signing in opens the engine") }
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
