import AppKit
import PosthouseShared

/// The Thread list: the first Mailbox's Inbox in a table with fixed row
/// heights and reused cells, reading rows a page at a time as they scroll
/// into view. It reloads live as mail arrives, keeping the selected Thread
/// selected and the Threads in view where they were.
@MainActor
final class ThreadListViewController: NSViewController, NSTableViewDataSource, NSTableViewDelegate {
    private let list: ThreadList
    private let tableView = ThreadTableView()
    private let scrollView = NSScrollView()
    private let gettingMail = GettingMailView()
    private let noMail = NSTextField(labelWithString: "No Mail")
    /// The Thread at the top of the visible rows, and how far it is scrolled
    /// past, so a reload can keep it there. Nil while scrolled to the top,
    /// where new mail should show.
    private var anchor: (threadID: Uuid, index: Int, offset: CGFloat)?
    /// Selection changes made by a reload, not the person.
    private var isRestoring = false

    init(session: Session) {
        list = ThreadList(session: session)
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func loadView() {
        let column = NSTableColumn(identifier: ThreadRowView.identifier)
        column.resizingMask = .autoresizingMask
        tableView.addTableColumn(column)
        tableView.headerView = nil
        tableView.style = .inset
        tableView.rowHeight = ThreadRowView.height
        tableView.usesAutomaticRowHeights = false
        tableView.intercellSpacing = NSSize(width: 0, height: 2)
        tableView.columnAutoresizingStyle = .uniformColumnAutoresizingStyle
        tableView.allowsEmptySelection = true
        tableView.allowsMultipleSelection = false
        tableView.setAccessibilityLabel("Threads")
        tableView.dataSource = self
        tableView.delegate = self

        scrollView.documentView = tableView
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false
        scrollView.contentView.postsBoundsChangedNotifications = true

        noMail.font = .preferredFont(forTextStyle: .title3)
        noMail.textColor = .tertiaryLabelColor

        let view = NSView()
        for subview in [scrollView, gettingMail, noMail] as [NSView] {
            subview.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(subview)
        }
        NSLayoutConstraint.activate([
            scrollView.topAnchor.constraint(equalTo: view.topAnchor),
            scrollView.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            scrollView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            gettingMail.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            gettingMail.centerYAnchor.constraint(equalTo: view.centerYAnchor),
            noMail.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            noMail.centerYAnchor.constraint(equalTo: view.centerYAnchor),
        ])
        self.view = view

        NotificationCenter.default.addObserver(
            self, selector: #selector(scrolled(_:)), name: NSView.boundsDidChangeNotification,
            object: scrollView.contentView)
        // "Today" moves on at midnight, so the dates are written again.
        NotificationCenter.default.addObserver(
            self, selector: #selector(dayChanged(_:)), name: .NSCalendarDayChanged, object: nil)

        list.onReload = { [weak self] in self?.listReloaded() }
        listReloaded()
    }

    // MARK: - Reloading

    private func listReloaded() {
        let anchor = anchor
        isRestoring = true
        defer { isRestoring = false }
        tableView.reloadData()

        if let index = list.selectedIndex {
            tableView.selectRowIndexes([index], byExtendingSelection: false)
        } else {
            tableView.deselectAll(nil)
        }
        if let anchor, let index = list.index(of: anchor.threadID, near: anchor.index) {
            let clip = scrollView.contentView
            let y = tableView.rect(ofRow: index).minY + anchor.offset
            clip.scroll(to: NSPoint(x: clip.bounds.minX, y: y))
            scrollView.reflectScrolledClipView(clip)
        }
        noteAnchor()

        gettingMail.isHidden = !list.isGettingMail
        scrollView.isHidden = list.isGettingMail
        noMail.isHidden = list.isGettingMail || list.count > 0
    }

    @objc private func scrolled(_ notification: Notification) {
        noteAnchor()
    }

    @objc private func dayChanged(_ notification: Notification) {
        let visible = tableView.rows(in: tableView.visibleRect)
        guard visible.length > 0 else { return }
        tableView.reloadData(
            forRowIndexes: IndexSet(integersIn: visible.location..<NSMaxRange(visible)),
            columnIndexes: [0])
    }

    private func noteAnchor() {
        let clip = scrollView.contentView
        let top = clip.bounds.minY + clip.contentInsets.top
        let index = tableView.row(at: NSPoint(x: 0, y: top))
        guard clip.bounds.minY > -clip.contentInsets.top + 1, index >= 0,
            let row = list.row(at: index)
        else {
            anchor = nil
            return
        }
        anchor = (row.threadId, index, clip.bounds.minY - tableView.rect(ofRow: index).minY)
    }

    // MARK: - Table

    func numberOfRows(in tableView: NSTableView) -> Int {
        list.count
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int)
        -> NSView?
    {
        let cell =
            tableView.makeView(withIdentifier: ThreadRowView.identifier, owner: self)
            as? ThreadRowView ?? ThreadRowView()
        cell.show(
            list.row(at: row).map { ThreadRowText($0, primaryAddress: list.primaryAddress) })
        return cell
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        guard !isRestoring else { return }
        let row = tableView.selectedRow
        list.select(index: row >= 0 ? row : nil)
    }
}

/// The table, with `j` and `k` moving down and up as the arrow keys do.
@MainActor
final class ThreadTableView: NSTableView {
    override func keyDown(with event: NSEvent) {
        let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            .subtracting([.capsLock, .numericPad, .function])
        switch (event.charactersIgnoringModifiers, modifiers.isEmpty) {
        case ("j", true): move(by: 1)
        case ("k", true): move(by: -1)
        default: super.keyDown(with: event)
        }
    }

    private func move(by step: Int) {
        guard numberOfRows > 0 else { return }
        let row =
            selectedRow < 0
            ? (step > 0 ? 0 : numberOfRows - 1)
            : min(max(selectedRow + step, 0), numberOfRows - 1)
        selectRowIndexes([row], byExtendingSelection: false)
        scrollRowToVisible(row)
    }
}

/// "Getting your mail…" with a spinner, while the first sync runs.
@MainActor
final class GettingMailView: NSStackView {
    init() {
        let spinner = NSProgressIndicator()
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.isDisplayedWhenStopped = false
        spinner.startAnimation(nil)
        let label = NSTextField(labelWithString: "Getting your mail…")
        label.textColor = .secondaryLabelColor
        super.init(frame: .zero)
        orientation = .vertical
        spacing = 10
        addArrangedSubview(spinner)
        addArrangedSubview(label)
        setAccessibilityElement(true)
        setAccessibilityRole(.progressIndicator)
        setAccessibilityLabel("Getting your mail")
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}
