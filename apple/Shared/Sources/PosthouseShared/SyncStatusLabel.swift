import Foundation

extension SyncStatus {
    /// The line at the foot of the sidebar. It never shows a failure's
    /// reason, which is for the logs.
    public func label(timeZone: TimeZone = .current, locale: Locale = .current) -> String {
        switch self {
        case .idle:
            return "Up to date"
        case .syncing:
            return "Syncing…"
        case .offline(let retryAt):
            var style = Date.FormatStyle(date: .omitted, time: .shortened)
            style.timeZone = timeZone
            style.locale = locale
            return "Offline, retrying at \(retryAt.formatted(style))"
        case .upgradeRequired:
            return "Update Posthouse to keep syncing"
        case .failing:
            return "Can’t sync right now"
        }
    }
}
