import AppKit
import Observation
import PosthouseShared

/// The signed-in window: the sidebar, the Thread list and the reader, in an
/// `NSSplitViewController` whose pane sizes and collapsed sidebar are
/// remembered.
@MainActor
final class MainWindowController: NSWindowController, NSToolbarDelegate, NSMenuItemValidation,
    NSToolbarItemValidation
{
    let sidebarController: SidebarViewController
    let listController: ThreadListViewController
    let readerController: ReaderViewController
    private let session: Session
    /// Up now, saying that a change couldn't be kept.
    private(set) var failure: NSAlert?
    /// Shows an alert on the window until it is closed. Tests, whose windows never show, only note
    /// it.
    var present: (NSAlert, NSWindow, _ closed: @escaping () -> Void) -> Void = {
        alert, window, closed in
        alert.beginSheetModal(for: window) { _ in closed() }
    }

    /// The event under way, which a test gives.
    var currentEvent: () -> NSEvent? = { NSApplication.shared.currentEvent }

    init(session: Session) {
        self.session = session
        let split = NSSplitViewController()
        split.splitView.isVertical = true
        split.splitView.dividerStyle = .thin
        split.splitView.autosaveName = "Main"

        // One list, shown by the Thread list and picked from the sidebar.
        let threadList = ThreadList(session: session)
        sidebarController = SidebarViewController(session: session, list: threadList)
        listController = ThreadListViewController(session: session, list: threadList)
        let sidebar = NSSplitViewItem(sidebarWithViewController: sidebarController)
        sidebar.minimumThickness = 180
        sidebar.maximumThickness = 320
        sidebar.canCollapse = true

        // The reader shows the Thread opened from the list until another is, even after it leaves
        // the View, unless it was archived here.
        readerController = ReaderViewController(session: session, reader: Reader(session: session))
        listController.onOpen = { [readerController] mailboxID, threadID in
            readerController.reader.open(mailboxID: mailboxID, threadID: threadID)
        }
        let list = NSSplitViewItem(contentListWithViewController: listController)
        list.minimumThickness = 280
        let reader = NSSplitViewItem(viewController: readerController)
        reader.minimumThickness = 360

        split.splitViewItems = [sidebar, list, reader]

        let window = MailWindow(contentViewController: split)
        window.takesChanges = { [weak session] in session?.takesChanges ?? false }
        window.styleMask = [
            .titled, .closable, .miniaturizable, .resizable, .fullSizeContentView,
        ]
        window.title = Posthouse.name
        window.titleVisibility = .hidden
        window.toolbarStyle = .unified
        window.setContentSize(NSSize(width: 1100, height: 720))
        window.minSize = NSSize(width: 860, height: 480)
        super.init(window: window)

        let toolbar = NSToolbar(identifier: "Main")
        toolbar.delegate = self
        toolbar.displayMode = .iconOnly
        window.toolbar = toolbar

        window.center()
        window.setFrameAutosaveName("Main")

        // Tab moves from the sidebar to the Thread list, then to the reader
        // once it shows a Thread.
        _ = sidebarController.view
        _ = listController.view
        _ = readerController.view
        window.autorecalculatesKeyViewLoop = false
        sidebarController.outlineView.nextKeyView = listController.tableView
        listController.tableView.nextKeyView = readerController.documentView
        readerController.nextKeyViewAfterReader = sidebarController.outlineView

        for pane in [listController.tableView, readerController.documentView] as [any ChangesMail] {
            pane.onMark = { [weak self] flag in self?.mark(flag, set: nil) }
            pane.onArchive = { [weak self] in self?.archiveThread(nil) }
        }
        listController.onChange = { [weak self] in self?.showMarks() }
        readerController.onChange = { [weak self] in self?.showMarks() }
        session.actions.onFailure = { [weak self] in
            self?.sayChangeFailed()
            self?.showMarks()
        }
        watchSignOut()
        showMarks()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    // MARK: - Archiving and marking mail

    /// The Thread the commands act on: the reader's while the keyboard is there, or the one
    /// selected in the list. With none selected, the reader's all the same.
    private var target: (mailboxID: Uuid, threadID: Uuid, shows: (MarkedFlag) -> Bool)? {
        let reader = readerController.reader
        let list = listController.list
        if !readerHasKeyboard, list.selectedThreadID != nil {
            // None for the moment while a sync moves its row, rather than another Thread.
            guard let mailboxID = list.view?.mailboxId, let row = list.selectedRow else {
                return nil
            }
            return (mailboxID, row.threadId, row.shows)
        }
        guard let shown = reader.shown, !reader.messages.isEmpty else { return nil }
        return (shown.mailboxID, shown.threadID, reader.messages.shows)
    }

    private var readerHasKeyboard: Bool {
        (window?.firstResponder as? NSView)?.isDescendant(of: readerController.view) ?? false
    }

    /// Archives the Thread, and moves on to the next if that takes it out of the Inbox on show.
    @objc func archiveThread(_ sender: Any?) {
        // Whichever key it is, held down it would go on through the whole Inbox.
        if let event = currentEvent(), event.type == .keyDown, event.isARepeat { return }
        guard canArchive, let target else {
            NSSound.beep()
            return
        }
        session.actions.archive(
            mailboxID: target.mailboxID, threadID: target.threadID, undo: window?.undoManager)
        moveOn(from: target.threadID, in: target.mailboxID)
        showMarks()
    }

    /// Selects the Thread next to one that is leaving the Inbox on show, at once, so the next key
    /// acts on that. If the reader showed the one leaving, it opens the next, or empties when there
    /// is none. The keyboard stays in its pane.
    private func moveOn(from threadID: Uuid, in mailboxID: Uuid) {
        let (list, reader) = (listController.list, readerController.reader)
        guard list.labelRole == .inbox, list.view?.mailboxId == mailboxID else { return }
        let wasOpen = reader.shown.map { $0 == (mailboxID, threadID) } ?? false
        guard wasOpen || list.selectedThreadID == threadID else { return }
        let next = list.neighbour(of: threadID) { [actions = session.actions] in
            actions.isLeavingInbox(mailboxID: mailboxID, threadID: $0)
        }
        if let next { listController.select(row: next) }
        guard wasOpen else { return }
        let hadKeyboard = readerHasKeyboard
        if next == nil { reader.close() } else { listController.openSelected() }
        // What had the keyboard may have gone with the Thread, and an empty reader can't have it.
        if hadKeyboard {
            let pane = next == nil ? listController.tableView : readerController.documentView
            window?.makeFirstResponder(pane)
        }
    }

    private var canArchive: Bool {
        guard session.takesChanges, let target else { return false }
        return session.actions.canArchive(
            mailboxID: target.mailboxID, threadID: target.threadID)
    }

    /// Sets or clears the Flag, or switches it when `set` is nil.
    private func mark(_ flag: MarkedFlag, set: Bool?) {
        guard session.takesChanges, let target else {
            NSSound.beep()
            return
        }
        session.actions.mark(
            flag, set: set, mailboxID: target.mailboxID, threadID: target.threadID,
            undo: window?.undoManager)
    }

    /// From a menu or the toolbar, whose item's tag is what its title offered, so it does that
    /// even if the Thread has changed since.
    @objc func markRead(_ sender: Any?) { mark(.read, set: Self.offered(by: sender)) }
    @objc func markStarred(_ sender: Any?) { mark(.starred, set: Self.offered(by: sender)) }

    private static let setTag = 1
    private static let clearTag = 2

    private static func offered(by sender: Any?) -> Bool? {
        let tag = (sender as? NSMenuItem)?.tag ?? (sender as? NSToolbarItem)?.tag
        switch tag {
        case setTag: return true
        case clearTag: return false
        default: return nil
        }
    }

    private static func flag(of action: Selector?) -> MarkedFlag? {
        switch action {
        case #selector(markRead(_:)): .read
        case #selector(markStarred(_:)): .starred
        default: nil
        }
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem.action == #selector(archiveThread(_:)) { return canArchive }
        guard let flag = Self.flag(of: menuItem.action) else { return true }
        let target = target
        let set = target.map { !$0.shows(flag) } ?? true
        menuItem.title = flag.title(set: set)
        menuItem.tag = set ? Self.setTag : Self.clearTag
        return session.takesChanges && target != nil
    }

    func validateToolbarItem(_ item: NSToolbarItem) -> Bool {
        if item.action == #selector(archiveThread(_:)) { return canArchive }
        guard let flag = Self.flag(of: item.action) else { return true }
        let target = target
        let set = target.map { !$0.shows(flag) } ?? true
        let title = flag.title(set: set)
        if item.label != title || item.image == nil {
            item.label = title
            item.toolTip = title
            item.image = NSImage(
                systemSymbolName: flag.symbol(set: set), accessibilityDescription: title)
        }
        item.tag = set ? Self.setTag : Self.clearTag
        return session.takesChanges && target != nil
    }

    /// The toolbar follows the Thread as it changes, not only once the person does something.
    private func showMarks() {
        window?.toolbar?.validateVisibleItems()
    }

    /// The commands go while signing out, and come back if that fails.
    private func watchSignOut() {
        withObservationTracking {
            _ = session.isSigningOut
        } onChange: { [weak self] in
            Task { @MainActor in
                self?.watchSignOut()
                self?.showMarks()
            }
        }
    }

    /// Once for however many changes fail before it is closed.
    private func sayChangeFailed() {
        guard let window, failure == nil else { return }
        let alert = NSAlert()
        alert.messageText = "Posthouse couldn’t save that change"
        alert.informativeText = "Nothing has changed. Try again."
        failure = alert
        present(alert, window) { [weak self] in self?.failure = nil }
    }

    // MARK: - Toolbar

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [
            .toggleSidebar, .sidebarTrackingSeparator, .flexibleSpace, .archive, .markRead,
            .markStarred,
        ]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        toolbarDefaultItemIdentifiers(toolbar)
    }

    func toolbar(
        _ toolbar: NSToolbar, itemForItemIdentifier itemIdentifier: NSToolbarItem.Identifier,
        willBeInsertedIntoToolbar flag: Bool
    ) -> NSToolbarItem? {
        let action: Selector
        switch itemIdentifier {
        case .archive: action = #selector(archiveThread(_:))
        case .markRead: action = #selector(markRead(_:))
        case .markStarred: action = #selector(markStarred(_:))
        default: return nil
        }
        let item = NSToolbarItem(itemIdentifier: itemIdentifier)
        item.isBordered = true
        item.target = self
        item.action = action
        if itemIdentifier == .archive {
            item.label = "Archive"
            item.toolTip = "Archive"
            item.image = NSImage(
                systemSymbolName: "archivebox", accessibilityDescription: "Archive")
        }
        item.isEnabled = validateToolbarItem(item)
        return item
    }
}

/// The main window. It has nothing to undo or redo while no change is taken.
@MainActor
final class MailWindow: NSWindow {
    var takesChanges: () -> Bool = { true }

    override func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        let undoes = [Selector(("undo:")), Selector(("redo:"))].contains(menuItem.action)
        guard !undoes || takesChanges() else { return false }
        return super.validateMenuItem(menuItem)
    }
}

/// A pane whose keys change mail: `e` archives it, `u` marks it as read or unread, and `s` stars
/// it.
@MainActor
protocol ChangesMail: NSResponder {
    var onMark: (MarkedFlag) -> Void { get set }
    var onArchive: () -> Void { get set }
}

extension ChangesMail {
    /// Changes mail if the key does that, and says whether it was such a key.
    func tookMailKey(_ event: NSEvent) -> Bool {
        let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            .subtracting([.capsLock, .numericPad, .function])
        guard modifiers.isEmpty else { return false }
        // Lowercased, since Caps Lock makes the s key "S".
        switch event.charactersIgnoringModifiers?.lowercased() {
        case "e": onArchive()
        case "u": onMark(.read)
        case "s": onMark(.starred)
        default: return false
        }
        return true
    }
}

extension MarkedFlag {
    /// The toolbar's symbol for setting or clearing it.
    fileprivate func symbol(set: Bool) -> String {
        switch (self, set) {
        case (.read, true): "envelope.open"
        case (.read, false): "envelope.badge"
        case (.starred, true): "star"
        case (.starred, false): "star.slash"
        }
    }
}

extension NSToolbarItem.Identifier {
    static let archive = Self("Archive")
    static let markRead = Self("MarkRead")
    static let markStarred = Self("MarkStarred")
}
