import SwiftUI

/// Says which changes were given up, and why, until the person has read it. Empty when there are
/// none.
public struct DroppedActionsView: View {
    private let session: Session
    /// No more lines than this, so it never takes over the window.
    private static let mostLines = 3

    public init(session: Session) {
        self.session = session
    }

    public var body: some View {
        if !session.droppedActions.isEmpty {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: "exclamationmark.triangle")
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(lines, id: \.self) { line in
                        Text(line).fixedSize(horizontal: false, vertical: true)
                    }
                }
                .accessibilityElement(children: .combine)
                Spacer(minLength: 0)
                Button("OK") { session.dismissDroppedActions() }
                    .controlSize(.small)
                    .accessibilityHint("Hides this message")
            }
            .font(.callout)
            .padding(.horizontal, 10)
            .padding(.vertical, 10)
            .background(.quaternary, in: .rect(cornerRadius: 8))
            .padding(10)
            .onChange(of: session.droppedActions, initial: true) {
                AccessibilityNotification.Announcement(lines.joined(separator: " ")).post()
            }
        }
    }

    private var lines: [String] { Self.lines(for: session.droppedActions) }

    /// One line for each, the newest first. Past a few, the last says how many more there were.
    static func lines(for dropped: [DroppedAction]) -> [String] {
        let shown = dropped.count > mostLines ? mostLines - 1 : dropped.count
        var lines = dropped.reversed().prefix(shown).map(\.explanation)
        let more = dropped.count - shown
        if more > 0 { lines.append("\(more) other changes couldn’t be made either.") }
        return lines
    }
}

extension DroppedAction {
    /// What couldn't be done, and why, such as "Posthouse couldn’t star “Lunch”. Too many messages
    /// to change at once."
    var explanation: String {
        let why =
            switch reason {
            case .rejected(let title): "The server refused it: \(title)."
            case .otherLabelUsed:
                "Another device had already made one called that. Mail you added to yours has that "
                    + "one instead."
            case .mailboxGone: "You can’t open its mailbox any more."
            case .tooOld: "It waited over 90 days to reach the server."
            }
        // Of a Mailbox that has gone, there is nothing to open it from.
        let kept = savesDraft && reason != .mailboxGone ? " Its text is still on this Mac." : ""
        return "Posthouse couldn’t \(what). \(why)\(kept)"
    }

    private var what: String {
        switch labelChange {
        case .make(let name): return "make the label “\(name)”"
        case .rename(let from?, let to): return "rename the label “\(from)” to “\(to)”"
        case .rename(nil, let to): return "rename a label to “\(to)”"
        case .delete(let name?): return "delete the label “\(name)”"
        case .delete(nil): return "delete a label"
        case nil: break
        }
        let mail =
            switch (messageCount, subject) {
            case (2..., _): "\(messageCount) messages"
            case (_, let subject?): subject.isEmpty ? "“No Subject”" : "“\(subject)”"
            default: "a message"
            }
        if savesDraft { return "save the draft \(mail)" }
        if deletesForever { return "delete \(mail) forever" }
        let (added, removed) = (addLabels.map(\.role), removeLabels.map(\.role))
        if added.contains(.trash) { return "delete \(mail)" }
        if removed.contains(.trash) { return "move \(mail) out of Trash" }
        if added.contains(.junk) { return "mark \(mail) as junk" }
        if removed.contains(.junk) { return "mark \(mail) as not junk" }
        // One that was in Archive already only loses Inbox.
        let own = addLabels.first { $0.role == nil }
        if added.contains(.archive) || removed.contains(.inbox) && own == nil {
            return "archive \(mail)"
        }
        if let own { return "add the label “\(own.name)” to \(mail)" }
        if let own = removeLabels.first(where: { $0.role == nil }) {
            return "take the label “\(own.name)” off \(mail)"
        }
        if added.contains(.inbox) { return "move \(mail) back to Inbox" }
        // Its Labels may have gone since, so it names none.
        if add.isEmpty && remove.isEmpty { return "change the labels of \(mail)" }
        if add.contains(.starred) { return "star \(mail)" }
        if remove.contains(.starred) { return "remove the star from \(mail)" }
        return "mark \(mail) as \(add.contains(.read) ? "read" : "unread")"
    }
}
