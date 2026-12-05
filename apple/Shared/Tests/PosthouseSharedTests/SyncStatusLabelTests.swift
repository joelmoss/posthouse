import Foundation
import Testing

import PosthouseShared

@Test func theStatusLineSaysWhatTheEngineIsDoing() {
    let london = TimeZone(identifier: "Europe/London")!
    let britain = Locale(identifier: "en_GB")
    // 14:02 in London on 5 December 2026.
    let retryAt = Date(timeIntervalSince1970: 1_796_479_320)

    func label(_ status: SyncStatus) -> String {
        status.label(timeZone: london, locale: britain)
    }

    #expect(label(.idle) == "Up to date")
    #expect(label(.syncing) == "Syncing…")
    #expect(label(.offline(retryAt: retryAt)) == "Offline, retrying at 14:02")
    #expect(label(.upgradeRequired) == "Update Posthouse to keep syncing")
    #expect(label(.failing(reason: "a 400 from /v1/me")) == "Can’t sync right now")
}
