import AppKit
import PosthouseShared
import QuickLookUI
import UniformTypeIdentifiers

/// A file in an `AttachmentsList`.
struct ListedFile: Equatable {
    /// What its owner knows it by.
    let id: String
    let name: String
    /// What it opens as.
    let kind: AttachmentName
    /// In bytes.
    let size: UInt64
    var state = AttachmentState.here

    /// One of a draft's own, which is always here.
    init(_ file: AttachedFile) {
        id = file.id.uuidString
        name = file.name
        kind = AttachmentName(file.name, contentType: file.contentType)
        size = file.size
    }

    /// One of a Message's, under the only name it is ever shown by.
    init(_ attachment: Attachment, state: AttachmentState) {
        id = attachment.part
        kind = AttachmentName(attachment.filename, contentType: attachment.contentType)
        name = kind.text
        size = UInt64(max(attachment.size, 0))
        self.state = state
    }
}

/// The files attached to a draft or to a Message, one to a line: each with its icon, its name and
/// its size. A draft's are as tall as what it holds up to a few lines, and then scroll. A Message's
/// are all in the reader's own scroll view, and say how each is getting on.
@MainActor
final class AttachmentsList: NSScrollView, NSTableViewDataSource, NSTableViewDelegate {
    let table = AttachmentsTable()
    private(set) var files: [ListedFile] = []
    /// Called to take these out of the draft.
    var onRemove: ([ListedFile]) -> Void = { _ in }
    /// Called to open one in the app it belongs to.
    var onOpen: (ListedFile) -> Void = { _ in }
    /// Gives a copy of one for Quick Look.
    var copy: (ListedFile) async -> URL? = { _ in nil }
    /// Called to download one that isn't here, to stop that, and to try what failed again.
    var onDownload: (ListedFile) -> Void = { _ in }
    var onCancel: (ListedFile) -> Void = { _ in }
    var onRetry: (ListedFile) -> Void = { _ in }
    /// Called to save these where the person chooses.
    var onSave: ([ListedFile]) -> Void = { _ in }
    /// Gives what is dragged out for one.
    var promise: (ListedFile) -> NSPasteboardWriting? = { _ in nil }
    /// Whether these came in a Message, and are only to be read.
    let areReceived: Bool
    /// Whether files can be taken out. They can be opened all the same.
    var isEditable = true
    private let font: NSFont
    private lazy var height = heightAnchor.constraint(equalToConstant: 0)
    static let mostLines = 4
    /// Above the first line and below the last.
    private static let gap: CGFloat = 5

    init(font: NSFont, areReceived: Bool = false) {
        self.font = font
        self.areReceived = areReceived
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
        let own: [(String, Selector)] =
            areReceived
            ? [
                ("Download", #selector(downloadChosen(_:))),
                ("Cancel Download", #selector(cancelChosen(_:))),
                ("Save…", #selector(saveChosen(_:))),
            ] : [("Remove", #selector(removeChosen(_:)))]
        for (title, action) in [
            ("Open", #selector(openChosen(_:))), ("Quick Look", #selector(quickLookChosen(_:))),
        ] + own {
            menu.addItem(withTitle: title, action: action, keyEquivalent: "").target = self
        }
        table.menu = menu
        documentView = table
        hasVerticalScroller = true
        autohidesScrollers = true
        drawsBackground = false
        // The text gives way first, but not to nothing, and then this does. The window never grows
        // for it.
        height.priority = areReceived ? .required : .init(490)
        if areReceived {
            verticalScrollElasticity = .none
            table.setDraggingSourceOperationMask(.copy, forLocal: false)
            table.setDraggingSourceOperationMask(.copy, forLocal: true)
        }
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

    /// All of a Message's are in the reader, so that is what scrolls.
    override func scrollWheel(with event: NSEvent) {
        guard areReceived else { return super.scrollWheel(with: event) }
        nextResponder?.scrollWheel(with: event)
    }

    /// Shows these, keeping what is selected. One that has just been added is scrolled to.
    func show(_ files: [ListedFile]) {
        guard files != self.files else { return }
        let before = self.files
        defer { fitReceived() }
        if files.map(\.id) == before.map(\.id), files.map(\.name) == before.map(\.name) {
            // Only how they are getting on, which mustn't take the line from under the pointer.
            self.files = files
            var hasCome = false
            for (row, file) in files.enumerated() where file != before[row] {
                let cell = table.view(atColumn: 0, row: row, makeIfNecessary: false)
                (cell as? AttachmentCell)?.show(file)
                if file.hasNote != before[row].hasNote {
                    table.noteHeightOfRows(withIndexesChanged: [row])
                }
                if file.state == .here, table.selectedRowIndexes.contains(row) { hasCome = true }
            }
            if hasCome { table.reloadPreview() }
            return
        }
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

    /// A Message's are never cut short.
    private func fitReceived() {
        guard areReceived else { return }
        let lines = files.indices.reduce(0) { $0 + tableView(table, heightOfRow: $1) }
        height.constant = files.isEmpty ? 0 : lines + 2 * Self.gap
    }

    /// One that has gone wrong says why on a line of its own.
    func tableView(_ tableView: NSTableView, heightOfRow row: Int) -> CGFloat {
        table.rowHeight + (files[row].hasNote ? AttachmentCell.noteHeight : 0)
    }

    func numberOfRows(in tableView: NSTableView) -> Int { files.count }

    func tableView(
        _ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int
    ) -> NSView? {
        let cell = AttachmentCell(files[row], font: font, areReceived: areReceived)
        let id = files[row].id
        // As it is by then.
        cell.onPress = { [weak self] in
            if let file = self?.files.first(where: { $0.id == id }) { self?.pressed(file) }
        }
        guard areReceived else { return cell }
        cell.actions = [
            action("Open", on: id) { $0.onOpen($1) },
            action("Quick Look", on: id) { $0.quickLook($1) },
            action("Save", on: id) { $0.onSave([$1]) },
        ]
        return cell
    }

    /// What VoiceOver offers for the file with this ID, as it is by then.
    private func action(
        _ name: String, on id: String,
        does: @escaping @MainActor (AttachmentsList, ListedFile) -> Void
    ) -> NSAccessibilityCustomAction {
        NSAccessibilityCustomAction(name: name) { [weak self] in
            MainActor.assumeIsolated {
                guard let self, let file = self.files.first(where: { $0.id == id }) else {
                    return false
                }
                does(self, file)
                return true
            }
        }
    }

    /// The button at the end of its line, which does what there is to do.
    private func pressed(_ file: ListedFile) {
        switch file.state {
        case .here: break
        case .notHere: onDownload(file)
        case .downloading: onCancel(file)
        case .failed: onRetry(file)
        }
    }

    /// Typing a name finds it. In a Message, letters are commands.
    func tableView(
        _ tableView: NSTableView, typeSelectStringFor tableColumn: NSTableColumn?, row: Int
    ) -> String? { areReceived ? nil : files[row].name }

    func tableView(
        _ tableView: NSTableView, pasteboardWriterForRow row: Int
    ) -> NSPasteboardWriting? {
        areReceived ? promise(files[row]) : nil
    }

    /// Those a menu or a key is for: what was clicked, unless that is among those selected.
    private var chosen: [ListedFile] {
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

    fileprivate var isDownloadingChosen: Bool { chosen.contains(where: \.isDownloading) }

    @objc fileprivate func downloadChosen(_ sender: Any?) {
        for file in chosen where file.canDownload { onDownload(file) }
    }

    @objc fileprivate func cancelChosen(_ sender: Any?) {
        for file in chosen where file.isDownloading { onCancel(file) }
    }

    @objc fileprivate func saveChosen(_ sender: Any?) {
        if !chosen.isEmpty { onSave(chosen) }
    }

    private func quickLook(_ file: ListedFile) {
        guard let row = files.firstIndex(where: { $0.id == file.id }) else { return }
        table.selectRowIndexes([row], byExtendingSelection: false)
        window?.makeFirstResponder(table)
        table.showPreview()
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
        switch menuItem.action {
        case #selector(removeChosen(_:)): return isEditable
        case #selector(downloadChosen(_:)):
            menuItem.isHidden = !chosen.contains(where: \.canDownload)
        case #selector(cancelChosen(_:)):
            menuItem.isHidden = !chosen.contains(where: \.isDownloading)
        default: break
        }
        return true
    }
}

extension ListedFile {
    fileprivate var isDownloading: Bool {
        if case .downloading = state { true } else { false }
    }

    fileprivate var hasNote: Bool {
        if case .failed = state { true } else { false }
    }

    fileprivate var canDownload: Bool {
        if case .notHere = state { true } else { false }
    }

    /// Its size, or how much of it has come.
    fileprivate var detail: String {
        switch state {
        case .downloading(_, _, isWaiting: true): "Waiting to go on…"
        case .downloading(let received, let total, _):
            "\(NotAttached.size(min(max(received, 1000), total))) of \(NotAttached.size(total))"
        case .notHere(isOffline: true): "Not downloaded, \(NotAttached.size(size))"
        case .here, .notHere, .failed: NotAttached.size(size)
        }
    }

    /// What VoiceOver says of it.
    fileprivate var spoken: String {
        let about: String? =
            switch state {
            case .here: nil
            case .notHere(let isOffline):
                isOffline ? "not downloaded, and you’re offline" : "not downloaded"
            case .downloading(_, _, isWaiting: true): "waiting for the connection"
            case .downloading(let received, let total, _):
                "downloading, \(total == 0 ? 0 : received * 100 / total) percent"
            case .failed(let problem): problem.text
            }
        let parts = [name, kind.kindText, NotAttached.size(size), about]
        return parts.compactMap(\.self).joined(separator: ", ")
    }
}

/// One line: the icon its kind has, its name, and its size at the end, with a button to download it
/// or to stop that. A long name gives up its middle, which leaves the kind to be read. What went
/// wrong with it is said below.
final class AttachmentCell: NSTableCellView {
    /// Called as the button is pressed.
    var onPress: () -> Void = {}
    private let detail = NSTextField(labelWithString: "")
    private let progress = NSProgressIndicator()
    let button = NSButton()
    /// What VoiceOver offers for it, before what its button does.
    var actions: [NSAccessibilityCustomAction] = [] {
        didSet { showActions() }
    }
    private let note = NSTextField(labelWithString: "")
    private let areReceived: Bool
    static let noteHeight: CGFloat = 16

    fileprivate init(_ file: ListedFile, font: NSFont, areReceived: Bool) {
        self.areReceived = areReceived
        super.init(frame: .zero)
        let icon = NSImageView(image: NSWorkspace.shared.icon(for: file.kind.kind))
        icon.setAccessibilityElement(false)
        let name = NSTextField(labelWithString: file.name)
        name.font = font
        name.lineBreakMode = .byTruncatingMiddle
        // Or the end of a name in Arabic or Hebrew would be at its other side.
        name.baseWritingDirection = .leftToRight
        name.toolTip = areReceived ? "\(file.name)\n\(file.kind.kindText)" : file.name
        name.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        name.setContentHuggingPriority(.defaultLow, for: .horizontal)
        detail.font = .monospacedDigitSystemFont(ofSize: font.pointSize, weight: .regular)
        detail.textColor = .secondaryLabelColor
        progress.style = .spinning
        progress.isIndeterminate = false
        progress.controlSize = .small
        progress.minValue = 0
        progress.maxValue = 1
        progress.setAccessibilityElement(false)
        button.controlSize = .small
        button.target = self
        button.action = #selector(pressed)
        note.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        note.textColor = .secondaryLabelColor
        note.lineBreakMode = .byTruncatingTail
        note.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        // Hidden ones take no room.
        let end = NSStackView(views: [detail, progress, button])
        end.spacing = 6
        end.setHuggingPriority(.required, for: .horizontal)
        for view in [detail, button] as [NSView] {
            view.setContentCompressionResistancePriority(.required, for: .horizontal)
        }
        for view in [icon, name, end, note] as [NSView] {
            view.translatesAutoresizingMaskIntoConstraints = false
            addSubview(view)
        }
        textField = name
        let line = ceil(NSLayoutManager().defaultLineHeight(for: font)) + 8
        NSLayoutConstraint.activate([
            // In line with the text above.
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 13),
            icon.widthAnchor.constraint(equalToConstant: 18),
            icon.heightAnchor.constraint(equalToConstant: 18),
            icon.centerYAnchor.constraint(equalTo: topAnchor, constant: line / 2),
            name.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            name.centerYAnchor.constraint(equalTo: icon.centerYAnchor),
            end.leadingAnchor.constraint(equalTo: name.trailingAnchor, constant: 8),
            end.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -13),
            end.centerYAnchor.constraint(equalTo: icon.centerYAnchor),
            note.leadingAnchor.constraint(equalTo: name.leadingAnchor),
            note.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -13),
            note.topAnchor.constraint(equalTo: topAnchor, constant: line - 4),
        ])
        setAccessibilityElement(true)
        setAccessibilityRole(.staticText)
        show(file)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Shows how it is getting on.
    fileprivate func show(_ file: ListedFile) {
        detail.stringValue = file.detail
        progress.isHidden = !file.isDownloading
        note.isHidden = true
        detail.isHidden = false
        button.isHidden = false
        switch file.state {
        case .here: button.isHidden = true
        case .notHere(let isOffline):
            button.isHidden = isOffline
            offer("Download", symbol: "arrow.down.circle")
        case .downloading(let received, let total, _):
            progress.doubleValue = total == 0 ? 0 : Double(received) / Double(total)
            offer("Cancel Download", symbol: "xmark.circle.fill")
        case .failed(let problem):
            note.stringValue = problem.text
            note.toolTip = problem.text
            note.isHidden = false
            button.isHidden = !problem.canRetry
            detail.isHidden = problem.canRetry
            offer("Try Again")
        }
        let label = "\(file.name), \(NotAttached.size(file.size))"
        setAccessibilityLabel(areReceived ? file.spoken : label)
        showActions()
    }

    private func showActions() {
        let press = NSAccessibilityCustomAction(name: button.title) { [weak self] in
            MainActor.assumeIsolated { self?.onPress() }
            return true
        }
        setAccessibilityCustomActions(actions + (button.isHidden ? [] : [press]))
    }

    /// A symbol, whose title is for VoiceOver and the pointer, or a title alone.
    private func offer(_ title: String, symbol: String? = nil) {
        button.title = title
        button.image = symbol.flatMap {
            NSImage(systemSymbolName: $0, accessibilityDescription: title)
        }
        button.imagePosition = symbol == nil ? .noImage : .imageOnly
        button.isBordered = symbol == nil
        button.bezelStyle = .push
        button.toolTip = symbol == nil ? nil : title
        button.setAccessibilityLabel(title)
        showColours()
    }

    override var backgroundStyle: NSView.BackgroundStyle {
        didSet { showColours() }
    }

    private func showColours() {
        let isSelected = backgroundStyle == .emphasized
        button.contentTintColor =
            isSelected ? .alternateSelectedControlTextColor : .secondaryLabelColor
        if button.isBordered { button.contentTintColor = nil }
    }

    @objc private func pressed() { onPress() }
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
    private var previews: [any QLPreviewItem] = []
    /// What makes them.
    private var previewing: Task<Void, Never>?

    override var undoManager: UndoManager? { undo }

    override func keyDown(with event: NSEvent) {
        guard event.modifierFlags.isDisjoint(with: [.command, .option, .control]) else {
            return super.keyDown(with: event)
        }
        switch event.specialKey {
        case .carriageReturn, .enter: list?.openChosen(nil)
        case .delete, .backspace, .deleteForward:
            // The reader has no such key.
            if list?.areReceived == false { list?.removeChosen(nil) }
        case .tab: window?.selectNextKeyView(nil)
        case .backTab: window?.selectPreviousKeyView(nil)
        default:
            if event.charactersIgnoringModifiers == " " { return togglePreview() }
            if list?.areReceived == true, !Self.isForTable(event) {
                // Escape stops what is on its way. The rest are the reader's.
                let isEscape = event.charactersIgnoringModifiers == "\u{1B}"
                if isEscape, list?.isDownloadingChosen == true {
                    list?.cancelChosen(nil)
                } else {
                    // Past the scroll view, which would take some for itself.
                    list?.superview?.keyDown(with: event)
                }
                return
            }
            super.keyDown(with: event)
            if list?.areReceived == true { showSelected(event.specialKey) }
        }
    }

    /// All of a Message's are in the reader, so that is what scrolls to the one just moved to.
    private func showSelected(_ key: NSEvent.SpecialKey?) {
        let row = key == .upArrow ? selectedRowIndexes.first : selectedRowIndexes.last
        guard let row, let reader = list?.enclosingScrollView?.documentView else { return }
        reader.scrollToVisible(convert(rect(ofRow: row), to: reader))
    }

    private static func isForTable(_ event: NSEvent) -> Bool {
        [.upArrow, .downArrow, .home, .end].contains(event.specialKey)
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

    /// What is done to the panel. Tests, which never show it, only note that.
    struct Panel {
        /// Whether it is up, and for this table if one is given.
        var isShown: @MainActor (AttachmentsTable?) -> Bool = { table in
            guard QLPreviewPanel.sharedPreviewPanelExists(), let panel = QLPreviewPanel.shared(),
                panel.isVisible
            else { return false }
            return table == nil || panel.dataSource === table
        }
        var show: @MainActor () -> Void = { QLPreviewPanel.shared().makeKeyAndOrderFront(nil) }
        var hide: @MainActor () -> Void = { QLPreviewPanel.shared().orderOut(nil) }
        var reload: @MainActor () -> Void = { QLPreviewPanel.shared().reloadData() }
    }
    var panel = Panel()

    func togglePreview() {
        if panel.isShown(nil) { return panel.hide() }
        showPreview()
    }

    /// Downloads those that aren't here first.
    func showPreview() {
        makePreviews(downloading: true) { [weak self] in
            // One that had to be downloaded may come long after the person has gone on. If it
            // couldn't be had, its line says why.
            guard let self, window?.firstResponder === self, !previews.isEmpty else { return }
            if panel.isShown(self) { panel.reload() } else { panel.show() }
        }
    }

    /// Makes one of each file selected, in place of any being made, then does this. It does nothing
    /// if others have been selected meanwhile.
    private func makePreviews(downloading: Bool, then: @escaping @MainActor () -> Void) {
        previewing?.cancel()
        guard let list else { return }
        let asked = selectedRowIndexes
        let files = asked.filter(list.files.indices.contains).map { list.files[$0] }
        previewing = Task {
            var made: [any QLPreviewItem] = []
            for file in files {
                if !downloading, file.state != .here {
                    made.append(NotHere(file.name))
                } else if let url = await list.copy(file) {
                    made.append(url as NSURL)
                }
                guard !Task.isCancelled, selectedRowIndexes == asked else { return }
            }
            previews = made
            then()
        }
    }

    /// Stands in the panel for a file that isn't here.
    private final class NotHere: NSObject, QLPreviewItem {
        let previewItemURL: URL? = nil
        let previewItemTitle: String?

        init(_ name: String) { previewItemTitle = "\(name) (not downloaded)" }
    }

    /// What is selected has changed, while the panel may be showing it. Moving through the list
    /// downloads nothing.
    func reloadPreview() {
        guard panel.isShown(self) else { return }
        guard !selectedRowIndexes.isEmpty else { return panel.hide() }
        makePreviews(downloading: false) { [weak self] in self?.panel.reload() }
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
