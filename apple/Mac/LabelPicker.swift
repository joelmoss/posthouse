import AppKit
import PosthouseShared

/// Chooses a Label to put on a Thread or take off it, by typing. The keyboard stays in the field:
/// the arrows move through the Labels that match, Return takes the one highlighted, and Escape
/// closes. A name that no Label has can be made into one.
@MainActor
final class LabelPicker: NSViewController, NSTableViewDataSource, NSTableViewDelegate,
    NSSearchFieldDelegate
{
    enum Row: Equatable {
        case choice(LabelChoice)
        /// To make a Label called this, and put it on the Thread.
        case make(String)

        /// What VoiceOver says of it.
        var spoken: String {
            switch self {
            case .choice(let choice):
                switch choice.carried {
                case .all: "\(choice.label.name), added"
                case .some: "\(choice.label.name), on some messages"
                case .none: "\(choice.label.name), not added"
                }
            case .make(let name): "New label \(name)"
            }
        }
    }

    let field = PickerField()
    let tableView = NSTableView()
    /// Says why there is nothing to choose.
    let note = NSTextField(wrappingLabelWithString: "")
    private(set) var rows: [Row] = []
    /// Says a line through VoiceOver, which hears nothing of a highlight while the field has the
    /// keyboard.
    var announce: (String) -> Void = { VoiceOver.say($0, quietly: false) }
    private let choices: [LabelChoice]
    private let refusal: (String) -> LabelRefusal?
    private let onTake: (Row) -> Void
    /// Changes to the highlight made by typing, which say nothing until there is something typed.
    private var isListing = false

    /// `refusal` says why a new Label can't be called a name. `onTake` hears of the row taken, once
    /// the picker has closed.
    init(
        choices: [LabelChoice], refusal: @escaping (String) -> LabelRefusal?,
        onTake: @escaping (Row) -> Void
    ) {
        self.choices = choices
        self.refusal = refusal
        self.onTake = onTake
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func loadView() {
        field.placeholderString = "Add or remove a label"
        field.setAccessibilityLabel("Label")
        field.delegate = self
        field.controlSize = .large

        let column = NSTableColumn(identifier: PickerCell.identifier)
        column.resizingMask = .autoresizingMask
        tableView.addTableColumn(column)
        tableView.headerView = nil
        tableView.style = .inset
        tableView.rowHeight = 26
        tableView.columnAutoresizingStyle = .uniformColumnAutoresizingStyle
        tableView.allowsMultipleSelection = false
        tableView.refusesFirstResponder = true
        tableView.setAccessibilityLabel("Labels")
        tableView.dataSource = self
        tableView.delegate = self
        tableView.target = self
        tableView.action = #selector(clicked)

        let scrollView = NSScrollView()
        scrollView.documentView = tableView
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false

        note.textColor = .secondaryLabelColor
        note.alignment = .center

        let cancel = NSButton(title: "Cancel", target: self, action: #selector(cancelled))
        cancel.keyEquivalent = "\u{1b}"

        let view = NSView(frame: NSRect(x: 0, y: 0, width: 340, height: 340))
        for subview in [field, scrollView, note, cancel] as [NSView] {
            subview.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(subview)
        }
        NSLayoutConstraint.activate([
            view.widthAnchor.constraint(equalToConstant: 340),
            view.heightAnchor.constraint(equalToConstant: 340),
            field.topAnchor.constraint(equalTo: view.topAnchor, constant: 16),
            field.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 16),
            field.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -16),
            scrollView.topAnchor.constraint(equalTo: field.bottomAnchor, constant: 8),
            scrollView.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 6),
            scrollView.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -6),
            scrollView.bottomAnchor.constraint(equalTo: cancel.topAnchor, constant: -10),
            note.centerYAnchor.constraint(equalTo: scrollView.centerYAnchor),
            note.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 28),
            note.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -28),
            cancel.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -16),
            cancel.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -14),
        ])
        self.view = view
        list()
    }

    override func viewDidAppear() {
        super.viewDidAppear()
        view.window?.makeFirstResponder(field)
    }

    // MARK: - Listing

    private var typed: String {
        field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Lists what matches the name typed, and highlights the best of it.
    private func list() {
        rows = choices.matching(typed).map(Row.choice)
        let refused = typed.isEmpty ? nil : refusal(typed)
        if !typed.isEmpty, refused == nil { rows.append(.make(typed)) }
        note.stringValue =
            if !rows.isEmpty {
                ""
            } else if typed.isEmpty {
                "No labels yet. Type a name to make one."
            } else {
                refused?.explanation ?? "No labels match."
            }
        note.isHidden = !rows.isEmpty
        isListing = true
        tableView.reloadData()
        // With nothing typed, Return would take one that nobody asked for.
        if rows.isEmpty || typed.isEmpty {
            tableView.deselectAll(nil)
        } else {
            highlight(0)
        }
        isListing = false
        if !typed.isEmpty { sayHighlighted() }
    }

    private func highlight(_ row: Int) {
        tableView.selectRowIndexes([row], byExtendingSelection: false)
        tableView.scrollRowToVisible(row)
    }

    private func moveHighlight(by step: Int) {
        guard !rows.isEmpty else { return }
        let from = tableView.selectedRow
        let row = from < 0 ? (step > 0 ? 0 : rows.count - 1) : from + step
        highlight(min(max(row, 0), rows.count - 1))
    }

    private func sayHighlighted() {
        let row = tableView.selectedRow
        announce(rows.indices.contains(row) ? rows[row].spoken : note.stringValue)
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        if !isListing, tableView.selectedRow >= 0 { sayHighlighted() }
    }

    func numberOfRows(in tableView: NSTableView) -> Int { rows.count }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int)
        -> NSView?
    {
        let cell =
            tableView.makeView(withIdentifier: PickerCell.identifier, owner: self)
            as? PickerCell ?? PickerCell()
        cell.show(rows[row])
        return cell
    }

    func tableView(_ tableView: NSTableView, rowViewForRow row: Int) -> NSTableRowView? {
        PickerRow()
    }

    // MARK: - Keys and clicks

    func controlTextDidChange(_ notification: Notification) { list() }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy selector: Selector) -> Bool
    {
        let page = max(Int(tableView.visibleRect.height / tableView.rowHeight) - 1, 1)
        switch selector {
        case #selector(moveDown(_:)): moveHighlight(by: 1)
        case #selector(moveUp(_:)): moveHighlight(by: -1)
        case #selector(scrollPageDown(_:)), #selector(pageDown(_:)): moveHighlight(by: page)
        case #selector(scrollPageUp(_:)), #selector(pageUp(_:)): moveHighlight(by: -page)
        case #selector(insertNewline(_:)): take(tableView.selectedRow)
        case #selector(cancelOperation(_:)): close()
        default: return false
        }
        return true
    }

    @objc private func clicked() { take(tableView.clickedRow) }
    @objc private func cancelled() { close() }

    /// Closes, and hands the row over. Without one there is nothing to do.
    private func take(_ row: Int) {
        guard rows.indices.contains(row) else {
            NSSound.beep()
            return
        }
        let taken = rows[row]
        close()
        onTake(taken)
    }

    private func close() {
        if presentingViewController != nil { dismiss(nil) }
    }
}

/// The picker's field. The key that opened it, held down, types nothing into it.
@MainActor
final class PickerField: NSSearchField, NSTextViewDelegate {
    /// The event under way, which a test gives.
    var currentEvent: () -> NSEvent? = { NSApplication.shared.currentEvent }

    func textView(
        _ textView: NSTextView, shouldChangeTextIn range: NSRange, replacementString text: String?
    ) -> Bool {
        guard stringValue.isEmpty, let event = currentEvent(), event.type == .keyDown else {
            return true
        }
        return !event.isARepeat
    }
}

/// A row whose highlight looks as if the table had the keyboard, since the keys act on it.
@MainActor
private final class PickerRow: NSTableRowView {
    override var isEmphasized: Bool {
        get { true }
        set {}
    }

    override func drawSelection(in dirtyRect: NSRect) {
        NSColor.selectedContentBackgroundColor.setFill()
        NSBezierPath(roundedRect: bounds.insetBy(dx: 10, dy: 0), xRadius: 6, yRadius: 6).fill()
    }
}

/// A Label to choose: whether the Thread has it, and its whole name.
@MainActor
private final class PickerCell: NSTableCellView {
    static let identifier = NSUserInterfaceItemIdentifier("Choice")

    init() {
        super.init(frame: .zero)
        identifier = Self.identifier
        let icon = NSImageView()
        let text = NSTextField(labelWithString: "")
        // The end of a nested Label's name says which it is.
        text.lineBreakMode = .byTruncatingMiddle
        text.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        for subview in [icon, text] as [NSView] {
            subview.translatesAutoresizingMaskIntoConstraints = false
            addSubview(subview)
        }
        imageView = icon
        textField = text
        NSLayoutConstraint.activate([
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 16),
            text.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            text.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),
            text.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    func show(_ row: LabelPicker.Row) {
        let symbol: String?
        switch row {
        case .choice(let choice):
            textField?.stringValue = choice.label.name
            symbol =
                switch choice.carried {
                case .all: "checkmark"
                case .some: "minus"
                case .none: nil
                }
        case .make(let name):
            textField?.stringValue = "New Label “\(name)”"
            symbol = "plus"
        }
        imageView?.image = symbol.flatMap {
            NSImage(systemSymbolName: $0, accessibilityDescription: nil)
        }
        toolTip = textField?.stringValue
        textField?.setAccessibilityLabel(row.spoken)
    }
}

/// A menu item that does what it holds.
@MainActor
final class MenuItem: NSMenuItem {
    private let run: () -> Void

    init(_ title: String, run: @escaping () -> Void) {
        self.run = run
        super.init(title: title, action: #selector(chosen), keyEquivalent: "")
        target = self
    }

    @available(*, unavailable)
    required init(coder: NSCoder) {
        fatalError("not from a nib")
    }

    @objc private func chosen() { run() }
}

/// The Message menu's Labels: each of the person's own, marked if the Thread has it. It is filled as
/// it opens.
@MainActor
final class LabelsMenu: NSObject, NSMenuDelegate {
    /// The window that says which Thread, or nil if there is none.
    var window: () -> MainWindowController? = {
        let action = #selector(MainWindowController.chooseLabel(_:))
        return NSApp.target(forAction: action) as? MainWindowController
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.autoenablesItems = false
        menu.removeAllItems()
        window()?.fillLabels(menu)
        if menu.items.isEmpty {
            menu.addItem(withTitle: "No Labels", action: nil, keyEquivalent: "").isEnabled = false
        }
    }

    /// None has a key, so a key pressed needn't fill it.
    func menuHasKeyEquivalent(
        _ menu: NSMenu, for event: NSEvent, target: AutoreleasingUnsafeMutablePointer<AnyObject?>,
        action: UnsafeMutablePointer<Selector?>
    ) -> Bool {
        false
    }
}
