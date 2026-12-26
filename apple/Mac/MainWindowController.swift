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

    /// Says that a command can't be done. Tests count these.
    var beep: () -> Void = { NSSound.beep() }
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
        // the View, unless it was archived or deleted here.
        readerController = ReaderViewController(session: session, reader: Reader(session: session))
        listController.onOpen = { [readerController] view, threadID, role in
            readerController.reader.open(
                mailboxID: view.mailboxId, threadID: threadID, view: view, role: role)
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
            pane.onDelete = { [weak self] in self?.move(.delete) }
            pane.onJunk = { [weak self] in self?.mark(.junk) }
        }
        readerController.movable = { [weak self] in self?.movableMessages ?? .init() }
        readerController.onMove = { [weak self] in
            self?.move($0, message: $1, of: self?.readerTarget)
        }
        readerController.onEmptied = { [weak self] in
            self?.window?.makeFirstResponder(self?.listController.tableView)
        }
        readerController.reader.successor = { [list = listController.list] in
            list.successor(of: $0, in: $1)
        }
        listController.list.onFollow = { [weak self] in
            self?.readerController.reader.follow(in: $0, from: $1, to: $2)
        }
        listController.onChange = { [weak self] in self?.showToolbar() }
        readerController.onChange = { [weak self] in self?.showToolbar() }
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

    // MARK: - Moving and marking mail

    /// A Thread to act on, and which of its Messages.
    private struct Target {
        var mailboxID: Uuid
        var threadID: Uuid
        var part: ThreadPart
        var shows: (MarkedFlag) -> Bool
    }

    /// The Thread the commands act on: the reader's while the keyboard is there, or the one
    /// selected in the list. With none selected, the reader's all the same.
    private var target: Target? {
        let list = listController.list
        if !readerHasKeyboard, list.selectedThreadID != nil {
            // None for the moment while a sync moves its row, rather than another Thread.
            guard let mailboxID = list.view?.mailboxId, let row = list.selectedRow else {
                return nil
            }
            let (part, messages) = session.actions.part(
                of: row.threadId, in: mailboxID, role: list.labelRole)
            return Target(
                mailboxID: mailboxID, threadID: row.threadId, part: part,
                shows: { messages?.shows($0) ?? row.shows($0) })
        }
        return readerTarget
    }

    private var readerTarget: Target? {
        let reader = readerController.reader
        guard let shown = reader.shown, !reader.partMessages.isEmpty else { return nil }
        return Target(
            mailboxID: shown.mailboxID, threadID: shown.threadID, part: reader.part,
            shows: reader.partMessages.shows)
    }

    private var readerHasKeyboard: Bool {
        (window?.firstResponder as? NSView)?.isDescendant(of: readerController.view) ?? false
    }

    /// Whichever key it is, held down it would go on through the whole View.
    private var keyIsHeld: Bool {
        guard let event = currentEvent(), event.type == .keyDown else { return false }
        return event.isARepeat
    }

    @objc func archiveThread(_ sender: Any?) { move(.archive) }

    /// Moves the Thread to Trash, or out of it, as the menu's or the toolbar's title offered.
    @objc func trashThread(_ sender: Any?) {
        move(.trash(of: Self.offered(by: sender) == false))
    }

    /// As `trashThread`, for the one Message in the reader that has the keyboard.
    @objc func trashMessage(_ sender: Any?) {
        guard !keyIsHeld else { return }
        guard let message = readerController.messageWithKeyboard else {
            beep()
            return
        }
        move(.trash(of: Self.offered(by: sender) == false), message: message.id, of: readerTarget)
    }

    /// Marks one Message as Junk, or as not Junk, as the menu's or the toolbar's title offered.
    @objc func junkMessage(_ sender: Any?) {
        mark(.junk(of: Self.offered(by: sender) == false))
    }

    private func mark(_ junk: MailMove) {
        guard !keyIsHeld else { return }
        guard let marked = junkTarget else {
            beep()
            return
        }
        move(junk, message: marked.message, of: marked.target)
    }

    /// The Message that marking as Junk is for, and whether it is Junk now. In the reader it is the
    /// one that Delete Message is for. In the list it is the selected Thread's only one, since a
    /// Thread of several doesn't say which is meant.
    private var junkTarget: (target: Target, message: Uuid, isJunk: Bool)? {
        let (list, reader) = (listController.list, readerController.reader)
        guard let target else { return nil }
        if !readerHasKeyboard, list.selectedThreadID != nil {
            let inJunk = list.labelRole == .junk
            guard target.part != .trash, inJunk || list.selectedRow?.messageCount == 1,
                let message = session.actions.junkMessage(
                    mailboxID: target.mailboxID, threadID: target.threadID, inJunk: inJunk)
            else { return nil }
            return (target, message.id, message.isJunk)
        }
        let only = reader.messages.count == 1 ? reader.messages.first : nil
        guard let message = readerController.messageWithKeyboard ?? only else { return nil }
        return (target, message.id, reader.isInJunk(message))
    }

    /// Moves the Thread, and goes on to the next if that takes it out of the View on show.
    private func move(_ move: MailMove) {
        guard !keyIsHeld else { return }
        guard let target, canMove(move, target) else {
            beep()
            return
        }
        session.actions.move(
            move, mailboxID: target.mailboxID, threadID: target.threadID, part: target.part,
            undo: window?.undoManager)
        moveOn(from: target, after: move)
        showMarks()
    }

    /// Moves one of the Thread's Messages, and nothing else. When that leaves nothing of the part
    /// of the Thread it was in, it goes on to the next as moving that part does.
    private func move(_ move: MailMove, message messageID: Uuid, of target: Target?) {
        guard !keyIsHeld else { return }
        guard var target, canMove(move, message: messageID, of: target) else {
            beep()
            return
        }
        // The Message may be in another part than the one the Thread is shown for.
        if let part = session.actions.part(
            holding: messageID, of: target.threadID, in: target.mailboxID)
        {
            target.part = part
        }
        session.actions.move(
            move, mailboxID: target.mailboxID, threadID: target.threadID, messageID: messageID,
            undo: window?.undoManager)
        if !canMove(move, target) { moveOn(from: target, after: move) }
        showMarks()
    }

    /// Selects the Thread next to one that is leaving the View on show, at once, so the next key
    /// acts on that. One that other mail keeps there stays selected. If the reader showed the same
    /// part of the one leaving, it opens the next, or empties when there is none. The keyboard
    /// stays in its pane. What is deleted leaves the reader whatever View is on show.
    private func moveOn(from target: Target, after move: MailMove) {
        let (list, reader, actions) = (
            listController.list, readerController.reader, session.actions
        )
        let wasOpen =
            reader.shown.map { $0 == (target.mailboxID, target.threadID) } ?? false
            && reader.part == target.part
        let view = list.view.flatMap {
            $0.mailboxId == target.mailboxID && list.index(of: target.threadID) != nil
                && actions.isLeaving($0, threadID: target.threadID) ? $0 : nil
        }
        let wasSelected = view != nil && list.selectedThreadID == target.threadID
        guard wasSelected || wasOpen && (view != nil || move == .delete) else { return }
        let next = view.flatMap { view in
            list.neighbour(of: target.threadID) { actions.isLeaving(view, threadID: $0) }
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

    private func canMove(_ move: MailMove, _ target: Target?) -> Bool {
        guard session.takesChanges, let target, (target.part == .trash) == move.isForTrash else {
            return false
        }
        return session.actions.canMove(
            move, mailboxID: target.mailboxID, threadID: target.threadID, part: target.part)
    }

    /// Whether the Thread's Message can be moved so.
    private func canMove(_ move: MailMove, message messageID: Uuid, of target: Target?) -> Bool {
        guard session.takesChanges, let target else { return false }
        return session.actions.canMove(
            move, mailboxID: target.mailboxID, threadID: target.threadID, messageID: messageID)
    }

    /// Which of the reader's Messages can go to the other side of Trash, and into Junk or out.
    private var movableMessages: MailActions.Movable {
        let reader = readerController.reader
        guard session.takesChanges, let shown = reader.shown else { return .init() }
        return session.actions.movable(
            reader.messages, mailboxID: shown.mailboxID, threadID: shown.threadID)
    }

    /// Sets or clears the Flag, or switches it when `set` is nil.
    private func mark(_ flag: MarkedFlag, set: Bool?) {
        guard session.takesChanges, let target else {
            beep()
            return
        }
        session.actions.mark(
            flag, set: set, mailboxID: target.mailboxID, threadID: target.threadID,
            part: target.part, undo: window?.undoManager)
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
        switch menuItem.action {
        case #selector(archiveThread(_:)): return canMove(.archive, target)
        case #selector(trashThread(_:)):
            let target = target
            let move = MailMove.trash(of: target?.part == .trash)
            menuItem.title = move.title()
            menuItem.tag = move == .delete ? Self.setTag : Self.clearTag
            return canMove(move, target)
        case #selector(trashMessage(_:)):
            let message = readerController.messageWithKeyboard
            let move = MailMove.trash(of: message.map(readerController.reader.isInTrash) ?? false)
            menuItem.title = move.title(oneMessage: true)
            menuItem.tag = move == .delete ? Self.setTag : Self.clearTag
            return message.map { canMove(move, message: $0.id, of: readerTarget) } ?? false
        case #selector(junkMessage(_:)):
            let marked = junkTarget
            let move = MailMove.junk(of: marked?.isJunk ?? false)
            menuItem.title = move.title(oneMessage: true)
            menuItem.tag = move == .junk ? Self.setTag : Self.clearTag
            return canMark(marked, move)
        default: break
        }
        guard let flag = Self.flag(of: menuItem.action) else { return true }
        let target = target
        let set = target.map { !$0.shows(flag) } ?? true
        menuItem.title = flag.title(set: set)
        menuItem.tag = set ? Self.setTag : Self.clearTag
        return session.takesChanges && target != nil
    }

    func validateToolbarItem(_ item: NSToolbarItem) -> Bool {
        if item.action == #selector(archiveThread(_:)) { return canMove(.archive, target) }
        if item.action == #selector(junkMessage(_:)) {
            let marked = junkTarget
            let move = MailMove.junk(of: marked?.isJunk ?? false)
            offer(move.title(oneMessage: true), symbol: move.symbol, set: move == .junk, on: item)
            return canMark(marked, move)
        }
        let target = target
        if item.action == #selector(trashThread(_:)) {
            let move = MailMove.trash(of: target?.part == .trash)
            offer(move.title(), symbol: move.symbol, set: move == .delete, on: item)
            return canMove(move, target)
        }
        guard let flag = Self.flag(of: item.action) else { return true }
        let set = target.map { !$0.shows(flag) } ?? true
        offer(flag.title(set: set), symbol: flag.symbol(set: set), set: set, on: item)
        return session.takesChanges && target != nil
    }

    private func canMark(
        _ marked: (target: Target, message: Uuid, isJunk: Bool)?, _ move: MailMove
    ) -> Bool {
        marked.map { canMove(move, message: $0.message, of: $0.target) } ?? false
    }

    private func offer(_ title: String, symbol: String, set: Bool, on item: NSToolbarItem) {
        if item.label != title || item.image == nil {
            item.label = title
            item.toolTip = title
            item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: title)
        }
        item.tag = set ? Self.setTag : Self.clearTag
    }

    /// The toolbar and the reader's buttons follow the Thread as it changes, not only once the
    /// person does something.
    private func showMarks() {
        showToolbar()
        readerController.showMoves()
    }

    private func showToolbar() {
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
            .toggleSidebar, .sidebarTrackingSeparator, .flexibleSpace, .archive, .trash,
            .junk, .markRead, .markStarred,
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
        case .trash: action = #selector(trashThread(_:))
        case .junk: action = #selector(junkMessage(_:))
        case .markRead: action = #selector(markRead(_:))
        case .markStarred: action = #selector(markStarred(_:))
        default: return nil
        }
        let item = NSToolbarItem(itemIdentifier: itemIdentifier)
        item.isBordered = true
        item.target = self
        item.action = action
        if itemIdentifier == .archive {
            offer(
                MailMove.archive.title(), symbol: MailMove.archive.symbol, set: true, on: item)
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

/// A pane whose keys change mail: `e` archives it, `#` deletes it, `!` marks it as Junk, `u` marks
/// it as read or unread, and `s` stars it.
@MainActor
protocol ChangesMail: NSResponder {
    var onMark: (MarkedFlag) -> Void { get set }
    var onArchive: () -> Void { get set }
    var onDelete: () -> Void { get set }
    var onJunk: () -> Void { get set }
}

extension ChangesMail {
    /// Changes mail if the key does that, and says whether it was such a key.
    func tookMailKey(_ event: NSEvent) -> Bool {
        let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            .subtracting([.capsLock, .numericPad, .function])
        // Typed with Shift on an American keyboard, with Option on a British one, and with neither
        // on a German one.
        if modifiers.subtracting([.shift, .option]).isEmpty {
            switch event.characters {
            case "#":
                onDelete()
                return true
            case "!":
                onJunk()
                return true
            default: break
            }
        }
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

extension MailMove {
    /// The symbol of the button that makes it.
    var symbol: String {
        switch self {
        case .archive: "archivebox"
        case .delete: "trash"
        case .takeOutOfTrash: "trash.slash"
        case .junk: "xmark.bin"
        case .notJunk: "arrow.up.bin"
        }
    }
}

extension NSToolbarItem.Identifier {
    static let archive = Self("Archive")
    static let trash = Self("Trash")
    static let junk = Self("Junk")
    static let markRead = Self("MarkRead")
    static let markStarred = Self("MarkStarred")
}
