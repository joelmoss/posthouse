import Foundation
import Testing

import PosthouseShared

@Test func theStatusLineSaysWhatTheEngineIsDoing() {
    let london = TimeZone(identifier: "Europe/London")!
    let britain = Locale(identifier: "en_GB")
    // 14:02 in London on 5 December 2026.
    let retryAt = Date(timeIntervalSince1970: 1_796_479_320)

    // Five minutes before the retry.
    let now = retryAt.addingTimeInterval(-300)

    func label(_ status: SyncStatus) -> String {
        status.label(now: now, timeZone: london, locale: britain)
    }

    #expect(label(.idle) == "Up to date")
    #expect(label(.syncing) == "Syncing…")
    #expect(label(.offline(retryAt: retryAt)) == "Offline, retrying at 14:02")
    #expect(label(.upgradeRequired) == "Update Posthouse to keep syncing")
    #expect(label(.failing(reason: "a 400 from /v1/me")) == "Can’t sync right now")
}

@Test func aRetryUnderAMinuteAwayIsSoonNotAMinuteThatLooksPast() {
    // 11:05:59 in London on 6 December 2026, seen at 11:05:44.
    let retryAt = Date(timeIntervalSince1970: 1_796_555_159)
    let status = SyncStatus.offline(retryAt: retryAt)

    #expect(
        status.label(
            now: retryAt.addingTimeInterval(-15),
            timeZone: TimeZone(identifier: "Europe/London")!,
            locale: Locale(identifier: "en_GB")
        ) == "Offline, retrying soon"
    )
}
