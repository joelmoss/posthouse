import Foundation
import Testing

import PosthouseShared

@Test func aTokenPairHidesItsTokens() {
    let deviceId = UUID()
    let pair = TokenPair(
        deviceId: deviceId,
        accessToken: "secret-access-token",
        accessExpiresAt: "2026-12-05T12:00:00Z",
        refreshToken: "secret-refresh-token",
        refreshExpiresAt: "2027-01-05T12:00:00Z"
    )
    var dumped = ""
    dump(pair, to: &dumped)

    for shown in [String(describing: pair), String(reflecting: pair), "\(pair)", dumped] {
        #expect(shown.contains(deviceId.uuidString), "\(shown)")
        #expect(!shown.contains("secret-access-token"), "\(shown)")
        #expect(!shown.contains("secret-refresh-token"), "\(shown)")
    }
}
