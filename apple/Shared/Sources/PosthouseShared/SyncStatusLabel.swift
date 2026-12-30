import Foundation

extension SyncStatus {
    /// How long before a retry the status stops naming its time, and says
    /// "soon". The time shows only to the minute, so a minute away or less it
    /// would read as now, or as a minute already gone by. Inclusive, so a
    /// redraw due exactly this long before the retry says "soon".
    public static let retrySoonWindow: TimeInterval = 60

    /// The line at the foot of the sidebar. It never shows a failure's
    /// reason, which is for the logs.
    public func label(
        now: Date = .now,
        timeZone: TimeZone = .current,
        locale: Locale = .current
    ) -> String {
        switch self {
        case .idle:
            return "Up to date"
        case .syncing:
            return "Syncing…"
        case .connecting:
            return "Connecting…"
        case .offline(let retryAt):
            return "Offline, retrying \(retry(retryAt))"
        case .draftsWaiting(let retryAt):
            return "Mail waiting, retrying \(retry(retryAt))"
        case .upgradeRequired:
            return "Update Posthouse to keep syncing"
        case .failing:
            return "Can’t sync right now"
        }

        func retry(_ retryAt: Date) -> String {
            if retryAt.timeIntervalSince(now) <= Self.retrySoonWindow { return "soon" }
            var style = Date.FormatStyle(date: .omitted, time: .shortened)
            style.timeZone = timeZone
            style.locale = locale
            return "at \(retryAt.formatted(style))"
        }
    }

    /// When the engine tries again, if it is waiting to.
    public var retryAt: Date? {
        switch self {
        case .offline(let retryAt), .draftsWaiting(let retryAt): retryAt
        case .idle, .syncing, .connecting, .upgradeRequired, .failing: nil
        }
    }
}
