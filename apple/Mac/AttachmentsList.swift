import AppKit
import PosthouseShared
import QuickLookUI
import UniformTypeIdentifiers

/// The files attached to a draft, one to a line below its text: each with its icon, its name and
/// its size. It is as tall as what it holds up to a few lines, and then scrolls.
@MainActor
final class AttachmentsList: NSScrollView, NSTableViewDataSource, NSTableViewDelegate {
    let table = AttachmentsTable()
    private(set) var files: [AttachedFile] = []
    /// Called to take these out of the draft.
    var onRemove: ([AttachedFile]) -> Void = { _ in }
    /// Called to open one in the app it belongs to.
    var onOpen: (AttachedFile) -> Void = { _ in }
    /// Gives a copy of one for Quick Look.
    var copy: (AttachedFile) async -> URL? = { _ in nil }
    /// Whether files can be taken out. They can be opened all the same.
    var isEditable = true
    private let font: NSFont
    private lazy var height = heightAnchor.constraint(equalToConstant: 0)
    static let mostLines = 4
    /// Above the first line and below the last.
    private static let gap: CGFloat = 5

    init(font: NSFont) {
        self.font = font
        super.init(frame: .zero)
        let column = NSTableColumn(identifier: .init("File"))
        column.resizingMask = .autoresizingMask
        table.addTableColumn(column)
        table.headerView = nil
        table.style = .plain
        table.backgroundColor = .clear
        table.allowsMultipleSelection = true
        table.columnAutoresizingStyle = .firstColumnOnlyAutoresizingStyle
        table.intercellSpacing = .zero
        table.rowHeight = ceil(NSLayoutManager().defaultLineHeight(for: font)) + 8
        table.dataSource = self
        table.delegate = self
        table.target = self
        table.doubleAction = #selector(openClicked(_:))
        table.setAccessibilityLabel("Attachments")
        table.list = self
        let menu = NSMenu()
        for (title, action) in [
            ("Open", #selector(openChosen(_:))), ("Quick Look", #selector(quickLookChosen(_:))),
            ("Remove", #selector(removeChosen(_:))),
        ] {
            menu.addItem(withTitle: title, action: action, keyEquivalent: "").target = self
        }
        table.menu = menu
        documentView = table
        hasVerticalScroller = true
        autohidesScrollers = true
        drawsBackground = false
        // The text gives way first, but not to nothing, and then this does. The window never grows
        // for it.
        height.priority = .init(490)
        height.isActive = true
        isHidden = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Leaves the space above and below out of what scrolls, or a slip of the line before would
    /// show in it. The last file stays in sight, if it was, as the line at the foot grows.
    override func tile() {
        let seen = documentVisibleRect
        super.tile()
        guard bounds.height > 2 * Self.gap else { return }
        contentView.frame = contentView.frame.insetBy(dx: 0, dy: Self.gap)
        guard seen.height > 0, !files.isEmpty, seen.maxY >= table.frame.maxY - 1 else { return }
        table.scrollRowToVisible(files.count - 1)
    }

    /// Shows these, keeping what is selected. One that has just been added is scrolled to.
    func show(_ files: [AttachedFile]) {
        guard files != self.files else { return }
        let before = self.files
        let selected = Set(table.selectedRowIndexes.map { before[$0].id })
        let first = table.selectedRowIndexes.first
        self.files = files
        table.reloadData()
        var rows = IndexSet(files.indices.filter { selected.contains(files[$0].id) })
        // The next one, so that holding Delete goes on down the list.
        if rows.isEmpty, let first, !files.isEmpty { rows = [min(first, files.count - 1)] }
        table.selectRowIndexes(rows, byExtendingSelection: false)
        let lines = min(files.count, Self.mostLines)
        height.constant = files.isEmpty ? 0 : CGFloat(lines) * table.rowHeight + 2 * Self.gap
        let added = files.lastIndex { file in !before.contains { $0.id == file.id } }
        if !before.isEmpty, let added {
            // The list grows first, or part of the line could stay out of sight.
            superview?.layoutSubtreeIfNeeded()
            table.scrollRowToVisible(added)
        }
        table.reloadPreview()
    }

    func numberOfRows(in tableView: NSTableView) -> Int { files.count }

    func tableView(
        _ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int
    ) -> NSView? {
        AttachmentCell(files[row], font: font)
    }

    /// Typing a name finds it.
    func tableView(
        _ tableView: NSTableView, typeSelectStringFor tableColumn: NSTableColumn?, row: Int
    ) -> String? { files[row].name }

    /// Those a menu or a key is for: what was clicked, unless that is among those selected.
    private var chosen: [AttachedFile] {
        let clicked = table.clickedRow
        let rows = clicked >= 0 && !table.selectedRowIndexes.contains(clicked)
            ? [clicked] : table.selectedRowIndexes
        return rows.filter(files.indices.contains).map { files[$0] }
    }

    @objc private func openClicked(_ sender: Any?) {
        if files.indices.contains(table.clickedRow) { onOpen(files[table.clickedRow]) }
    }

    @objc fileprivate func openChosen(_ sender: Any?) { chosen.forEach(onOpen) }

    @objc fileprivate func removeChosen(_ sender: Any?) {
        guard isEditable, !chosen.isEmpty else { return NSSound.beep() }
        onRemove(chosen)
    }

    @objc fileprivate func quickLookChosen(_ sender: Any?) {
        let clicked = table.clickedRow
        if clicked >= 0, !table.selectedRowIndexes.contains(clicked) {
            table.selectRowIndexes([clicked], byExtendingSelection: false)
        }
        window?.makeFirstResponder(table)
        table.togglePreview()
    }
}

extension AttachmentsList: NSMenuItemValidation {
    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        guard !chosen.isEmpty else { return false }
        return menuItem.action != #selector(removeChosen(_:)) || isEditable
    }
}

/// One line: the icon its kind has, its name, and its size at the end. A long name gives up its
/// middle, which leaves the kind to be read.
private final class AttachmentCell: NSTableCellView {
    init(_ file: AttachedFile, font: NSFont) {
        super.init(frame: .zero)
        let mimeType = String(file.contentType.prefix { $0 != ";" })
        let kind = UTType(filenameExtension: (file.name as NSString).pathExtension)
            ?? UTType(mimeType: mimeType) ?? .data
        let icon = NSImageView(image: NSWorkspace.shared.icon(for: kind))
        icon.setAccessibilityElement(false)
        let name = NSTextField(labelWithString: file.name)
        name.font = font
        name.lineBreakMode = .byTruncatingMiddle
        name.toolTip = file.name
        name.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        name.setContentHuggingPriority(.defaultLow, for: .horizontal)
        let size = NSTextField(labelWithString: NotAttached.size(file.size))
        size.font = font
        size.textColor = .secondaryLabelColor
        size.setContentCompressionResistancePriority(.required, for: .horizontal)
        for view in [icon, name, size] as [NSView] {
            view.translatesAutoresizingMaskIntoConstraints = false
            addSubview(view)
            view.centerYAnchor.constraint(equalTo: centerYAnchor).isActive = true
        }
        textField = name
        NSLayoutConstraint.activate([
            // In line with the text above.
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 13),
            icon.widthAnchor.constraint(equalToConstant: 18),
            icon.heightAnchor.constraint(equalToConstant: 18),
            name.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            size.leadingAnchor.constraint(equalTo: name.trailingAnchor, constant: 8),
            size.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -13),
        ])
        setAccessibilityElement(true)
        setAccessibilityRole(.staticText)
        setAccessibilityLabel("\(file.name), \(NotAttached.size(file.size))")
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}

/// The table, with Finder's and Mail's keys: Return opens, Space shows it in Quick Look, and Delete
/// takes it out.
final class AttachmentsTable: NSTableView, @preconcurrency QLPreviewPanelDataSource,
    @preconcurrency QLPreviewPanelDelegate
{
    fileprivate weak var list: AttachmentsList?
    /// The draft's, so that taking a file out can be undone from here as from the text.
    var undo: UndoManager?
    /// The copies that Quick Look shows, one for each file selected.
    private var previews: [NSURL] = []

    override var undoManager: UndoManager? { undo }

    override func keyDown(with event: NSEvent) {
        guard event.modifierFlags.isDisjoint(with: [.command, .option, .control]) else {
            return super.keyDown(with: event)
        }
        switch event.specialKey {
        case .carriageReturn, .enter: list?.openChosen(nil)
        case .delete, .backspace, .deleteForward: list?.removeChosen(nil)
        case .tab: window?.selectNextKeyView(nil)
        case .backTab: window?.selectPreviousKeyView(nil)
        default:
            if event.charactersIgnoringModifiers == " " { return togglePreview() }
            super.keyDown(with: event)
        }
    }

    /// The Edit menu has no Delete, but another app's shortcut or VoiceOver may ask.
    @objc func delete(_ sender: Any?) { list?.removeChosen(sender) }

    override func becomeFirstResponder() -> Bool {
        let becomes = super.becomeFirstResponder()
        if becomes, selectedRowIndexes.isEmpty, numberOfRows > 0 {
            selectRowIndexes([0], byExtendingSelection: false)
        }
        return becomes
    }

    // MARK: - Quick Look

    func togglePreview() {
        if QLPreviewPanel.sharedPreviewPanelExists(), QLPreviewPanel.shared().isVisible {
            return QLPreviewPanel.shared().orderOut(nil)
        }
        Task {
            await makePreviews()
            guard !previews.isEmpty else { return NSSound.beep() }
            QLPreviewPanel.shared().makeKeyAndOrderFront(nil)
        }
    }

    private func makePreviews() async {
        guard let list else { return }
        var made: [NSURL] = []
        for row in selectedRowIndexes where list.files.indices.contains(row) {
            if let url = await list.copy(list.files[row]) { made.append(url as NSURL) }
        }
        previews = made
    }

    /// What is selected has changed, while the panel may be showing it.
    func reloadPreview() {
        guard QLPreviewPanel.sharedPreviewPanelExists(),
            let panel = QLPreviewPanel.shared(), panel.isVisible, panel.dataSource === self
        else { return }
        Task {
            await makePreviews()
            if previews.isEmpty { panel.orderOut(nil) } else { panel.reloadData() }
        }
    }

    override func selectRowIndexes(_ indexes: IndexSet, byExtendingSelection extend: Bool) {
        super.selectRowIndexes(indexes, byExtendingSelection: extend)
        reloadPreview()
    }

    override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool { true }

    override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        control(by: self)
    }

    override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        control(by: nil)
    }

    /// AppKit calls the two above on the main thread, though they aren't declared so. There is only
    /// the one panel.
    nonisolated private func control(by table: AttachmentsTable?) {
        MainActor.assumeIsolated {
            guard let panel = QLPreviewPanel.shared() else { return }
            panel.dataSource = table
            panel.delegate = table
        }
    }

    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int { previews.count }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> (any QLPreviewItem)! {
        previews.indices.contains(index) ? previews[index] : nil
    }

    /// The arrows go on moving through the list while the panel has the keyboard.
    func previewPanel(_ panel: QLPreviewPanel!, handle event: NSEvent!) -> Bool {
        guard event.type == .keyDown, [.upArrow, .downArrow].contains(event.specialKey) else {
            return false
        }
        keyDown(with: event)
        reloadPreview()
        return true
    }
}

/// The composer's own view, which takes files dropped anywhere on it that the text doesn't, and
/// shows that they can be let go.
@MainActor
final class DropView: NSView {
    /// Whether files can be attached now.
    var takesFiles: () -> Bool = { false }
    var onDrop: (Attachable) -> Void = { _ in }
    private let frameLayer = CALayer()

    init() {
        super.init(frame: .zero)
        registerForDraggedTypes(Attachable.droppedTypes)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    var isHighlighted = false {
        didSet { if isHighlighted != oldValue { showHighlight() } }
    }

    private func showHighlight() {
        wantsLayer = true
        guard isHighlighted else { return frameLayer.removeFromSuperlayer() }
        frameLayer.borderWidth = 3
        effectiveAppearance.performAsCurrentDrawingAppearance {
            frameLayer.borderColor = NSColor.controlAccentColor.cgColor
        }
        // Below the title bar, which goes over the view.
        frameLayer.frame = safeAreaRect
        frameLayer.zPosition = 1
        layer?.addSublayer(frameLayer)
    }

    /// Whether these can be let go here.
    func enter(_ sender: any NSDraggingInfo) -> NSDragOperation {
        let files = Attachable(sender.draggingPasteboard, isDropped: true)
        isHighlighted = takesFiles() && files != nil
        return isHighlighted ? .copy : []
    }

    func leave() { isHighlighted = false }

    func take(_ sender: any NSDraggingInfo) -> Bool {
        defer { leave() }
        guard takesFiles(), let files = Attachable(sender.draggingPasteboard, isDropped: true)
        else { return false }
        onDrop(files)
        return true
    }

    override func draggingEntered(_ sender: any NSDraggingInfo) -> NSDragOperation { enter(sender) }
    override func draggingUpdated(_ sender: any NSDraggingInfo) -> NSDragOperation { enter(sender) }
    override func draggingExited(_ sender: (any NSDraggingInfo)?) { leave() }
    override func draggingEnded(_ sender: any NSDraggingInfo) { leave() }
    override func performDragOperation(_ sender: any NSDraggingInfo) -> Bool { take(sender) }
}
