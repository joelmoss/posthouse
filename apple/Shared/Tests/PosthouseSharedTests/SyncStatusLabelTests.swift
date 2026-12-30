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
    #expect(label(.connecting) == "Connecting…")
    #expect(label(.offline(retryAt: retryAt)) == "Offline, retrying at 14:02")
    #expect(label(.draftsWaiting(retryAt: retryAt)) == "Mail waiting, retrying at 14:02")
    #expect(label(.upgradeRequired) == "Update Posthouse to keep syncing")
    #expect(label(.failing(reason: "a 400 from /v1/me")) == "Can’t sync right now")
}

@Test func aRetryAMinuteAwayOrLessIsSoonNotAMinuteThatLooksPast() {
    let london = TimeZone(identifier: "Europe/London")!
    let britain = Locale(identifier: "en_GB")
    // 11:05:59 in London on 6 December 2026.
    let retryAt = Date(timeIntervalSince1970: 1_796_555_159)

    func label(secondsBefore: TimeInterval) -> String {
        SyncStatus.offline(retryAt: retryAt).label(
            now: retryAt.addingTimeInterval(-secondsBefore),
            timeZone: london,
            locale: britain
        )
    }

    #expect(label(secondsBefore: 61) == "Offline, retrying at 11:05")
    // The footer redraws exactly a minute before, and must say "soon" then.
    #expect(label(secondsBefore: 60) == "Offline, retrying soon")
    #expect(label(secondsBefore: 15) == "Offline, retrying soon")
    #expect(label(secondsBefore: -30) == "Offline, retrying soon")
}
