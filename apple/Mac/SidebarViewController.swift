import AppKit
import PosthouseShared
import SwiftUI

/// The sidebar: each Mailbox, headed by its primary address, with its
/// Labels in a source list, and the sync status at its foot. Picking a
/// Label shows its View in the Thread list.
@MainActor
final class SidebarViewController: NSViewController, NSOutlineViewDataSource,
    NSOutlineViewDelegate
{
    let outlineView = NSOutlineView()
    private let sidebar: Sidebar
    private let list: ThreadList
    private let session: Session
    /// The rows, rebuilt on each reload. Items are objects, as the outline
    /// view keeps them by identity.
    private var mailboxItems: [MailboxItem] = []
    /// Selection and expansion changes made here, not by the person.
    private var isRestoring = false
    /// The Mailboxes the person has collapsed, kept through reloads.
    private var collapsed: Set<Uuid> = []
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

        let scrollView = NSScrollView()
        scrollView.documentView = outlineView
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false

        let footer = NSHostingView(rootView: SyncStatusFooter(session: session))
        let view = NSView()
        for subview in [scrollView, footer] as [NSView] {
            subview.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(subview)
        }
        NSLayoutConstraint.activate([
            scrollView.topAnchor.constraint(equalTo: view.topAnchor),
            scrollView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            scrollView.bottomAnchor.constraint(equalTo: footer.topAnchor),
            footer.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            footer.trailingAnchor.constraint(equalTo: view.trailingAnchor),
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
            MailboxItem(
                id: section.mailbox.id,
                title: section.title,
                labels: section.labels.map { label in
                    LabelItem(label: label, view: section.view(of: label))
                })
        }
        isRestoring = true
        outlineView.reloadData()
        for item in mailboxItems where !collapsed.contains(item.id) {
            outlineView.expandItem(item)
        }
        isRestoring = false
        selectShownView()
    }

    /// Selects the row of the View the Thread list shows.
    private func selectShownView() {
        let item = mailboxItems.lazy.flatMap(\.labels).first { $0.view == self.list.view }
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
        switch item {
        case nil: mailboxItems.count
        case let mailbox as MailboxItem: mailbox.labels.count
        default: 0
        }
    }

    func outlineView(_ outlineView: NSOutlineView, child index: Int, ofItem item: Any?) -> Any {
        switch item {
        case let mailbox as MailboxItem: mailbox.labels[index]
        default: mailboxItems[index]
        }
    }

    func outlineView(_ outlineView: NSOutlineView, isItemExpandable item: Any) -> Bool {
        item is MailboxItem
    }

    func outlineView(_ outlineView: NSOutlineView, isGroupItem item: Any) -> Bool {
        item is MailboxItem
    }

    func outlineView(_ outlineView: NSOutlineView, shouldSelectItem item: Any) -> Bool {
        item is LabelItem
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
            cell.show(label.label)
            return cell
        default:
            return nil
        }
    }

    func outlineViewSelectionDidChange(_ notification: Notification) {
        guard !isRestoring else { return }
        guard let item = outlineView.item(atRow: outlineView.selectedRow) as? LabelItem else {
            // Nothing selected, as after a ⌘-click: the list still shows its
            // View, so the sidebar says so.
            selectShownView()
            return
        }
        list.show(item.view)
    }

    func outlineViewItemDidCollapse(_ notification: Notification) {
        guard !isRestoring, let item = notification.userInfo?["NSObject"] as? MailboxItem
        else { return }
        collapsed.insert(item.id)
    }

    func outlineViewItemDidExpand(_ notification: Notification) {
        guard !isRestoring, let item = notification.userInfo?["NSObject"] as? MailboxItem
        else { return }
        collapsed.remove(item.id)
    }
}

private final class MailboxItem {
    let id: Uuid
    let title: String
    let labels: [LabelItem]

    init(id: Uuid, title: String, labels: [LabelItem]) {
        self.id = id
        self.title = title
        self.labels = labels
    }
}

private final class LabelItem {
    let label: MailLabel
    let view: MailView

    init(label: MailLabel, view: MailView) {
        self.label = label
        self.view = view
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

/// A Label: its symbol and name.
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

    func show(_ label: MailLabel) {
        textField?.stringValue = label.name
        imageView?.image = NSImage(
            systemSymbolName: Self.symbol(for: label.role), accessibilityDescription: nil)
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

