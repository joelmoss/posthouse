import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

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
    // 14:02 in London on Saturday 5 December 2026.
    let now = Date(timeIntervalSince1970: 1_796_479_320)
    let long = Person(
        name: "Augusta Ada King, Countess of Lovelace", address: "ada.lovelace@mail.example.org")
    let thread = UUID()
    func message(_ hoursAgo: Double, _ from: Person, _ labels: [Uuid], _ flags: [Flag]) -> Message {
        aMessage(
            threadID: thread, receivedAt: now - hoursAgo * 3600, from: from,
            subject: "A subject far too long to fit on one line of the reader at its narrowest",
            labels: labels, flags: flags)
    }
    let grace = Person(name: "Grace Hopper", address: "grace@example.org")
    engine.threadMessages[thread] = [
        message(30, long, [trash.id], [.read, .starred]), message(5, grace, [], [.read]),
        message(3, grace, [trash.id], []), message(1, long, [], [.read]),
    ]
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = TimeZone(identifier: "Europe/London")!

    let size = NSSize(width: 360, height: 330)
    let both = NSView(frame: NSRect(x: 0, y: 0, width: size.width, height: 2 * size.height))
    both.appearance = NSAppearance(named: appearance)
    both.wantsLayer = true
    both.effectiveAppearance.performAsCurrentDrawingAppearance {
        both.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    var readers: [ReaderViewController] = []
    for shown in [false, true] {
        let view = ReaderViewController(session: session, reader: Reader(session: session))
        readers.append(view)
        view.headerText = { [calendar] in
            MessageHeaderText(
                $0, primaryAddress: $1, now: now, calendar: calendar,
                locale: Locale(identifier: "en_GB"))
        }
        view.movable = { [reader = view.reader] in Set(reader.messages.map(\.id)) }
        view.view.frame = NSRect(
            origin: NSPoint(x: 0, y: shown ? 0 : size.height), size: size)
        both.addSubview(view.view)
        let reader = view.reader
        reader.open(mailboxID: engine.mailbox.id, threadID: thread)
        if shown {
            reader.toggleOthers()
            reader.toggle(reader.messages[2].id)
        }
        try await until {
            let open = reader.messages.filter { reader.isOpen($0.id) }
            return open.allSatisfy { reader.body(of: $0.id) != .loading }
        }
    }

    expectLooksRight(both, in: appearance, testName: "aThreadPartlyInTrashLooksRight")
}
