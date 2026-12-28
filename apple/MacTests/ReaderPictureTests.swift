import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

/// 14:02 in London on Saturday 5 December 2026.
private let pictureTime = Date(timeIntervalSince1970: 1_796_479_320)

/// Two readers on the Thread at that time, one above the other, once their bodies have been asked
/// for. `prepare` sets up each, given whether it is the lower.
@MainActor
private func readers(
    two session: Session, on thread: Uuid, in mailbox: Uuid, height: CGFloat,
    appearance: NSAppearance.Name, prepare: (Reader, _ lower: Bool) -> Void
) async throws -> PictureView {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = TimeZone(identifier: "Europe/London")!
    let size = NSSize(width: 360, height: height)
    let both = PictureView(frame: NSRect(x: 0, y: 0, width: size.width, height: 2 * size.height))
    both.appearance = NSAppearance(named: appearance)
    both.wantsLayer = true
    both.effectiveAppearance.performAsCurrentDrawingAppearance {
        both.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    for lower in [false, true] {
        let view = ReaderViewController(session: session, reader: Reader(session: session))
        both.readers.append(view)
        view.headerText = { [calendar] in
            MessageHeaderText(
                $0, primaryAddress: $1, now: pictureTime, calendar: calendar,
                locale: Locale(identifier: "en_GB"))
        }
        view.movable = { [reader = view.reader] in
            let all = Set(reader.messages.map(\.id))
            return .init(trash: all, junk: all)
        }
        view.view.frame = NSRect(origin: NSPoint(x: 0, y: lower ? 0 : height), size: size)
        both.addSubview(view.view)
        let reader = view.reader
        reader.open(mailboxID: mailbox, threadID: thread)
        prepare(reader, lower)
        try await until {
            let open = reader.messages.filter { reader.isOpen($0.id) }
            return open.allSatisfy { reader.body(of: $0.id) != .loading }
        }
    }
    return both
}

/// Keeps the controllers of the readers in it.
@MainActor
private final class PictureView: NSView {
    var readers: [ReaderViewController] = []
}

/// The reader at its narrowest, with long names and a long subject. Above, a Thread with two of its
/// four Messages in Trash, and below, the same with those on show. The bodies haven't downloaded,
/// so no web view is drawn.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aThreadPartlyInTrashLooksRight(appearance: NSAppearance.Name) async throws {
    _ = NSApplication.shared
    let (session, engine, _) = try aSignedInSession()
    let trash = MailLabel(id: UUID(), version: 1, name: "Trash", role: .trash)
    engine.moreLabels = [trash]
    let long = Person(
        name: "Augusta Ada King, Countess of Lovelace", address: "ada.lovelace@mail.example.org")
    let thread = UUID()
    func message(_ hoursAgo: Double, _ from: Person, _ labels: [Uuid], _ flags: [Flag]) -> Message {
        aMessage(
            threadID: thread, receivedAt: pictureTime - hoursAgo * 3600, from: from,
            subject: "A subject far too long to fit on one line of the reader at its narrowest",
            labels: labels, flags: flags)
    }
    let grace = Person(name: "Grace Hopper", address: "grace@example.org")
    engine.threadMessages[thread] = [
        message(30, long, [trash.id], [.read, .starred]), message(5, grace, [], [.read]),
        message(3, grace, [trash.id], []), message(1, long, [], [.read]),
    ]

    let both = try await readers(
        two: session, on: thread, in: engine.mailbox.id, height: 330, appearance: appearance
    ) { reader, lower in
        guard lower else { return }
        reader.toggleOthers()
        reader.toggle(reader.messages[2].id)
    }

    expectLooksRight(both, in: appearance, testName: "aThreadPartlyInTrashLooksRight")
}

/// The reader at its narrowest, on a Thread with one Message marked as Junk that the server has yet
/// to hear of, open above and closed below.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aMessageInJunkLooksRight(appearance: NSAppearance.Name) async throws {
    _ = NSApplication.shared
    let (session, engine, _) = try aSignedInSession()
    let junk = MailLabel(id: UUID(), version: 1, name: "Junk", role: .junk)
    let trash = MailLabel(id: UUID(), version: 1, name: "Trash", role: .trash)
    engine.moreLabels = [junk, trash]
    let long = Person(
        name: "Augusta Ada King, Countess of Lovelace", address: "ada.lovelace@mail.example.org")
    let thread = UUID()
    func message(_ hoursAgo: Double, _ from: Person, _ labels: [Uuid], _ flags: [Flag]) -> Message {
        aMessage(
            threadID: thread, receivedAt: pictureTime - hoursAgo * 3600, from: from,
            subject: "Lunch on Thursday?", labels: labels, flags: flags)
    }
    engine.threadMessages[thread] = [
        message(5, long, [junk.id], [.starred]),
        message(1, Person(name: "Grace Hopper", address: "grace@example.org"), [], [.read]),
    ]

    let both = try await readers(
        two: session, on: thread, in: engine.mailbox.id, height: 270, appearance: appearance
    ) { reader, lower in
        if !lower { reader.toggle(reader.messages[0].id) }
    }

    // The marks are too small for the comparison to miss them.
    let marks = both.readers.map { $0.messageViews.map(\.header.junkMark.isHidden) }
    #expect(marks == [[false, true], [false, true]])
    expectLooksRight(both, in: appearance, testName: "aMessageInJunkLooksRight")
}

/// The reader at its narrowest, on a message that waits to be sent with this Mac offline: as it is
/// read above, and closed beside one that came later below.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aMessageThatWaitsToBeSentLooksRight(appearance: NSAppearance.Name) async throws {
    _ = NSApplication.shared
    let (session, engine, events) = try aSignedInSession()
    let drafts = MailLabel(id: UUID(), version: 1, name: "Drafts", role: .drafts)
    let trash = MailLabel(id: UUID(), version: 1, name: "Trash", role: .trash)
    engine.moreLabels = [drafts, trash]
    events.yield(.status(.offline(retryAt: pictureTime)))
    try await until { session.status != .idle }
    let thread = UUID()
    func message(_ hoursAgo: Double, _ from: String, _ labels: [Uuid]) -> Message {
        aMessage(
            threadID: thread, receivedAt: pictureTime - hoursAgo * 3600,
            from: Person(name: from, address: "\(from.lowercased())@example.org"),
            subject: "Lunch on Thursday?", labels: labels, flags: [.read])
    }
    var sending = message(5, "Joel", [drafts.id])
    sending.isSending = true
    engine.threadMessages[thread] = [sending, message(1, "Grace", [])]

    let both = try await readers(
        two: session, on: thread, in: engine.mailbox.id, height: 290, appearance: appearance
    ) { reader, lower in
        if !lower { reader.toggle(reader.messages[0].id) }
    }

    expectLooksRight(both, in: appearance, testName: "aMessageThatWaitsToBeSentLooksRight")
}

/// The reader on attachments in each state: above, those that are here or can be had, with a name
/// too long for the line and one selected, and below, with this Mac offline and some that failed.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aMessageWithAttachmentsLooksRight(appearance: NSAppearance.Name) async throws {
    _ = NSApplication.shared
    let long = "A report whose name goes on for far longer than anybody would want, final 2.txt"
    let files: [(String?, Int64)] = [
        ("Menu.txt", 182_000), (long, 1_240_000), ("Holiday film.txt", 24_500_000),
        ("空のファイル.txt", 0), (nil, 48_000), ("Notes.txt", 2_000), ("Plan.txt", 3_100_000),
        ("Last.txt", 900),
    ]
    let thread = UUID()
    let grace = Person(name: "Grace Hopper", address: "grace@example.org")
    let message = aMessage(
        threadID: thread, receivedAt: pictureTime - 3600, from: grace, subject: "The files",
        flags: [.read],
        attachments: files.enumerated().map { index, file in
            Attachment(
                part: "\(index + 2)", filename: file.0, contentType: "text/plain", size: file.1)
        })
    let all = NSView(frame: NSRect(x: 0, y: 0, width: 360, height: 760))
    all.appearance = NSAppearance(named: appearance)
    var kept: [AnyObject] = []
    for isOffline in [false, true] {
        let (session, engine, events) = try aSignedInSession()
        engine.threadMessages[thread] = [message]
        engine.partsHere[message.id] = ["2", "5"]
        if isOffline {
            events.yield(.status(.offline(retryAt: pictureTime)))
            try await until { if case .offline = session.status { true } else { false } }
        } else {
            engine.downloading = [("4", 9_300_000, false), ("8", 1_100_000, true)].map {
                AttachmentDownload(
                    mailboxId: engine.mailbox.id, messageId: message.id, raw: "one", part: $0.0,
                    received: $0.1, total: 24_500_000, isWaiting: $0.2)
            }
        }
        let both = try await readers(
            two: session, on: thread, in: engine.mailbox.id, height: 380, appearance: appearance
        ) { _, _ in }
        let reader = both.readers[isOffline ? 1 : 0]
        if isOffline {
            let problems: [(String, AttachmentProblem)] = [
                ("3", .offline), ("4", .gone), ("6", .diskFull),
            ]
            for (part, problem) in problems {
                let id = AttachmentID(mailboxID: engine.mailbox.id, message: message, part: part)
                reader.reader.attachments.note(problem, for: id)
            }
        }
        reader.view.removeFromSuperview()
        reader.view.frame = NSRect(x: 0, y: isOffline ? 0 : 380, width: 360, height: 380)
        all.wantsLayer = true
        all.effectiveAppearance.performAsCurrentDrawingAppearance {
            all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
        }
        all.addSubview(reader.view)
        if !isOffline {
            all.layoutSubtreeIfNeeded()
            let table = reader.messageViews[0].attachments.list.table
            table.selectRowIndexes([1], byExtendingSelection: false)
        }
        kept += [both, session]
    }
    for _ in 0..<3 { all.layoutSubtreeIfNeeded() }

    expectLooksRight(all, in: appearance, testName: "aMessageWithAttachmentsLooksRight")
    withExtendedLifetime(kept) {}
}
