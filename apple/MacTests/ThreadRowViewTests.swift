import AppKit
import PosthouseShared
import SnapshotTesting
import Testing

// Snapshots of a Thread list row in each of its states, in light and dark
// mode. A difference shows in the failure's image; after a change meant to
// alter the look, delete the snapshot and run again to record the new one.

@MainActor
@Test(arguments: [NSAppearance.Name.aqua, .darkAqua])
func aRowLooksRightInEachState(appearance: NSAppearance.Name) {
    _ = NSApplication.shared
    let rows: [(ThreadRowText, selected: Bool)] = [
        (text(unread: true, count: 3), false),
        (text(unread: false), false),
        (
            text(
                unread: true,
                people: "Ada Lovelace, Grace Hopper, Margaret Hamilton, Katherine Johnson",
                subject: "A subject far too long to fit on one line of the Thread list"),
            false
        ),
        (text(unread: true, count: 2), true),
    ]
    let view = Stack(rows: rows)
    view.appearance = NSAppearance(named: appearance)

    assertSnapshot(
        of: view, as: .image(precision: 0.99, perceptualPrecision: 0.98),
        named: appearance == .aqua ? "light" : "dark")
}

// 14:02 in London on Saturday 5 December 2026.
private let now = Date(timeIntervalSince1970: 1_796_479_320)

private func text(
    unread: Bool,
    count: Int64 = 1,
    people: String = "Ada Lovelace",
    subject: String = "Lunch on Thursday?"
) -> ThreadRowText {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = TimeZone(identifier: "Europe/London")!
    let row = Row(
        threadId: UUID(), sortedAt: now - 3600, receivedAt: now - 3600, subject: subject,
        snippet: "Are you free around one? There’s a new place on the corner.",
        people: people.split(separator: ", ").map { Person(name: String($0), address: "x@example.org") },
        messageCount: count, unread: unread)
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
