import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// Making, renaming and deleting Labels from the sidebar and the menus, and choosing one for a
// Thread. No window or alert is ever shown.

private func aLabel(_ name: String, _ role: LabelRole? = nil) -> MailLabel {
    MailLabel(id: UUID(), version: 1, name: name, role: role)
}

/// A window on an Inbox of three Threads, with a Message in each, the first two in Work too.
@MainActor
private final class LabelsWindow {
    let controller: MainWindowController
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let work = aLabel("Work")
    let clients = aLabel("Work/Clients")
    let rome = aLabel("Travel/Rome")
    let trash = aLabel("Trash", .trash)
    let junk = aLabel("Junk", .junk)
    let messages: [Message]
    /// The alerts asked, each with what answers it.
    var asked: [(alert: NSAlert, answer: (NSApplication.ModalResponse) -> Void)] = []
    var picker: LabelPicker?
    var beeps = 0

    var sidebar: SidebarViewController { controller.sidebarController }
    var outline: NSOutlineView { sidebar.outlineView }
    var table: ThreadTableView { controller.listController.tableView }
    var list: ThreadList { controller.listController.list }

    init() throws {
        (session, engine, events) = try aSignedInSession()
        engine.moreLabels = [trash, junk, work, clients, rome]
        let (inbox, work) = (engine.inboxLabel.id, work.id)
        messages = [[inbox, work], [inbox, work], [inbox]].map { aMessage(labels: $0) }
        for message in messages { engine.threadMessages[message.threadId] = [message] }
        controller = MainWindowController(session: session)
        controller.present = { alert, _, _ in Issue.record("\(alert.messageText)") }
        controller.ask = { [unowned self] in asked.append(($0, $2)) }
        controller.showPicker = { [unowned self] in
            picker = $0
            _ = $0.view
        }
        controller.beep = { [unowned self] in beeps += 1 }
        controller.window?.makeFirstResponder(controller.listController.tableView)
    }

    /// Lets the changes be made, and the window hear of them.
    func settle() async throws {
        await session.actions.finish()
        let labels = engine.moreLabels
        for label in [engine.inboxLabel] + labels {
            let rows = messages.filter {
                engine.threadMessages[$0.threadId]![0].labels.contains(label.id)
            }.map {
                Row(
                    threadId: $0.threadId, sortedAt: .now, receivedAt: .now, subject: "Hello",
                    snippet: "", people: [], messageCount: 1, unread: false, starred: false)
            }
            if label.id == engine.inboxLabel.id {
                engine.inboxRows = rows
            } else {
                engine.viewRows[view(label)] = rows
            }
        }
        let before = session.viewsChange.serial
        events.yield(.viewsChanged(([engine.inboxLabel] + labels).map(view)))
        try await until { self.session.viewsChange.serial > before }
        // The sidebar, the list and the reader hear just after the session.
        try await Task.sleep(for: .milliseconds(30))
    }

    func view(_ label: MailLabel) -> MailView {
        MailView(mailboxId: engine.mailbox.id, labelId: label.id)
    }

    func show(_ label: MailLabel) async throws {
        try await settle()
        list.show(view(label))
        table.selectRowIndexes([0], byExtendingSelection: false)
    }

    /// The names of the sidebar's rows, each indented by its level.
    var rows: [String] {
        (0..<outline.numberOfRows).map { row in
            let cell = outline.view(atColumn: 0, row: row, makeIfNecessary: true)
            let name = (cell as? NSTableCellView)?.textField?.stringValue ?? "?"
            return String(repeating: "  ", count: outline.level(forRow: row)) + name
        }
    }

    /// The menu of the row with this name.
    func menu(on name: String) throws -> NSMenu {
        let row = try #require(rows.firstIndex { $0.hasSuffix(name) })
        let menu = NSMenu()
        sidebar.fill(menu, forRow: row)
        return menu
    }

    func labels(_ index: Int) -> [Uuid] {
        engine.threadMessages[messages[index].threadId]![0].labels
    }

    func isOn(_ action: Selector) -> Bool {
        controller.validateMenuItem(NSMenuItem(title: "", action: action, keyEquivalent: ""))
    }

    func type(_ text: String) throws {
        let picker = try #require(picker)
        picker.field.stringValue = text
        picker.controlTextDidChange(Notification(name: NSControl.textDidChangeNotification))
    }

    func press(_ command: Selector) throws {
        let picker = try #require(picker)
        #expect(picker.control(picker.field, textView: NSTextView(), doCommandBy: command))
    }
}

extension NSMenu {
    @MainActor
    fileprivate var titles: [String] { items.filter { !$0.isSeparatorItem }.map(\.title) }

    /// Chooses the item with this title.
    @MainActor
    fileprivate func choose(_ title: String) throws {
        let item = try #require(items.first { $0.title == title })
        _ = item.target?.perform(item.action, with: item)
    }
}

/// Finds the field and the note in an alert that asks for a name.
@MainActor
private func nameFields(of alert: NSAlert) throws -> (field: NSTextField, note: NSTextField) {
    let fields = try #require(alert.accessoryView?.subviews as? [NSTextField])
    return (fields[0], fields[1])
}

@MainActor
private func type(_ name: String, in alert: NSAlert) throws {
    let (field, _) = try nameFields(of: alert)
    field.stringValue = name
    let changed = Notification(name: NSControl.textDidChangeNotification, object: field)
    (field.delegate as? LabelNameAlert)?.controlTextDidChange(changed)
}

// MARK: - The sidebar

@MainActor
@Test func theSidebarNestsLabelsAndKeepsWhatIsCollapsed() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    let all = [
        "joel@example.com", "  Inbox", "  Junk", "  Trash", "  Travel", "    Rome", "  Work",
        "    Clients",
    ]
    #expect(window.rows == all)
    // A name that no Label has can't be picked.
    let outline = window.outline
    let travel = try #require(outline.item(atRow: 4))
    #expect(!window.sidebar.outlineView(outline, shouldSelectItem: travel))

    // Collapsing what the View on show is under leaves the View on show.
    window.list.show(window.view(window.clients))
    #expect(outline.selectedRow == 7)
    outline.collapseItem(outline.item(atRow: 6))
    outline.collapseItem(outline.item(atRow: 4))
    #expect(window.list.view == window.view(window.clients))
    #expect(outline.selectedRow == -1)

    // It is still collapsed when the Label is renamed, and new ones come.
    window.engine.moreLabels[2].name = "Jobs"
    window.engine.moreLabels[3].name = "Jobs/Clients"
    window.engine.moreLabels.append(aLabel("Travel/Oslo"))
    let reloads = window.sidebar.reloads
    window.events.yield(.status(.idle))
    try await until { window.sidebar.reloads > reloads }
    #expect(window.rows == [all[0], "  Inbox", "  Junk", "  Trash", "  Jobs", "  Travel"])

    outline.expandItem(outline.item(atRow: 4))
    #expect(window.rows[5] == "    Clients")
    #expect(outline.selectedRow == 5)
}

@MainActor
@Test func aLabelIsMadeFromTheSidebarAndShownThoughItsPlaceIsCollapsed() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    let outline = window.outline
    outline.collapseItem(outline.item(atRow: 6))
    #expect(try window.menu(on: "  Inbox").titles == ["New Label…"])
    #expect(try window.menu(on: "joel@example.com").titles == ["New Label…"])
    #expect(try window.menu(on: "Travel").titles == ["New Label…", "New Label Under “Travel”…"])
    let menu = try window.menu(on: "Work")
    #expect(
        menu.titles == [
            "New Label…", "New Label Under “Work”…", "Rename Label…", "Delete Label…",
        ])

    try menu.choose("New Label Under “Work”…")
    let (alert, answer) = try #require(window.asked.first)
    let (field, note) = try nameFields(of: alert)
    #expect(field.stringValue == "Work/")
    try type("Work/Admin", in: alert)
    #expect(alert.buttons[0].isEnabled)
    // No second question while this one is up.
    window.sidebar.newLabelButton.performClick(nil)
    #expect(window.asked.count == 1 && window.beeps == 1)
    #expect(!window.isOn(#selector(MainWindowController.newLabel(_:))))

    // Another Device's comes while the person types.
    window.engine.moreLabels.append(aLabel("Work/Ads"))
    try type("work/ADS", in: alert)
    #expect(!alert.buttons[0].isEnabled)
    #expect(note.stringValue == "There’s already a label called “Work/Ads”.")
    try type("", in: alert)
    #expect(!alert.buttons[0].isEnabled)
    #expect(note.stringValue.isEmpty)
    try type("Work/Admin", in: alert)

    answer(.alertFirstButtonReturn)
    await window.session.actions.finish()
    #expect(window.engine.labelEdits == ["make Work/Admin"])
    let reloads = window.sidebar.reloads
    window.events.yield(.status(.idle))
    try await until { window.sidebar.reloads > reloads }
    #expect(window.rows.suffix(4) == ["  Work", "    Admin", "    Ads", "    Clients"])
    #expect(window.isOn(#selector(MainWindowController.newLabel(_:))))

    // Cancelled, nothing is made.
    window.sidebar.newLabelButton.performClick(nil)
    try type("Never", in: window.asked[1].alert)
    window.asked[1].answer(.alertSecondButtonReturn)
    await window.session.actions.finish()
    #expect(window.engine.labelEdits.count == 1)
}

@MainActor
@Test func aLabelIsRenamedFromTheSidebarAndTheMailboxMenu() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }

    try window.menu(on: "Work").choose("Rename Label…")
    let (alert, answer) = try #require(window.asked.first)
    #expect(alert.messageText == "Rename “Work”")
    #expect(alert.informativeText == "The labels nested under it move with it.")
    // Its own name is free to it.
    #expect(alert.buttons[0].isEnabled)
    try type("inbox", in: alert)
    #expect(!alert.buttons[0].isEnabled)
    try type("Jobs", in: alert)
    answer(.alertFirstButtonReturn)
    await window.session.actions.finish()
    #expect(window.engine.labelEdits == ["rename to Jobs"])

    // The menu bar's is for the View on show, and System labels have neither.
    let commands = [
        #selector(MainWindowController.renameLabel(_:)),
        #selector(MainWindowController.deleteLabel(_:)),
    ]
    #expect(commands.map(window.isOn) == [false, false])
    window.controller.renameLabel(nil)
    #expect(window.asked.count == 1)
    window.list.show(window.view(window.clients))
    #expect(commands.map(window.isOn) == [true, true])
    window.controller.renameLabel(nil)
    #expect(window.asked.last?.alert.messageText == "Rename “Work/Clients”")
}

@MainActor
@Test func deletingALabelAsksFirstAndItsViewGivesWayToTheInbox() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    try await window.show(window.work)
    #expect(window.list.count == 2)

    window.controller.deleteLabel(nil)
    let (alert, answer) = try #require(window.asked.first)
    #expect(alert.messageText == "Delete the label “Work”?")
    #expect(alert.informativeText.contains("comes off every message"))
    #expect(alert.informativeText.contains("No mail is deleted"))
    #expect(alert.informativeText.contains("nested under it stay"))
    // Return is Cancel's.
    #expect(alert.buttons.map(\.title) == ["Cancel", "Delete Label"])
    #expect(alert.buttons.map(\.keyEquivalent) == ["\r", ""])
    #expect(alert.buttons[1].hasDestructiveAction)

    answer(.alertFirstButtonReturn)
    await window.session.actions.finish()
    #expect(window.engine.labelEdits.isEmpty)

    window.controller.deleteLabel(nil)
    let delete = window.asked[1].alert.buttons[1].tag
    window.asked[1].answer(NSApplication.ModalResponse(rawValue: delete))
    await window.session.actions.finish()
    #expect(window.engine.labelEdits == ["delete Work"])
    window.events.yield(.viewsChanged([window.view(window.work)]))
    try await until { window.list.view == window.engine.inbox }
    try await until { window.rows.suffix(2) == ["  Work", "    Clients"] }
    #expect(window.outline.selectedRow == 1)
    #expect(!window.isOn(#selector(MainWindowController.deleteLabel(_:))))
}

@MainActor
@Test func aLabelTakenAsThePersonAgreedIsSaid() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    var said: [String] = []
    window.controller.present = { alert, _, closed in
        said.append("\(alert.messageText). \(alert.informativeText)")
        closed()
    }
    window.engine.refuseNextLabel = .taken(name: "Trips")
    window.controller.newLabel(nil)
    try type("Trips", in: window.asked[0].alert)
    window.asked[0].answer(.alertFirstButtonReturn)
    await window.session.actions.finish()

    #expect(
        said == [
            "Posthouse couldn’t save that label. There’s already a label called “Trips”."
        ])
}

// MARK: - Choosing one for a Thread

@MainActor
@Test func theLKeyPutsALabelOnTheThreadByTyping() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    try await window.show(window.engine.inboxLabel)
    window.table.selectRowIndexes([2], byExtendingSelection: false)
    var said: [String] = []

    window.table.keyDown(with: try key("l", code: 37))
    let picker = try #require(window.picker)
    picker.announce = { said.append($0) }
    #expect(picker.rows.count == 3)
    // With nothing typed, Return takes nothing until an arrow has picked.
    #expect(picker.tableView.selectedRow == -1)

    try window.type("w")
    try window.press(#selector(NSResponder.moveDown(_:)))
    try window.press(#selector(NSResponder.moveDown(_:)))
    try window.press(#selector(NSResponder.moveDown(_:)))
    try window.press(#selector(NSResponder.moveUp(_:)))
    try window.press(#selector(NSResponder.moveUp(_:)))
    #expect(
        said == [
            "Work, not added", "Work/Clients, not added", "New label w", "Work/Clients, not added",
            "Work, not added",
        ])
    try window.press(#selector(NSResponder.insertNewline(_:)))
    await window.session.actions.finish()

    #expect(window.labels(2).contains(window.work.id))
    #expect(window.controller.window?.undoManager?.undoActionName == "Add Label “Work”")
    // It is still in the Inbox, so the list stays where it is.
    #expect(window.table.selectedRow == 2)

    // Again, it says so, and takes it off.
    window.table.keyDown(with: try key("l", code: 37))
    try window.type("work")
    #expect(window.picker?.rows.first.map(\.spoken) == "Work, added")
    try window.press(#selector(NSResponder.insertNewline(_:)))
    await window.session.actions.finish()
    #expect(!window.labels(2).contains(window.work.id))

    // Escape changes nothing.
    window.table.keyDown(with: try key("l", code: 37))
    try window.type("work")
    try window.press(#selector(NSResponder.cancelOperation(_:)))
    await window.session.actions.finish()
    #expect(window.engine.labelChanges.count == 2)
}

@MainActor
@Test func theLKeyHeldDownOpensOnePickerAndTypesNothing() throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    window.engine.inboxRows = window.messages.map {
        Row(
            threadId: $0.threadId, sortedAt: .now, receivedAt: .now, subject: "", snippet: "",
            people: [], messageCount: 1, unread: false, starred: false)
    }
    window.list.reload()
    window.table.selectRowIndexes([0], byExtendingSelection: false)
    let held = try key("l", code: 37, isARepeat: true)
    window.controller.currentEvent = { held }
    window.table.keyDown(with: held)
    #expect(window.picker == nil && window.beeps == 0)

    let field = PickerField()
    let range = NSRange(location: 0, length: 0)
    func takes(_ event: NSEvent?) -> Bool {
        field.currentEvent = { event }
        return field.textView(NSTextView(), shouldChangeTextIn: range, replacementString: "l")
    }
    let pressed = try key("l", code: 37)
    #expect(!takes(held))
    #expect(takes(pressed))
    #expect(takes(nil))
    field.stringValue = "l"
    #expect(takes(held))
}

@MainActor
@Test func aNameNoLabelHasIsMadeAndPutOnTheThread() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    window.engine.moreLabels = [window.trash]
    try await window.show(window.engine.inboxLabel)

    window.controller.chooseLabel(nil)
    let picker = try #require(window.picker)
    #expect(picker.note.stringValue == "No labels yet. Type a name to make one.")
    try window.press(#selector(NSResponder.moveDown(_:)))
    // One a System label has can't be made, nor put on mail.
    try window.type("trash")
    #expect(picker.rows.isEmpty)
    #expect(picker.note.stringValue == "There’s already a label called “Trash”.")
    try window.type(" Trips ")
    #expect(picker.rows == [.make("Trips")])
    try window.press(#selector(NSResponder.insertNewline(_:)))
    await window.session.actions.finish()

    #expect(window.engine.labelEdits == ["make Trips"])
    let made = try #require(window.engine.moreLabels.last)
    #expect(window.labels(0).contains(made.id))
}

@MainActor
@Test func aThreadThatLosesTheLabelOnShowGivesWayToTheNextInTheListAndReader() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    try await window.show(window.work)
    window.controller.listController.openSelected()
    let reader = window.controller.readerController
    window.controller.window?.makeFirstResponder(reader.documentView)

    // The menu's, with the reader in charge.
    let menu = NSMenu()
    let labels = LabelsMenu()
    labels.window = { window.controller }
    labels.menuNeedsUpdate(menu)
    #expect(menu.titles == ["Travel/Rome", "Work", "Work/Clients"])
    #expect(menu.items.map(\.state) == [.off, .on, .off])
    #expect(menu.items.map(\.isEnabled) == [true, true, true])
    try menu.choose("Work")

    // At once, so the next key is for the next Thread.
    #expect(window.table.selectedRow == 1)
    #expect(reader.reader.shown?.threadID == window.messages[1].threadId)
    #expect(window.controller.window?.firstResponder === reader.documentView)
    try await window.settle()
    #expect(!window.labels(0).contains(window.work.id))
    #expect(window.list.count == 1)

    window.controller.window?.undoManager?.undo()
    try await window.settle()
    #expect(window.labels(0).contains(window.work.id))
    #expect(window.list.count == 2)
    #expect(reader.reader.shown?.threadID == window.messages[1].threadId)
}

@MainActor
@Test func aLabelOnSomeOfAThreadShowsAsMixedAndGoesOnTheRest() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    let thread = window.messages[0].threadId
    let reply = aMessage(threadID: thread, labels: [window.engine.inboxLabel.id])
    window.engine.threadMessages[thread]?.append(reply)
    try await window.show(window.engine.inboxLabel)

    let menu = NSMenu()
    window.controller.fillLabels(menu)
    #expect(menu.items.map(\.state) == [.off, .mixed, .off])
    window.controller.chooseLabel(nil)
    #expect(window.picker?.rows[1].spoken == "Work, on some messages")
    try menu.choose("Work")
    await window.session.actions.finish()

    #expect(window.engine.labelChanges.joined().map(\.messageIds) == [[reply.id]])
}

/// In Trash or Junk a Thread takes none, and with nothing selected there is nothing to put one on.
@MainActor
@Test func labelsAreOffWhereTheyDontApply() async throws {
    let window = try LabelsWindow()
    defer { window.controller.close() }
    let choose = #selector(MainWindowController.chooseLabel(_:))
    let item = try #require(
        window.controller.window?.toolbar?.items.first { $0.itemIdentifier == .label })
    #expect(!window.isOn(choose) && !window.controller.validateToolbarItem(item))

    for label in [window.trash, window.junk] {
        for message in window.messages {
            window.engine.threadMessages[message.threadId]?[0].labels = [label.id]
        }
        try await window.show(label)
        #expect(window.table.selectedRow == 0)
        #expect(!window.isOn(choose) && !window.controller.validateToolbarItem(item))
        let menu = NSMenu()
        window.controller.fillLabels(menu)
        #expect(menu.titles.sorted() == ["Travel/Rome", "Work", "Work/Clients"])
        #expect(menu.items.map(\.isEnabled) == [false, false, false])
        let beeps = window.beeps
        window.table.keyDown(with: try key("l", code: 37))
        #expect(window.picker == nil && window.beeps == beeps + 1)
    }

    window.engine.threadMessages[window.messages[0].threadId]?[0].labels = [
        window.engine.inboxLabel.id
    ]
    try await window.show(window.engine.inboxLabel)
    #expect(window.isOn(choose) && window.controller.validateToolbarItem(item))
}
