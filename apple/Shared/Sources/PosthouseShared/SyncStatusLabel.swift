import Foundation

extension SyncStatus {
    /// How long before a retry the status stops naming its time, and says
    /// "soon". The time shows only to the minute, so a minute away or less it
    /// would read as now, or as a minute already gone by. Inclusive, so a
    /// redraw due exactly this long before the retry says "soon".
    public static let retrySoonWindow: TimeInterval = 60

    /// The line at the foot of the sidebar, which has room for only a few
    /// words. It never shows a failure's reason, which is for the logs.
    public var label: String {
        switch self {
        case .idle: "Up to date"
        case .syncing: "Syncing…"
        case .connecting: "Connecting…"
        case .offline: "Offline"
        case .draftsWaiting: "Mail waiting"
        case .upgradeRequired: "Update Posthouse to keep syncing"
        case .failing: "Can’t sync right now"
        }
    }

    /// More about the status, for the line's tooltip and VoiceOver, if there
    /// is more to say.
    public func detail(
        now: Date = .now,
        timeZone: TimeZone = .current,
        locale: Locale = .current
    ) -> String? {
        if self == .upgradeRequired {
            return "This version of Posthouse is too old for the server."
        }
        guard let retryAt else { return nil }
        if retryAt.timeIntervalSince(now) <= Self.retrySoonWindow { return "Retrying soon." }
        var style = Date.FormatStyle(date: .omitted, time: .shortened)
        style.timeZone = timeZone
        style.locale = locale
        return "Retrying at \(retryAt.formatted(style))."
    }

    /// When the engine tries again, if it is waiting to.
    public var retryAt: Date? {
        switch self {
        case .offline(let retryAt), .draftsWaiting(let retryAt): retryAt
        case .idle, .syncing, .connecting, .upgradeRequired, .failing: nil
        }
    }
}
