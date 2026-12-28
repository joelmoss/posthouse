import AppKit
import PosthouseShared
import SnapshotTesting
import Testing

// Snapshots of a Thread list row in each of its states, in light and dark
// mode, and what other tests need to take theirs. A difference shows in the
// failure's image; after a change meant to alter the look, record them afresh
// with bin/test-mac-vm --record.
//
// Text draws a little differently from one macOS to the next, so the
// snapshots are compared only on the macOS they were recorded on: this Mac,
// or a Tart guest (bin/test-mac-vm). CI's older macOS skips them; anywhere
// else, a different macOS fails, so an upgrade can't quietly stop them.

/// The macOS the snapshots were recorded on.
let snapshotMacOS = 27
let macOS = ProcessInfo.processInfo.operatingSystemVersion.majorVersion

/// Where the snapshots are: beside this file, or where
/// `POSTHOUSE_SNAPSHOTS` says, as in a Tart guest, which has no copy of
/// this Mac's folders.
private func snapshotDirectory(filePath: String) -> String {
    let file = URL(fileURLWithPath: filePath)
    let all =
        ProcessInfo.processInfo.environment["POSTHOUSE_SNAPSHOTS"].map(URL.init(fileURLWithPath:))
        ?? file.deletingLastPathComponent().appending(path: "__Snapshots__")
    return all.appending(path: file.deletingPathExtension().lastPathComponent).path
}

/// Compares the view with its picture, named after the test and the appearance.
@MainActor
func expectLooksRight(
    _ view: NSView, in appearance: NSAppearance.Name, testName: String,
    filePath: String = #filePath, sourceLocation: SourceLocation = #_sourceLocation
) {
    guard macOS == snapshotMacOS else {
        Issue.record(
            """
            The snapshots were recorded on macOS \(snapshotMacOS), and this is macOS \(macOS). \
            Run them with bin/test-mac-vm, or record them afresh on this macOS with \
            bin/test-mac-vm --record (with VM_BASE on this macOS) and set snapshotMacOS.
            """, sourceLocation: sourceLocation)
        return
    }
    let failure = verifySnapshot(
        of: view, as: .image(precision: 0.99, perceptualPrecision: 0.98),
        named: appearance == .aqua ? "light" : "dark",
        snapshotDirectory: snapshotDirectory(filePath: filePath),
        testName: "\(testName)-appearance")
    if let failure { Issue.record(Comment(rawValue: failure), sourceLocation: sourceLocation) }
}

@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aRowLooksRightInEachState(appearance: NSAppearance.Name) {
    _ = NSApplication.shared
    let rows: [(ThreadRowText, selected: Bool)] = [
        (text(unread: true, count: 3), false),
        (text(unread: false, starred: true), false),
        (
            text(
                unread: true, starred: true,
                people: "Ada Lovelace, Grace Hopper, Margaret Hamilton, Katherine Johnson",
                subject: "A subject far too long to fit on one line of the Thread list"),
            false
        ),
        (text(unread: true, starred: true, count: 2, hasAttachments: true), true),
        (text(unread: false, hasAttachments: true), false),
        (text(unread: false, isSending: true), false),
        (text(unread: false, isSending: true), true),
    ]
    let view = Stack(rows: rows)
    view.appearance = NSAppearance(named: appearance)

    expectLooksRight(view, in: appearance, testName: "aRowLooksRightInEachState")
}

@MainActor
@Test func aRowSaysWhetherItsThreadIsUnreadOrStarred() {
    let cell = ThreadRowView()
    cell.show(text(unread: true, starred: true))
    #expect(cell.accessibilityLabel()?.hasPrefix("Unread, Starred, Ada Lovelace") == true)
    cell.show(text(unread: false))
    #expect(cell.accessibilityLabel()?.hasPrefix("Ada Lovelace") == true)
    cell.show(text(unread: false, isSending: true))
    #expect(cell.accessibilityLabel()?.hasPrefix("Waiting to send, Ada Lovelace") == true)
    #expect(cell.clip.isHidden)
    cell.show(text(unread: true, hasAttachments: true))
    #expect(cell.accessibilityLabel()?.hasPrefix("Unread, Has attachments, Ada") == true)
    #expect(!cell.clip.isHidden)
}

// 14:02 in London on Saturday 5 December 2026.
private let now = Date(timeIntervalSince1970: 1_796_479_320)

private func text(
    unread: Bool,
    starred: Bool = false,
    count: Int64 = 1,
    people: String = "Ada Lovelace",
    subject: String = "Lunch on Thursday?",
    isSending: Bool = false,
    hasAttachments: Bool = false
) -> ThreadRowText {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = TimeZone(identifier: "Europe/London")!
    let row = Row(
        threadId: UUID(), sortedAt: now - 3600, receivedAt: now - 3600, subject: subject,
        snippet: "Are you free around one? There’s a new place on the corner.",
        people: people.split(separator: ", ").map { Person(name: String($0), address: "x@example.org") },
        messageCount: count, unread: unread, starred: starred, isSending: isSending,
        hasAttachments: hasAttachments)
    return ThreadRowText(
        row, primaryAddress: "joel@example.com", now: now, calendar: calendar,
        locale: Locale(identifier: "en_GB"))
}

/// Rows one above another, each on the list's background, or on a fixed
/// blue when selected: the accent colour is the Mac's own setting, which
/// would make the snapshots differ from Mac to Mac.
@MainActor
private final class Stack: NSView {
    init(rows: [(ThreadRowText, selected: Bool)]) {
        let height = ThreadRowView.height
        super.init(
            frame: NSRect(x: 0, y: 0, width: 320, height: height * CGFloat(rows.count)))
        for (index, (text, selected)) in rows.enumerated() {
            let backdrop = Backdrop(selected: selected)
            backdrop.frame = NSRect(
                x: 0, y: bounds.height - height * CGFloat(index + 1), width: 320, height: height)
            let cell = ThreadRowView()
            cell.frame = backdrop.bounds
            cell.backgroundStyle = selected ? .emphasized : .normal
            cell.show(text)
            backdrop.addSubview(cell)
            addSubview(backdrop)
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}

@MainActor
private final class Backdrop: NSView {
    let selected: Bool

    init(selected: Bool) {
        self.selected = selected
        super.init(frame: .zero)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func draw(_ dirtyRect: NSRect) {
        (selected ? NSColor.systemBlue : NSColor.controlBackgroundColor).setFill()
        bounds.fill()
    }
}
