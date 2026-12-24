import Foundation

/// What a Message's header says in the reader, worked out from the Message.
public struct MessageHeaderText: Equatable, Sendable {
    /// The sender's name, or their address when they gave none.
    public var sender: String
    /// The sender's address, when `sender` is their name.
    public var senderAddress: String?
    /// Who it went to, with the Mailbox's primary address as "me"; nil for
    /// no one.
    public var to: String?
    public var cc: String?
    /// The date and time it was sent, in full.
    public var date: String
    /// The date as a closed Message's one line shows it, like a row's.
    public var shortDate: String
    public var unread: Bool
    public var starred: Bool

    public init(
        _ message: Message,
        primaryAddress: String?,
        now: Date = .now,
        calendar: Calendar = .current,
        locale: Locale = .current
    ) {
        let own = primaryAddress?.lowercased()
        func name(_ person: Person) -> String {
            if person.address.lowercased() == own { return "me" }
            if let name = person.name, !name.isEmpty { return name }
            return person.address
        }
        func list(_ people: [Person]) -> String? {
            people.isEmpty ? nil : people.map(name).joined(separator: ", ")
        }

        if let from = message.from.first {
            let hasName = !(from.name ?? "").isEmpty
            sender = hasName ? from.name! : from.address
            senderAddress = hasName ? from.address : nil
        } else {
            sender = "Unknown Sender"
            senderAddress = nil
        }
        to = list(message.to)
        cc = list(message.cc)

        let sent = message.date ?? message.receivedAt
        var style = Date.FormatStyle(date: .abbreviated, time: .shortened)
        style.timeZone = calendar.timeZone
        style.locale = locale
        date = sent.formatted(style)
        unread = !message.flags.contains(.read)
        starred = message.flags.contains(.starred)
        shortDate = ThreadRowText.date(sent, now: now, calendar: calendar, locale: locale)
    }
}
