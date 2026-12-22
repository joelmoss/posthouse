import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

// MARK: - Fakes

/// Lets the session's event loop run until `condition` holds, or fails
/// the test after `seconds`. The limit is long: tests run in parallel, and a
/// web view starting on a busy CI runner can hold the main actor for over a
/// second. A wait that succeeds returns as soon as its condition holds.
@MainActor
func waitUntil(seconds: Int = 10, _ condition: () -> Bool) async {
    let deadline = ContinuousClock.now + .seconds(seconds)
    while !condition() {
        guard ContinuousClock.now < deadline else {
            Issue.record("timed out waiting")
            return
        }
        // A web view answers on the main run loop, which yielding alone
        // doesn't turn.
        try? await Task.sleep(for: .milliseconds(1))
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
    dataDirectory: URL = URL(fileURLWithPath: "/nonexistent/Engine"),
    wakes: NotificationCenter = NotificationCenter(),
    auth: FakeAuth = FakeAuth()
) -> Session {
    Session(
        settings: Session.Settings(
            dataDirectory: dataDirectory,
            serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")
        ),
        keychain: keychain,
        report: reports.report,
        wakes: wakes,
        makeAuth: { _, _ in auth },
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
