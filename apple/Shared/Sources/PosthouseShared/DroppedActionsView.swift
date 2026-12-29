import SwiftUI

/// Says which changes were given up, and why, until the person has read it. Empty when there are
/// none. A message that wasn't sent comes before any other, with a button that opens its draft.
public struct DroppedActionsView: View {
    private let session: Session
    /// Opens the draft that has the text of a message that wasn't sent, given which change it was.
    private let openDraft: (Int64) -> Void
    /// The last time that came at which a message can be sent again. It redraws the lines, one of
    /// which then says so. A `TimelineView` would draw them off the main thread, which traps.
    @State private var lastRetryTime = Date.distantPast
    /// Kept here so that the lines are drawn again when the Mac's changes, since they name times.
    @State private var timeZone = TimeZone.current
    /// No more lines than this. Each can be long, and more would leave no room for the list in the
    /// smallest window.
    private static let mostLines = 2
    /// Nor more characters than this, for the same reason, unless one line alone has more.
    private static let mostText = 520

    public init(session: Session, openDraft: @escaping (Int64) -> Void = { _ in }) {
        self.session = session
        self.openDraft = openDraft
    }

    public var body: some View {
        if !session.droppedActions.isEmpty {
            VStack(alignment: .trailing, spacing: 8) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Image(systemName: "exclamationmark.triangle")
                        .foregroundStyle(.secondary)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(lines(now: max(lastRetryTime, .now))) { line in
                            VStack(alignment: .leading, spacing: 4) {
                                Text(line.text).fixedSize(horizontal: false, vertical: true)
                                    .help(line.details ?? "")
                                    .accessibilityLabel(line.spoken)
                                if let draft = line.draft {
                                    Button("Open Draft") { openDraft(draft) }
                                        .controlSize(.small)
                                        .accessibilityHint("Opens what you wrote")
                                }
                            }
                        }
                    }
                    Spacer(minLength: 0)
                }
                Button("OK") { session.dismissDroppedActions() }
                    .controlSize(.small)
                    .accessibilityHint("Hides this message")
            }
            .font(.callout)
            .padding(.horizontal, 10)
            .padding(.vertical, 10)
            .background(.quaternary, in: .rect(cornerRadius: 8))
            .padding(10)
            .task(id: retryTimes) { await noteRetryTimes() }
            .onReceive(
                NotificationCenter.default.publisher(for: .NSSystemTimeZoneDidChange)
                    .receive(on: DispatchQueue.main)
            ) { _ in timeZone = .current }
            .onChange(of: session.droppedActions, initial: true) { before, now in
                // As it comes up, the two are the same.
                let news = Self.news(
                    in: now, after: before == now ? [] : before,
                    addresses: session.addressesToTellApart)
                guard !news.isEmpty else { return }
                let said = news.map(\.text).joined(separator: " ")
                AccessibilityNotification.Announcement(said).post()
            }
        }
    }

    struct Line: Equatable, Identifiable {
        var text: String
        /// What it leaves out, for a tooltip and VoiceOver.
        var details: String?
        /// Which change it is, if that is a message whose draft can be opened.
        var draft: Int64?
        var id: String { "\(draft ?? 0) \(text)" }
        var spoken: String { [text, details].compactMap(\.self).joined(separator: "\n") }
    }

    private func lines(now: Date) -> [Line] {
        Self.lines(
            for: session.droppedActions, addresses: session.addressesToTellApart, now: now,
            timeZone: timeZone)
    }

    private func noteRetryTimes() async {
        for time in retryTimes where time > .now {
            // An hour at most at once, in case the Mac's clock is set meanwhile.
            while time > .now {
                let wait = min(time.timeIntervalSinceNow, 3600)
                do { try await Task.sleep(for: .seconds(wait)) } catch { return }
            }
            lastRetryTime = time
        }
    }

    /// When a line would read differently with nothing new given up.
    private var retryTimes: [Date] {
        Set(session.droppedActions.compactMap { $0.unsent?.why.retryAt }).sorted()
    }

    /// The lines that say something new, for VoiceOver. None does if changes have only gone, as
    /// when a message is sent again.
    static func news(
        in now: [DroppedAction], after before: [DroppedAction], addresses: [Uuid: String] = [:],
        at time: Date = .now
    ) -> [Line] {
        let known = Set(before.map(\.position))
        guard now.contains(where: { !known.contains($0.position) }) else { return [] }
        let read = lines(for: before, addresses: addresses, now: time)
        return lines(for: now, addresses: addresses, now: time).filter { !read.contains($0) }
    }

    /// One line for each, the messages that weren't sent first, and then the newest first. Past a
    /// few, or if they are long, the last says how many more there were. `addresses` are those of
    /// the Mailboxes to name.
    static func lines(
        for dropped: [DroppedAction], addresses: [Uuid: String] = [:], now: Date = .now,
        timeZone: TimeZone = .current
    ) -> [Line] {
        func address(of action: DroppedAction) -> String? {
            action.mailboxId.flatMap { addresses[$0] }
        }
        let newest = Array(dropped.reversed())
        let inOrder = newest.filter { $0.unsent != nil } + newest.filter { $0.unsent == nil }
        var lines = inOrder.prefix(mostLines).map { action in
            let hasDraft = action.unsent?.draft != nil
            return Line(
                text: action.explanation(in: address(of: action), now: now, timeZone: timeZone),
                details: action.unsent?.why.details,
                draft: hasDraft ? action.position : nil)
        }
        let isTooMuch = lines.reduce(0) { $0 + $1.text.count } > mostText
        let shown = dropped.count > mostLines || isTooMuch ? mostLines - 1 : dropped.count
        lines = Array(lines.prefix(shown))
        let rest = inOrder.dropFirst(shown)
        guard !rest.isEmpty else { return lines }
        let hidden = rest.prefix(10).map { action in
            let said = action.explanation(in: address(of: action), now: now, timeZone: timeZone)
            let all = [said, action.unsent?.why.details]
            return all.compactMap(\.self).joined(separator: "\n")
        }
        let more = rest.count - hidden.count
        let details = hidden + (more > 0 ? ["and \(more) more"] : [])
        lines.append(
            Line(
                text: summary(of: rest, addresses: addresses),
                details: details.joined(separator: "\n\n").shortened(to: 4000)))
        return lines
    }

    /// How many there are, and where to look for the messages among them. If one may have gone,
    /// that is Sent before anywhere else, so that nobody sends it twice.
    static func summary(
        of hidden: some Collection<DroppedAction>, addresses: [Uuid: String] = [:]
    ) -> String {
        let unsent = hidden.filter { $0.unsent != nil }
        let changes = hidden.count - unsent.count
        var said: [String] = []
        if !unsent.isEmpty {
            let one = unsent.count == 1
            said.append(
                "\(one ? "1 other message wasn’t" : "\(unsent.count) other messages weren’t") "
                    + "sent either.")
            let kept = unsent.map { ($0, $0.unsent?.keptIn) }
            let mayHaveGone = unsent.contains { $0.unsent?.why.mayHaveGone == true }
            let places = [
                kept.contains { $0.1 == .drafts } ? "Drafts" : nil,
                kept.contains { $0.1 == .trash } ? "Trash" : nil,
            ].compactMap(\.self).formatted(.list(type: .and))
            let toFind = unsent.filter {
                $0.unsent?.why.mayHaveGone == true || [.drafts, .trash].contains($0.unsent?.keptIn)
            }
            let theirs = Set(toFind.compactMap { $0.mailboxId.flatMap { addresses[$0] } }).sorted()
            let whose = theirs.isEmpty ? "" : " of \(theirs.formatted(.list(type: .and)))"
            let went = "in case \(one ? "it" : "any") went"
            switch (mayHaveGone, places.isEmpty) {
            case (true, true): said.append("Look in Sent\(whose), \(went).")
            case (true, false):
                said.append("Look in Sent first, \(went), then in \(places)\(whose).")
            case (false, false): said.append("Look in \(places)\(whose).")
            case (false, true): break
            }
            let here = kept.count { $0.1 == .thisMac }
            if here == unsent.count {
                said.append("What you wrote is still on this Mac.")
            } else if here > 0 {
                let which = here == 1 ? "one" : "\(here)"
                said.append("What you wrote in \(which) of them is still on this Mac.")
            }
        }
        if changes > 0 {
            let others = changes == 1 ? "1 other change" : "\(changes) other changes"
            said.append("\(others) couldn’t be made\(unsent.isEmpty ? " either" : "").")
        }
        return said.joined(separator: " ")
    }
}

extension DroppedAction {
    /// What couldn't be done, and why, such as "Posthouse couldn’t star “Lunch”. Too many messages
    /// to change at once." `address` is its Mailbox's, if that is to be named.
    func explanation(
        in address: String? = nil, now: Date = .now, timeZone: TimeZone = .current
    ) -> String {
        if let unsent {
            let from = address.map { " from \($0)" } ?? ""
            let why = unsent.why.explanation(now: now, timeZone: timeZone)
            return "\(quoted ?? "A message") wasn’t sent\(from). \(why)"
        }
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
        let place = address.map { " in \($0)" } ?? ""
        return "Posthouse couldn’t \(what)\(place). \(why)\(kept)"
    }

    /// Its subject, if anybody knows that.
    private var quoted: String? {
        subject.map { $0.isEmpty ? "“No Subject”" : "“\($0.shortened(to: 60))”" }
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
            if messageCount > 1 { "\(messageCount) messages" } else { quoted ?? "a message" }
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

extension Unsent {
    enum Place { case drafts, trash, thisMac }

    /// Where its text is to be found, or `nil` if that has gone since.
    var keptIn: Place? {
        guard draft != nil else { return nil }
        switch why {
        case .draftInTrash: return .trash
        case .tooLarge, .mailboxGone: return .thisMac
        case .alreadySent, .draftChanged, .repeatNotAgreed, .sendingNotAllowed, .fromNotAllowed,
            .domainInReview, .domainRefused, .domainNotReady, .noRecipients, .badRecipients,
            .tooManyRecipients, .suppressedAddresses, .dailyLimit, .tooOld, .other:
            return .drafts
        }
    }
}

extension UnsentReason {
    /// Whether it may be in Sent, from here or from another device.
    var mayHaveGone: Bool {
        self == .tooOld || self == .alreadySent || self == .repeatNotAgreed
    }

    /// The soonest that it can be sent, if it has to wait for that.
    var retryAt: Date? {
        guard case .dailyLimit(let retryAt) = self else { return nil }
        return retryAt
    }

    /// What `explanation` has no room for: each address in full, one to a line, up to a bound.
    var details: String? {
        guard case .suppressedAddresses(let addresses) = self else { return nil }
        if Self.named(of: addresses) == addresses { return nil }
        let names = addresses.prefix(50).map { $0.shortenedInside(to: 320) }
        let more = addresses.count - names.count
        let last = more > 0 ? [more == 1 ? "and 1 other" : "and \(more) others"] : []
        return (names + last).joined(separator: "\n")
    }

    /// Those of them that `explanation` names, and how: three, or one if they are long.
    private static func named(of addresses: [String]) -> [String] {
        let names = addresses.prefix(3).map { $0.shortenedInside(to: 40) }
        let length = names.reduce(0) { $0 + $1.count }
        return length > 100 ? Array(names.prefix(1)) : names
    }

    /// Why it wasn't sent, and what to do about that.
    func explanation(
        now: Date = .now, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        switch self {
        case .alreadySent:
            "The draft had been sent from another device. What you wrote here is still in Drafts, "
                + "in case it says something else."
        case .draftChanged:
            "The draft was changed or deleted on another device. Your version is in Drafts. Read "
                + "it through, then send it."
        case .draftInTrash:
            "The draft was moved to Trash on another device. Find it in Trash, choose Message > "
                + "\(MailMove.takeOutOfTrash.title()), then send it."
        case .repeatNotAgreed:
            "This draft’s message had been sent already, so it would have gone a second time. It’s "
                + "in Drafts, in case you still want to send it."
        case .sendingNotAllowed:
            "Your workspace can’t send mail at the moment. The message is in Drafts. Write to "
                + "postmaster@posthouse.email from another account to ask why."
        case .fromNotAllowed:
            "The address it’s from doesn’t belong to this mailbox any more. The message is in "
                + "Drafts. Copy it into a new message to send it."
        case .domainInReview:
            "The domain it’s from is being looked at. The message is in Drafts. You can send it "
                + "again once that’s done. If it takes long, write to postmaster@posthouse.email "
                + "from another account."
        case .domainRefused:
            "The domain it’s from can’t send mail with Posthouse. The message is in Drafts. Write "
                + "to postmaster@posthouse.email from another account to ask why."
        case .domainNotReady:
            "The domain it’s from isn’t set up to send mail. The message is in Drafts. Check the "
                + "domain’s records on posthouse.email, then send it again."
        case .noRecipients:
            "It isn’t to anyone. The message is in Drafts. Add someone, then send it again."
        case .badRecipients:
            "It’s to an address that mail can’t be sent to. The message is in Drafts. Check who "
                + "it’s to, then send it again."
        case .tooManyRecipients:
            "It’s to more than 1,000 people. The message is in Drafts. Take some of them out, then "
                + "send it again."
        case .suppressedAddresses(let addresses):
            Self.explanation(ofSuppressed: addresses)
        case .dailyLimit(nil):
            "It’s to more people than your workspace can send to in a day. The message is in "
                + "Drafts. Take some of them out, then send it again."
        case .dailyLimit(let retryAt?):
            "It would have taken your workspace over the number of people it can send to in a day. "
                + "The message is in Drafts. "
                + Self.whenToRetry(retryAt, now: now, timeZone: timeZone, locale: locale)
        case .tooLarge:
            "It’s too large. What you wrote is still on this Mac. Make it shorter, then send it "
                + "again."
        case .mailboxGone:
            "You can’t open its mailbox any more. What you wrote is still on this Mac, for you to "
                + "copy."
        case .tooOld:
            "It waited over 90 days to reach the server. Look in Sent first, in case it went. If "
                + "it didn’t, send it again from Drafts."
        case .other(let title):
            "The server refused it: \(title). The message is still a draft, so you can change it "
                + "and send it again."
        }
    }

    /// It always names the day, since the notice can stay up past midnight. A time within a minute
    /// is given as the next one, since the server still refuses the message as that minute begins.
    private static func whenToRetry(
        _ retryAt: Date, now: Date, timeZone: TimeZone, locale: Locale
    ) -> String {
        if retryAt <= now { return "You can send it again now." }
        var style = Date.FormatStyle(date: .abbreviated, time: .shortened)
        style.timeZone = timeZone
        style.locale = locale
        let minutes = (retryAt.timeIntervalSince1970 / 60).rounded(.up)
        let minute = Date(timeIntervalSince1970: minutes * 60)
        return "You can send it again from \(minute.formatted(style))."
    }

    /// There can be a thousand, each as long as whoever wrote it liked. `details` has the rest.
    private static func explanation(ofSuppressed addresses: [String]) -> String {
        let names = named(of: addresses)
        let more = addresses.count - names.count
        let list = names + (more > 0 ? [more == 1 ? "1 other" : "\(more) others"] : [])
        let who = list.formatted(.list(type: .and))
        if addresses.count == 1 {
            return "\(who) doesn’t exist, so the message wasn’t sent to anybody. It’s in Drafts. "
                + "Correct the address or take it out, then send it again. If it does exist, write "
                + "to postmaster@posthouse.email."
        }
        return "\(who) don’t exist, so the message wasn’t sent to anybody. It’s in Drafts. Correct "
            + "those addresses or take them out, then send it again. If they do exist, write to "
            + "postmaster@posthouse.email."
    }
}
