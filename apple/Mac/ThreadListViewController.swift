import AppKit
import PosthouseShared
import SwiftUI

/// The Thread list: the View picked in the sidebar, or the first Mailbox's
/// Inbox, in a table with fixed row
/// heights and reused cells, reading rows a page at a time as they scroll
/// into view. It reloads live as mail arrives, keeping the selected Thread
/// selected and the Threads in view where they were.
@MainActor
final class ThreadListViewController: NSViewController, NSTableViewDataSource, NSTableViewDelegate {
    let list: ThreadList
    let tableView = ThreadTableView()
    let scrollView = NSScrollView()
    private let gettingMail = GettingMailView()
    private let noMail = NSTextField(labelWithString: "")
    /// The Threads in view, so a reload can keep them there. Nil while
    /// scrolled to the top, where new mail should show.
    private var anchor: ScrollAnchor?
    /// Selection changes made by a reload, not the person.
    private var isRestoring = false
    private var dateObservers: [any NSObjectProtocol] = []
    private var hasAppeared = false
    /// The View the table last showed, so a new one opens at its top.
    private var shownView: MailView?
    /// Opens a Thread in the reader: a click, Return or Space on its row.
    var onOpen: ((_ view: MailView, _ threadID: Uuid, _ role: LabelRole?) -> Void)?
    /// Opens the draft of the selected Thread to be written, in the Drafts View: a double-click or
    /// Return on its row.
    var onEditDraft: ((_ messageID: Uuid, _ mailboxID: Uuid) -> Void)?
    /// Opens the draft of a message that wasn't sent, given which change that was.
    var onOpenUnsent: (Int64) -> Void = { _ in }
    /// Called when the selected Thread, or what it shows, may have changed.
    var onChange: () -> Void = {}
    /// Says which changes were given up, below the list.
    private let notices: NoticeView

    init(session: Session, list: ThreadList) {
        self.list = list
        let opener = Opener()
        notices = NoticeView(DroppedActionsView(session: session) { opener.open($0) })
        super.init(nibName: nil, bundle: nil)
        opener.open = { [weak self] in self?.onOpenUnsent($0) }
    }

    /// Reaches the controller from what it is made with.
    @MainActor
    private final class Opener {
        var open: (Int64) -> Void = { _ in }
    }

    convenience init(session: Session) {
        self.init(session: session, list: ThreadList(session: session))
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
        tableView.target = self
        tableView.action = #selector(clicked)
        tableView.doubleAction = #selector(doubleClicked)
        tableView.onOpen = { [weak self] in self?.openSelected() }
        tableView.onReturn = { [weak self] in
            if self?.editSelectedDraft() != true { self?.openSelected() }
        }

        scrollView.documentView = tableView
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false
        scrollView.contentView.postsBoundsChangedNotifications = true

        noMail.font = .preferredFont(forTextStyle: .title3)
        noMail.textColor = .tertiaryLabelColor

        let view = NSView()
        for subview in [scrollView, gettingMail, noMail, notices] as [NSView] {
            subview.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(subview)
        }
        NSLayoutConstraint.activate([
            scrollView.topAnchor.constraint(equalTo: view.topAnchor),
            scrollView.bottomAnchor.constraint(equalTo: notices.topAnchor),
            notices.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            notices.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            notices.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            scrollView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            gettingMail.centerXAnchor.constraint(equalTo: scrollView.centerXAnchor),
            gettingMail.centerYAnchor.constraint(equalTo: scrollView.centerYAnchor),
            noMail.centerXAnchor.constraint(equalTo: scrollView.centerXAnchor),
            noMail.centerYAnchor.constraint(equalTo: scrollView.centerYAnchor),
        ])
        self.view = view

        NotificationCenter.default.addObserver(
            self, selector: #selector(scrolled(_:)), name: NSView.boundsDidChangeNotification,
            object: scrollView.contentView)
        // "Today" moves on at midnight, and the time zone can change, so the
        // dates are written again. The notifications can come on any thread,
        // so they are heard on the main one.
        dateObservers = [Notification.Name.NSCalendarDayChanged, .NSSystemTimeZoneDidChange].map {
            NotificationCenter.default.addObserver(forName: $0, object: nil, queue: .main) {
                [weak self] _ in
                MainActor.assumeIsolated { self?.datesChanged() }
            }
        }

        list.onReload = { [weak self] in self?.listReloaded() }
        listReloaded()
    }

    isolated deinit {
        dateObservers.forEach(NotificationCenter.default.removeObserver)
    }

    /// The list takes the keyboard when the window first shows, so `j`, `k`
    /// and the arrows work at once.
    override func viewDidAppear() {
        super.viewDidAppear()
        guard !hasAppeared else { return }
        hasAppeared = true
        view.window?.makeFirstResponder(tableView)
    }

    // MARK: - Reloading

    private func listReloaded() {
        // Another View has nothing to hold still, and opens at its top.
        if list.view != shownView {
            shownView = list.view
            anchor = nil
            let clip = scrollView.contentView
            clip.scroll(to: NSPoint(x: clip.bounds.minX, y: -clip.contentInsets.top))
            scrollView.reflectScrolledClipView(clip)
        }
        let anchor = anchor
        isRestoring = true
        defer { isRestoring = false }
        tableView.reloadData()

        if let index = list.selectedIndex {
            tableView.selectRowIndexes([index], byExtendingSelection: false)
        } else {
            tableView.deselectAll(nil)
        }
        // The Threads in view move together by the rows added or removed
        // above them, so the list scrolls by as much and they hold still.
        if let anchor, let shift = list.shift(of: anchor.threadIDs, from: anchor.firstIndex) {
            // Worked out from the row height rather than asked of the table,
            // which has no rect for a row above the first, as when the top
            // one in view has left; and never above the top.
            let clip = scrollView.contentView
            let pitch = tableView.rowHeight + tableView.intercellSpacing.height
            let row = CGFloat(anchor.firstIndex + shift)
            let y = tableView.rect(ofRow: 0).minY + row * pitch + anchor.offset
            clip.scroll(to: NSPoint(x: clip.bounds.minX, y: max(y, -clip.contentInsets.top)))
            scrollView.reflectScrolledClipView(clip)
        }
        noteAnchor()

        gettingMail.isHidden = !list.isGettingMail
        scrollView.isHidden = list.isGettingMail
        noMail.stringValue = list.emptyText
        noMail.isHidden = list.isGettingMail || list.count > 0
        onChange()
    }

    @objc private func scrolled(_ notification: Notification) {
        noteAnchor()
    }

    private func datesChanged() {
        let visible = tableView.rows(in: tableView.visibleRect)
        guard visible.length > 0 else { return }
        tableView.reloadData(
            forRowIndexes: IndexSet(integersIn: visible.location..<NSMaxRange(visible)),
            columnIndexes: [0])
    }

    private func noteAnchor() {
        let clip = scrollView.contentView
        let visible = tableView.rows(in: clip.bounds)
        guard clip.bounds.minY > -clip.contentInsets.top + 1, visible.length > 0 else {
            anchor = nil
            return
        }
        let first = visible.location
        // Rows in order from the top one, up to any whose page came back
        // short, since `shift` counts each from `firstIndex`.
        var threadIDs: [Uuid] = []
        for index in first..<NSMaxRange(visible) {
            guard let row = list.row(at: index) else { break }
            threadIDs.append(row.threadId)
        }
        anchor = ScrollAnchor(
            threadIDs: threadIDs,
            firstIndex: first,
            offset: clip.bounds.minY - tableView.rect(ofRow: first).minY)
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
            list.row(at: row).map {
                ThreadRowText(
                    $0, primaryAddress: list.primaryAddress,
                    isInDrafts: list.labelRole == .drafts)
            })
        return cell
    }

    // MARK: - Opening

    @objc private func clicked() {
        guard tableView.clickedRow >= 0, tableView.clickedRow == tableView.selectedRow else {
            return
        }
        openSelected()
    }

    /// The first click has opened it in the reader, which a draft's window then covers.
    @objc private func doubleClicked() {
        guard tableView.clickedRow >= 0, tableView.clickedRow == tableView.selectedRow else {
            return
        }
        editSelectedDraft()
    }

    /// Opens the selected Thread's draft to be written, and returns whether it has one.
    @discardableResult
    func editSelectedDraft() -> Bool {
        guard let view = list.view, let draft = list.selectedDraftID else { return false }
        onEditDraft?(draft, view.mailboxId)
        return true
    }

    /// Opens the selected Thread in the reader.
    func openSelected() {
        guard let view = list.view, let threadID = list.selectedThreadID else { return }
        onOpen?(view, threadID, list.labelRole)
    }

    /// Selects the Thread at `row`, and brings it into view.
    func select(row: Int) {
        tableView.selectRowIndexes([row], byExtendingSelection: false)
        tableView.scrollRowToVisible(row)
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        guard !isRestoring else { return }
        let row = tableView.selectedRow
        list.select(index: row >= 0 ? row : nil)
        // A row whose page came back short can't be selected.
        if row >= 0 && list.selectedIndex == nil {
            isRestoring = true
            tableView.deselectAll(nil)
            isRestoring = false
        }
        onChange()
    }
}

/// The Threads in view, from the top one down, and how far the top one is
/// scrolled past.
struct ScrollAnchor {
    var threadIDs: [Uuid]
    var firstIndex: Int
    var offset: CGFloat
}

/// The table, with `j` and `k` moving down and up as the arrow keys do, Return or Space opening the
/// selected Thread, or Return a draft to be written, `e` archiving it, `#` deleting it, `!` marking
/// its Message as Junk, `l` choosing a Label for it, `u` and `s` marking it, `r` and `a`
/// replying to it, and `f` forwarding it.
@MainActor
final class ThreadTableView: NSTableView, ChangesMail {
    var onMark: (MarkedFlag) -> Void = { _ in }
    var onArchive: () -> Void = {}
    var onDelete: () -> Void = {}
    var onJunk: () -> Void = {}
    var onLabel: () -> Void = {}
    var onAnswer: (Answer) -> Void = { _ in }
    var onOpen: () -> Void = {}
    var onReturn: () -> Void = {}

    override func keyDown(with event: NSEvent) {
        let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            .subtracting([.capsLock, .numericPad, .function])
        // Lowercased, since Caps Lock makes the j key "J". Enter on the
        // keypad is "\u{3}".
        switch (event.charactersIgnoringModifiers?.lowercased(), modifiers.isEmpty) {
        case ("j", true): move(by: 1)
        case ("k", true): move(by: -1)
        case ("\r", true), ("\u{3}", true): onReturn()
        case (" ", true): onOpen()
        case _ where tookMailKey(event): break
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

/// A SwiftUI notice as tall as its text needs at the width it is given, and of no height while it
/// is empty. A hosting view's own size is for text that never wraps.
@MainActor
final class NoticeView: NSView {
    private lazy var height = heightAnchor.constraint(equalToConstant: 0)

    init(_ notice: some View) {
        super.init(frame: .zero)
        let sized = VStack(spacing: 0) { notice }
            .frame(maxWidth: .infinity)
            .fixedSize(horizontal: false, vertical: true)
            .onGeometryChange(for: CGFloat.self) {
                $0.size.height
            } action: { [weak self] in
                self?.height.constant = $0
            }
        let hosting = NSHostingView(rootView: sized)
        hosting.sizingOptions = []
        hosting.translatesAutoresizingMaskIntoConstraints = false
        addSubview(hosting)
        NSLayoutConstraint.activate([
            height,
            hosting.topAnchor.constraint(equalTo: topAnchor),
            hosting.bottomAnchor.constraint(equalTo: bottomAnchor),
            hosting.leadingAnchor.constraint(equalTo: leadingAnchor),
            hosting.trailingAnchor.constraint(equalTo: trailingAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}
