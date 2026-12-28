import Foundation

/// What a Thread list row says, worked out from a View's `Row`.
public struct ThreadRowText: Equatable, Sendable {
    /// Everyone in the Thread but the Mailbox's primary address, or "me"
    /// when no one else is left. In Drafts that says "Draft": it may be to nobody yet, or only in
    /// Bcc, which isn't synced.
    public var people: String
    /// The number of Messages, when there is more than one.
    public var count: String?
    public var subject: String
    public var snippet: String
    /// The time for today's mail, the weekday for the past week's, and the
    /// date for older mail.
    public var date: String
    public var unread: Bool
    public var starred: Bool
    /// Whether any of its Messages waits to be sent.
    public var isSending: Bool
    /// Whether any of its Messages has an attachment.
    public var hasAttachments: Bool

    public init(
        _ row: Row,
        primaryAddress: String?,
        isInDrafts: Bool = false,
        now: Date = .now,
        calendar: Calendar = .current,
        locale: Locale = .current
    ) {
        let own = primaryAddress?.lowercased()
        let others = row.people
            .filter { $0.address.lowercased() != own }
            .map { person in
                if let name = person.name, !name.isEmpty { name } else { person.address }
            }
        let nobody = isInDrafts ? "Draft" : "me"
        people = others.isEmpty ? nobody : others.joined(separator: ", ")
        count = row.messageCount > 1 ? String(row.messageCount) : nil
        subject = row.subject.isEmpty ? "No Subject" : row.subject
        snippet = row.snippet
        date = Self.date(row.sortedAt, now: now, calendar: calendar, locale: locale)
        unread = row.unread
        starred = row.starred
        isSending = row.isSending
        hasAttachments = row.hasAttachments
    }

    /// The time for today, the weekday for the past week, and the date
    /// before that, as rows and closed Messages show it.
    static func date(_ date: Date, now: Date, calendar: Calendar, locale: Locale)
        -> String
    {
        var style: Date.FormatStyle
        let today = calendar.startOfDay(for: now)
        let weekAgo = calendar.date(byAdding: .day, value: -6, to: today) ?? today
        if calendar.isDate(date, inSameDayAs: now) {
            style = Date.FormatStyle(date: .omitted, time: .shortened)
        } else if date >= weekAgo && date < today {
            style = Date.FormatStyle().weekday(.wide)
        } else {
            style = Date.FormatStyle(date: .numeric, time: .omitted)
        }
        style.timeZone = calendar.timeZone
        style.locale = locale
        return date.formatted(style)
    }
}
