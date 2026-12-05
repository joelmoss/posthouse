import Foundation
import Testing

import PosthouseEngine
import PosthouseShared

/// Proves the bridge: an engine opens through the bindings and answers a
/// read. `open` sends nothing until `start()`, so no network is needed.
@Test func opensAnEngineAndReadsAnEmptyView() throws {
    let dataDir = FileManager.default.temporaryDirectory
        .appendingPathComponent("posthouse-bridge-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dataDir) }

    let (engine, _) = try Engine.open(
        config: EngineConfig(
            dataDir: dataDir.path,
            serverUrl: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")
        ),
        tokens: TokenPair(
            deviceId: UUID().uuidString,
            accessToken: "made-up-access",
            accessExpiresAt: "2026-12-05T12:00:00Z",
            refreshToken: "made-up-refresh",
            refreshExpiresAt: "2027-01-05T12:00:00Z"
        ),
        saveTokens: { _ in },
        log: { _, _ in }
    )

    let view = View(mailboxId: UUID().uuidString, labelId: UUID().uuidString)
    #expect(try engine.rowCount(view: view) == 0)
    #expect(try engine.rows(view: view, offset: 0, limit: 50).isEmpty)
    #expect(try engine.mailboxes().isEmpty)
}
