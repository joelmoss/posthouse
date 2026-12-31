import Foundation
import Testing

import PosthouseShared

@Test func theStatusLineAndItsDetailSayWhatTheEngineIsDoing() {
    let london = TimeZone(identifier: "Europe/London")!
    let britain = Locale(identifier: "en_GB")
    // 14:02 in London on 5 December 2026.
    let retryAt = Date(timeIntervalSince1970: 1_796_479_320)

    // Five minutes before the retry.
    let now = retryAt.addingTimeInterval(-300)

    func says(_ status: SyncStatus, _ label: String, _ detail: String? = nil) -> Bool {
        status.label == label
            && status.detail(now: now, timeZone: london, locale: britain) == detail
    }

    #expect(says(.idle, "Up to date"))
    #expect(says(.syncing, "Syncing…"))
    #expect(says(.connecting, "Connecting…"))
    #expect(says(.offline(retryAt: retryAt), "Offline", "Retrying at 14:02."))
    #expect(says(.draftsWaiting(retryAt: retryAt), "Mail waiting", "Retrying at 14:02."))
    #expect(
        says(
            .upgradeRequired, "Update Posthouse to keep syncing",
            "This version of Posthouse is too old for the server."))
    #expect(says(.failing(reason: "a 400 from /v1/me"), "Can’t sync right now"))
}

@Test func aRetryAMinuteAwayOrLessIsSoonNotAMinuteThatLooksPast() {
    let london = TimeZone(identifier: "Europe/London")!
    let britain = Locale(identifier: "en_GB")
    // 11:05:59 in London on 6 December 2026.
    let retryAt = Date(timeIntervalSince1970: 1_796_555_159)

    func detail(secondsBefore: TimeInterval) -> String? {
        SyncStatus.offline(retryAt: retryAt).detail(
            now: retryAt.addingTimeInterval(-secondsBefore),
            timeZone: london,
            locale: britain
        )
    }

    #expect(detail(secondsBefore: 61) == "Retrying at 11:05.")
    // The footer redraws exactly a minute before, and must say "soon" then.
    #expect(detail(secondsBefore: 60) == "Retrying soon.")
    #expect(detail(secondsBefore: 15) == "Retrying soon.")
    #expect(detail(secondsBefore: -30) == "Retrying soon.")
}
