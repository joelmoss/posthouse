import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

/// Puts the view on the window's background, in this appearance.
@MainActor
private func backdrop(_ view: NSView, _ size: NSSize, _ appearance: NSAppearance.Name) -> NSView {
    let backdrop = NSView(frame: NSRect(origin: .zero, size: size))
    backdrop.appearance = NSAppearance(named: appearance)
    backdrop.wantsLayer = true
    backdrop.effectiveAppearance.performAsCurrentDrawingAppearance {
        backdrop.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    view.frame = backdrop.bounds
    backdrop.addSubview(view)
    return backdrop
}

/// The sidebar at its narrowest: Labels nested four deep, a name that no Label has, one collapsed,
/// and names too long to fit.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func theSidebarLooksRightWithNestedLabels(appearance: NSAppearance.Name) throws {
    _ = NSApplication.shared
    let (session, engine, _) = try aSignedInSession()
    engine.moreLabels = [
        aLabel("Archive", .archive), aLabel("Sent", .sent), aLabel("Junk", .junk),
        aLabel("Trash", .trash), aLabel("Receipts"), aLabel("Travel/2026/Rome"),
        aLabel("Travel/2026/Rome/Tickets and reservations"), aLabel("Old"), aLabel("Old/2019"),
        aLabel("A label with a name far too long for the sidebar"), aLabel("旅行"),
    ]
    // Another's list, so no row is selected: a selection isn't drawn right offscreen.
    let elsewhere = ThreadList(session: try aSignedInSession().0)
    let sidebar = SidebarViewController(session: session, list: elsewhere)
    let view = backdrop(sidebar.view, NSSize(width: 180, height: 480), appearance)
    let outline = sidebar.outlineView
    // A source list draws a translucent material behind its rows, whose shade depends on the Mac.
    outline.backgroundColor = .clear
    // Under the Mailbox and six others comes Old, which has another under it.
    #expect(outline.isExpandable(outline.item(atRow: 7)))
    outline.collapseItem(outline.item(atRow: 7))
    view.layoutSubtreeIfNeeded()

    expectLooksRight(view, in: appearance, testName: "theSidebarLooksRightWithNestedLabels")
}

/// The picker with a Label on every Message, one on some, one on none and one too long to fit, then
/// once a name has been typed.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func thePickerLooksRight(appearance: NSAppearance.Name) {
    _ = NSApplication.shared
    let choices: [LabelChoice] = [
        .init(label: aLabel("Receipts"), carried: .all),
        .init(label: aLabel("Travel/2026/Rome"), carried: .some),
        .init(
            label: aLabel(
                "Travel/2026/Rome/Tickets, reservations and everything else for the trip"),
            carried: .none),
        .init(label: aLabel("Work"), carried: .none),
    ]
    let both = NSView(frame: NSRect(x: 0, y: 0, width: 680, height: 340))
    for typed in ["", "rome"] {
        let picker = LabelPicker(choices: choices, refusal: { _ in nil }, onTake: { _ in })
        let view = backdrop(picker.view, NSSize(width: 340, height: 340), appearance)
        picker.announce = { _ in }
        picker.field.stringValue = typed
        picker.controlTextDidChange(Notification(name: NSControl.textDidChangeNotification))
        view.frame.origin.x = typed.isEmpty ? 0 : 340
        both.addSubview(view)
        view.layoutSubtreeIfNeeded()
        // The highlight is in the accent colour, which is the person's own.
        #expect(picker.tableView.selectedRow == (typed.isEmpty ? -1 : 0))
        picker.tableView.deselectAll(nil)
    }

    expectLooksRight(both, in: appearance, testName: "thePickerLooksRight")
}

/// A mark is a few points wide, which a picture that is a little off would still pass.
@MainActor
@Test func eachChoiceIsMarkedByWhetherTheThreadHasIt() throws {
    _ = NSApplication.shared
    let choices = [LabelChoice.Carried.all, .some, .none].enumerated().map {
        LabelChoice(label: aLabel("Label \($0)"), carried: $1)
    }
    let picker = LabelPicker(choices: choices, refusal: { _ in nil }, onTake: { _ in })
    picker.announce = { _ in }
    _ = picker.view
    picker.field.stringValue = "label"
    picker.controlTextDidChange(Notification(name: NSControl.textDidChangeNotification))

    let marks = try (0..<4).map { row in
        let cell = picker.tableView.view(atColumn: 0, row: row, makeIfNecessary: true)
        return try #require(cell as? NSTableCellView).imageView?.image?.tiffRepresentation
    }
    let symbols = ["checkmark", "minus", nil, "plus"].map { name in
        name.flatMap { NSImage(systemSymbolName: $0, accessibilityDescription: nil) }?
            .tiffRepresentation
    }
    #expect(marks == symbols)
    #expect(Set(symbols).count == 4)
}

/// The field for a Label's name, with why a name won't do.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func theNameFieldLooksRight(appearance: NSAppearance.Name) throws {
    _ = NSApplication.shared
    let taken = "Travel/2026/Rome/Tickets, reservations and everything else for the trip"
    let naming = LabelNameAlert.toRename(taken, nested: 0) { .taken(name: $0) }
    let fields = try #require(naming.alert.accessoryView)
    let view = NSView(frame: NSRect(x: 0, y: 0, width: 292, height: 94))
    fields.setFrameOrigin(NSPoint(x: 16, y: 16))
    view.addSubview(fields)

    expectLooksRight(
        backdrop(view, view.frame.size, appearance), in: appearance,
        testName: "theNameFieldLooksRight")
}
