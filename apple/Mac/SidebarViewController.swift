import AppKit
import PosthouseShared
import SwiftUI

/// The sidebar: each Mailbox, headed by its primary address, with its
/// Labels in a source list, one with a slash in its name nested under
/// another, and the sync status at its foot. Picking a Label shows its View
/// in the Thread list. A menu on each row makes, renames and deletes Labels,
/// and a button at the foot makes one.
@MainActor
final class SidebarViewController: NSViewController, NSOutlineViewDataSource,
    NSOutlineViewDelegate, NSMenuDelegate
{
    /// A Label that a person made, to rename or delete.
    struct OwnLabel {
        let mailboxID: Uuid
        let label: MailLabel
        /// How many Labels are nested under it.
        let nested: Int
    }

    /// Asks for a new Label in this Mailbox, nested under the one of this name if one is given.
    var onNewLabel: (_ mailboxID: Uuid, _ parent: String?) -> Void = { _, _ in }
    var onRename: (OwnLabel) -> Void = { _ in }
    var onDelete: (OwnLabel) -> Void = { _ in }
    let newLabelButton = NSButton()
    let outlineView = NSOutlineView()
    private let sidebar: Sidebar
    private let list: ThreadList
    private let session: Session
    /// The rows, rebuilt on each reload. Items are objects, as the outline
    /// view keeps them by identity.
    private var mailboxItems: [MailboxItem] = []
    /// Selection and expansion changes made here, not by the person.
    private var isRestoring = false
    /// The rows the person has collapsed, by `SidebarItem.key`, kept through reloads.
    private var collapsed: Set<String> = []
    /// A Label just made, to bring into view once it is listed.
    private var revealing: Uuid?
    /// How many times the rows were rebuilt after a change.
    private(set) var reloads = 0

    init(session: Session, list: ThreadList) {
        self.session = session
        self.list = list
        sidebar = Sidebar(session: session)
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func loadView() {
        let column = NSTableColumn(identifier: LabelCell.identifier)
        outlineView.addTableColumn(column)
        outlineView.outlineTableColumn = column
        outlineView.headerView = nil
        outlineView.style = .sourceList
        outlineView.floatsGroupRows = false
        outlineView.rowSizeStyle = .default
        outlineView.allowsEmptySelection = true
        outlineView.setAccessibilityLabel("Mailboxes")
        outlineView.dataSource = self
        outlineView.delegate = self
        let menu = NSMenu()
        menu.delegate = self
        outlineView.menu = menu

        newLabelButton.image = NSImage(
            systemSymbolName: "plus", accessibilityDescription: "New Label")
        newLabelButton.isBordered = false
        newLabelButton.contentTintColor = .secondaryLabelColor
        newLabelButton.toolTip = "New Label"
        newLabelButton.target = self
        newLabelButton.action = #selector(newLabelInShownMailbox)

        let scrollView = NSScrollView()
        scrollView.documentView = outlineView
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false

        let footer = NSHostingView(rootView: SyncStatusFooter(session: session))
        let view = NSView()
        for subview in [scrollView, footer, newLabelButton] as [NSView] {
            subview.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(subview)
        }
        NSLayoutConstraint.activate([
            scrollView.topAnchor.constraint(equalTo: view.topAnchor),
            scrollView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            scrollView.bottomAnchor.constraint(equalTo: footer.topAnchor),
            footer.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            footer.trailingAnchor.constraint(equalTo: newLabelButton.leadingAnchor),
            newLabelButton.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -10),
            newLabelButton.centerYAnchor.constraint(equalTo: footer.centerYAnchor),
            newLabelButton.widthAnchor.constraint(equalToConstant: 24),
            newLabelButton.heightAnchor.constraint(equalToConstant: 24),
            footer.bottomAnchor.constraint(equalTo: view.bottomAnchor),
        ])
        self.view = view

        sidebar.onReload = { [weak self] in
            self?.reloads += 1
            self?.reload()
        }
        list.onViewChange = { [weak self] in self?.selectShownView() }
        reload()
    }

    // MARK: - Reloading

    private func reload() {
        mailboxItems = sidebar.sections.map { section in
            let mailboxID = section.mailbox.id
            return MailboxItem(
                id: mailboxID, title: section.title,
                labels: section.labels.map { LabelItem($0, in: mailboxID) })
        }
        if let revealing {
            for item in mailboxItems {
                guard let path = item.path(to: revealing) else { continue }
                collapsed.subtract(path.map(\.key))
            }
        }
        isRestoring = true
        outlineView.reloadData()
        mailboxItems.forEach(expand)
        isRestoring = false
        selectShownView()
        if let revealing, let item = allLabels.first(where: { $0.node.label?.id == revealing }) {
            outlineView.scrollRowToVisible(outlineView.row(forItem: item))
            self.revealing = nil
        }
    }

    /// Expands the row, and those under it, but for any the person has collapsed.
    private func expand(_ item: SidebarItem) {
        guard !item.labels.isEmpty else { return }
        if !collapsed.contains(item.key) { outlineView.expandItem(item) }
        item.labels.forEach(expand)
    }

    /// Brings a Label just made into view, though what it is nested under is collapsed.
    func reveal(_ labelID: Uuid) {
        revealing = labelID
        reload()
    }

    private var allLabels: some Sequence<LabelItem> {
        mailboxItems.lazy.flatMap(\.allLabels)
    }

    /// The Label whose View is on show, if a person made it.
    var shownOwnLabel: OwnLabel? {
        allLabels.first { $0.view == list.view }.flatMap(ownLabel)
    }

    /// The names of the Labels a person made in the Mailbox on show.
    var shownOwnNames: [String] {
        allLabels.filter { $0.mailboxID == list.view?.mailboxId }
            .compactMap { ownLabel($0)?.label.name }
    }

    private func ownLabel(_ item: LabelItem) -> OwnLabel? {
        guard let label = item.node.label, label.role == nil else { return nil }
        let nested = item.allLabels.count { $0.node.label != nil }
        return OwnLabel(mailboxID: item.mailboxID, label: label, nested: nested)
    }

    /// Selects the row of the View the Thread list shows.
    private func selectShownView() {
        let item = allLabels.first { $0.view == self.list.view }
        let row = item.map(outlineView.row(forItem:)) ?? -1
        guard row != outlineView.selectedRow else { return }
        isRestoring = true
        if row >= 0 {
            outlineView.selectRowIndexes([row], byExtendingSelection: false)
        } else {
            outlineView.deselectAll(nil)
        }
        isRestoring = false
    }

    // MARK: - Outline

    func outlineView(_ outlineView: NSOutlineView, numberOfChildrenOfItem item: Any?) -> Int {
        guard let item else { return mailboxItems.count }
        return (item as? SidebarItem)?.labels.count ?? 0
    }

    func outlineView(_ outlineView: NSOutlineView, child index: Int, ofItem item: Any?) -> Any {
        (item as? SidebarItem)?.labels[index] ?? mailboxItems[index]
    }

    func outlineView(_ outlineView: NSOutlineView, isItemExpandable item: Any) -> Bool {
        item is MailboxItem || (item as? SidebarItem)?.labels.isEmpty == false
    }

    func outlineView(_ outlineView: NSOutlineView, isGroupItem item: Any) -> Bool {
        item is MailboxItem
    }

    func outlineView(_ outlineView: NSOutlineView, shouldSelectItem item: Any) -> Bool {
        (item as? LabelItem)?.view != nil
    }

    func outlineView(
        _ outlineView: NSOutlineView, viewFor tableColumn: NSTableColumn?, item: Any
    ) -> NSView? {
        switch item {
        case let mailbox as MailboxItem:
            let cell =
                outlineView.makeView(withIdentifier: HeaderCell.identifier, owner: self)
                as? HeaderCell ?? HeaderCell()
            cell.textField?.stringValue = mailbox.title
            return cell
        case let label as LabelItem:
            let cell =
                outlineView.makeView(withIdentifier: LabelCell.identifier, owner: self)
                as? LabelCell ?? LabelCell()
            cell.show(label.node)
            return cell
        default:
            return nil
        }
    }

    func outlineViewSelectionDidChange(_ notification: Notification) {
        guard !isRestoring else { return }
        let item = outlineView.item(atRow: outlineView.selectedRow) as? LabelItem
        guard let view = item?.view else {
            // Nothing selected, as after a ⌘-click: the list still shows its
            // View, so the sidebar says so.
            selectShownView()
            return
        }
        list.show(view)
    }

    func outlineViewItemDidCollapse(_ notification: Notification) {
        guard !isRestoring, let item = notification.userInfo?["NSObject"] as? SidebarItem
        else { return }
        collapsed.insert(item.key)
    }

    func outlineViewItemDidExpand(_ notification: Notification) {
        guard !isRestoring, let item = notification.userInfo?["NSObject"] as? SidebarItem
        else { return }
        collapsed.remove(item.key)
        // Those under it were out of sight, and AppKit has forgotten which were expanded.
        isRestoring = true
        item.labels.forEach(expand)
        isRestoring = false
        selectShownView()
    }

    // MARK: - Changing Labels

    @objc private func newLabelInShownMailbox() {
        guard let mailboxID = list.view?.mailboxId else { return }
        onNewLabel(mailboxID, nil)
    }

    /// The row's menu. Away from any row, it is for the Mailbox on show.
    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        fill(menu, forRow: outlineView.clickedRow)
    }

    /// Offers what can be done to the row's Label. A System label can be neither renamed nor
    /// deleted, and nor can a name that no Label has.
    func fill(_ menu: NSMenu, forRow row: Int) {
        let item = outlineView.item(atRow: row) as? SidebarItem
        guard session.takesChanges, let mailboxID = item?.mailboxID ?? list.view?.mailboxId else {
            return
        }
        menu.addItem(
            MenuItem("New Label…") { [weak self] in self?.onNewLabel(mailboxID, nil) })
        guard let label = item as? LabelItem, label.node.label?.role == nil else { return }
        let path = label.node.path
        menu.addItem(
            MenuItem("New Label Under “\(label.node.name)”…") { [weak self] in
                self?.onNewLabel(mailboxID, path)
            })
        guard let own = ownLabel(label) else { return }
        menu.addItem(.separator())
        menu.addItem(MenuItem("Rename Label…") { [weak self] in self?.onRename(own) })
        menu.addItem(MenuItem("Delete Label…") { [weak self] in self?.onDelete(own) })
    }
}

/// A menu item that does what it holds.
@MainActor
private final class MenuItem: NSMenuItem {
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

/// A row, and those under it.
private class SidebarItem {
    let mailboxID: Uuid
    /// What it is known by from one reload to the next.
    let key: String
    let labels: [LabelItem]

    init(mailboxID: Uuid, key: String, labels: [LabelItem]) {
        self.mailboxID = mailboxID
        self.key = key
        self.labels = labels
    }

    /// Every row below it, in order.
    var allLabels: [LabelItem] { labels.flatMap { [$0] + $0.allLabels } }

    /// The rows from this one down to the Label's, that one left out, if it is under here.
    func path(to labelID: Uuid) -> [SidebarItem]? {
        for item in labels {
            if item.node.label?.id == labelID { return [self] }
            if let path = item.path(to: labelID) { return [self] + path }
        }
        return nil
    }
}

private final class MailboxItem: SidebarItem {
    let title: String

    init(id: Uuid, title: String, labels: [LabelItem]) {
        self.title = title
        super.init(mailboxID: id, key: id.uuidString, labels: labels)
    }
}

private final class LabelItem: SidebarItem {
    let node: LabelNode
    /// Nil for a name that no Label has.
    let view: MailView?

    init(_ node: LabelNode, in mailboxID: Uuid) {
        self.node = node
        view = node.label.map { MailView(mailboxId: mailboxID, labelId: $0.id) }
        super.init(
            mailboxID: mailboxID,
            // By its ID, so one stays as it is when it is renamed.
            key: node.label?.id.uuidString ?? "\(mailboxID)/\(node.path.lowercased())",
            labels: node.children.map { LabelItem($0, in: mailboxID) })
    }
}

/// A Mailbox's heading: its primary address.
@MainActor
private final class HeaderCell: NSTableCellView {
    static let identifier = NSUserInterfaceItemIdentifier("Mailbox")

    init() {
        super.init(frame: .zero)
        identifier = Self.identifier
        let text = NSTextField(labelWithString: "")
        text.lineBreakMode = .byTruncatingMiddle
        text.translatesAutoresizingMaskIntoConstraints = false
        addSubview(text)
        textField = text
        NSLayoutConstraint.activate([
            text.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            text.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),
            text.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}

/// A Label: its symbol, and its name without what it is nested under.
@MainActor
final class LabelCell: NSTableCellView {
    static let identifier = NSUserInterfaceItemIdentifier("Label")

    init() {
        super.init(frame: .zero)
        identifier = Self.identifier
        let icon = NSImageView()
        let text = NSTextField(labelWithString: "")
        text.lineBreakMode = .byTruncatingTail
        for subview in [icon, text] as [NSView] {
            subview.translatesAutoresizingMaskIntoConstraints = false
            addSubview(subview)
        }
        imageView = icon
        textField = text
        NSLayoutConstraint.activate([
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 18),
            text.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            text.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),
            text.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    func show(_ node: LabelNode) {
        textField?.stringValue = node.name
        // A name no Label has can't be picked, and looks it.
        textField?.textColor = node.label == nil ? .secondaryLabelColor : .labelColor
        toolTip = node.path
        imageView?.image = node.label.flatMap {
            NSImage(systemSymbolName: Self.symbol(for: $0.role), accessibilityDescription: nil)
        }
    }

    private static func symbol(for role: LabelRole?) -> String {
        switch role {
        case .inbox: "tray"
        case .archive: "archivebox"
        case .sent: "paperplane"
        case .drafts: "doc"
        case .junk: "xmark.bin"
        case .trash: "trash"
        case nil: "tag"
        }
    }
}

/// One quiet line saying what syncing is doing. Never an alert.
struct SyncStatusFooter: View {
    let session: Session

    var body: some View {
        HStack(spacing: 6) {
            icon
                .frame(width: 14, height: 14)
            // The label changes with the clock as well as the status, so it
            // redraws when a retry comes within a minute and turns to "soon".
            // Each retry time gets a timeline of its own, since a new
            // schedule isn't promised to replace one already running.
            TimelineView(.explicit(labelChanges)) { context in
                // The redraw's own date, or the clock if that is later, so
                // a redraw that runs early still sees the time it is for.
                let label = session.status.label(now: max(context.date, .now))
                Text(label)
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .contentTransition(.opacity)
                    .animation(.default, value: label)
            }
            .id(labelChanges)
            Spacer(minLength: 0)
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .help(help)
        .accessibilityElement(children: .combine)
        .animation(.default, value: session.status)
    }

    /// When the label would read differently with no new status: a retry's
    /// time gives way to "soon" a minute before it.
    private var labelChanges: [Date] {
        guard case .offline(let retryAt) = session.status else { return [] }
        return [retryAt.addingTimeInterval(-SyncStatus.retrySoonWindow)]
    }

    @ViewBuilder private var icon: some View {
        switch session.status {
        case .idle:
            Image(systemName: "checkmark.circle")
        case .syncing:
            ProgressView().controlSize(.mini)
        case .offline:
            Image(systemName: "wifi.slash")
        case .upgradeRequired:
            Image(systemName: "arrow.down.circle")
        case .failing:
            Image(systemName: "exclamationmark.triangle")
        }
    }

    private var help: String {
        switch session.status {
        case .upgradeRequired:
            "This version of Posthouse is too old for the server."
        default:
            ""
        }
    }
}

