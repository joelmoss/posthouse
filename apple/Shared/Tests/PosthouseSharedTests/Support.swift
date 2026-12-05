import Foundation
import Testing

@testable import PosthouseShared

// MARK: - Fakes

/// Lets the session's event loop run until `condition` holds, or fails
/// the test after a second.
@MainActor
func waitUntil(_ condition: () -> Bool) async {
    let deadline = ContinuousClock.now + .seconds(1)
    while !condition() {
        guard ContinuousClock.now < deadline else {
            Issue.record("timed out waiting")
            return
        }
        await Task.yield()
    }
}

func aPair(refresh: String = "secret-refresh-1") -> TokenPair {
    TokenPair(
        deviceId: UUID(uuidString: "6F9619FF-8B86-D011-B42D-00C04FC964FF")!,
        accessToken: "secret-access-1",
        accessExpiresAt: "2026-12-05T12:00:00Z",
        refreshToken: refresh,
        refreshExpiresAt: "2027-01-05T12:00:00Z"
    )
}

@MainActor
func aSession(
    keychain: TokenKeychain,
    engines: FakeEngines,
    reports: Reports = Reports(),
    dataDirectory: URL = URL(fileURLWithPath: "/nonexistent/Engine")
) -> Session {
    Session(
        settings: Session.Settings(
            dataDirectory: dataDirectory,
            serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")
        ),
        keychain: keychain,
        report: reports.report,
        open: engines.open
    )
}

/// What `Session` reported, as level and message.
final class Reports: @unchecked Sendable {
    private let lock = NSLock()
    private var _entries: [String] = []

    var entries: [String] { lock.withLock { _entries } }

    var report: @Sendable (LogLevel, String) -> Void {
        { level, message in self.lock.withLock { self._entries.append("\(level) \(message)") } }
    }
}

/// Opens a `FakeEngine` in place of the real one, and keeps what it was
/// opened with, so a test can save tokens and send events through it.
final class FakeEngines: @unchecked Sendable {
    struct Opened {
        let config: EngineConfig
        let tokens: TokenPair
        let saveTokens: @Sendable (TokenPair) throws -> Void
        let events: AsyncStream<EngineEvent>.Continuation
        let engine: FakeEngine
    }

    private(set) var opened: Opened?
    /// Runs as the engine opens, before it returns.
    var onOpen: () -> Void = {}
    /// How many opens fail, as a store that won't open does, before one works.
    var failures = 0

    var open: Session.OpenEngine {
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

final class FakeEngine: Engine, @unchecked Sendable {
    private(set) var started = false
    var signOutError: EngineError?
    private(set) var signOutCalls = 0

    init() {
        super.init(noHandle: NoHandle())
    }

    required init(unsafeFromHandle handle: UInt64) {
        fatalError("a fake has no handle")
    }

    override func start() {
        started = true
    }

    override func stop() async {}

    override func signOut() async throws {
        signOutCalls += 1
        if let signOutError { throw signOutError }
    }

    // MARK: Mail

    /// One Mailbox, unless `hasMailbox` is false, with an Inbox whose
    /// Threads are `inboxRows`.
    let mailbox = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "joel@example.com", version: 1)
    var hasMailbox = true
    var inboxLabel = MailLabel(id: UUID(), version: 1, name: "Inbox", role: .inbox)
    var inbox: MailView { MailView(mailboxId: mailbox.id, labelId: inboxLabel.id) }
    var firstSyncDone = true
    var inboxRows: [Row] = []

    override func mailboxes() throws -> [Mailbox] {
        hasMailbox ? [mailbox] : []
    }

    override func firstSyncDone(mailboxId: Uuid) throws -> Bool {
        mailboxId == mailbox.id && firstSyncDone
    }

    override func labels(mailboxId: Uuid) throws -> [MailLabel] {
        mailboxId == mailbox.id ? [inboxLabel] : []
    }

    override func rowCount(view: MailView) throws -> UInt32 {
        view == inbox ? UInt32(inboxRows.count) : 0
    }

    override func threadIndex(view: MailView, threadId: Uuid) throws -> UInt32? {
        guard view == inbox else { return nil }
        return inboxRows.firstIndex { $0.threadId == threadId }.map(UInt32.init)
    }

    override func rows(view: MailView, offset: UInt32, limit: UInt32) throws -> [Row] {
        guard view == inbox else { return [] }
        return Array(inboxRows.dropFirst(Int(offset)).prefix(Int(limit)))
    }
}
