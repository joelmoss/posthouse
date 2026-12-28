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
    let composers: Composers
    /// Up now, saying that a change couldn't be kept.
    private(set) var failure: NSAlert?
    /// Shows an alert on the window until it is closed. Tests, whose windows never show, only note
    /// it.
    var present: (NSAlert, NSWindow, _ closed: @escaping () -> Void) -> Void = {
        alert, window, closed in
        alert.ask(on: window) { _ in closed() }
    }

    /// Asks on the window, and hands over the answer. Tests give one.
    var ask:
        (NSAlert, NSWindow, _ answered: @escaping (NSApplication.ModalResponse) -> Void) ->
            Void = { alert, window, answered in
                alert.ask(on: window, answered: answered)
            }
    /// Shows the picker over the window. Tests only note it.
    lazy var showPicker: (LabelPicker) -> Void = { [weak self] in
        self?.contentViewController?.presentAsSheet($0)
    }
    /// Up now, asking for a Label's name.
    private var naming: LabelNameAlert?

    /// Says that a command can't be done. Tests count these.
    var beep: () -> Void = { NSSound.beep() }
    /// The event under way, which a test gives.
    var currentEvent: () -> NSEvent? = { NSApplication.shared.currentEvent }

    init(session: Session, composers: Composers? = nil) {
        self.session = session
        self.composers = composers ?? Composers(session: session)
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
        // the View, unless it was archived or deleted here, or the list shows another Mailbox.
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
            pane.onDelete = { [weak self] in self?.deleteByKey() }
            pane.onJunk = { [weak self] in self?.mark(.junk) }
            pane.onLabel = { [weak self] in self?.chooseLabel(nil) }
            pane.onReply = { [weak self] in self?.beginReply(to: $0, from: self?.replyTarget) }
        }
        listController.onEditDraft = { [composers = self.composers] in
            composers.open(draft: $0, in: $1)
        }
        listController.onOpenUnsent = { [composers = self.composers] in
            composers.open(unsent: $0)
        }
        readerController.onEditDraft = { [weak self] in
            guard let self, let shown = self.readerController.reader.shown else { return }
            self.composers.open(draft: $0, in: shown.mailboxID)
        }
        readerController.canReply = { [weak self] id, who in
            guard let self else { return false }
            return canReply(to: who, from: readerReplyTarget(id))
        }
        readerController.onReply = { [weak self] id, who in
            self?.beginReply(to: who, from: self?.readerReplyTarget(id))
        }
        self.composers.undoManager = { [weak window] in window?.undoManager }
        readerController.files.underWay = self.composers.files
        sidebarController.onNewLabel = { [weak self] in self?.askForNewLabel(in: $0, under: $1) }
        sidebarController.onRename = { [weak self] in self?.askToRename($0) }
        sidebarController.onDelete = { [weak self] in self?.askToDelete($0) }
        readerController.movable = { [weak self] in self?.movableMessages ?? .init() }
        readerController.onMove = { [weak self] in
            self?.move($0, message: $1, of: self?.readerTarget)
        }
        readerController.onDeleteForever = { [weak self] in
            self?.askToDeleteForever($0, of: self?.readerTarget)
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
        listController.onChange = { [weak self] in
            self?.closeAnotherMailboxsThread()
            self?.showToolbar()
        }
        readerController.onChange = { [weak self] in self?.showToolbar() }
        session.actions.onFailure = { [weak self] in
            self?.say(
                "Posthouse couldn’t save that change", because: "Nothing has changed. Try again.")
            self?.showMarks()
        }
        session.actions.onTooLateToStop = { [weak self] in
            self?.say(
                "That message may be on its way",
                because: "It’s too late to stop it. Once it has gone it’s in Sent, where you can "
                    + "delete your copy.")
        }
        // Its buttons went off as it was asked for, and what the engine left alone can go again.
        session.actions.onSettled = { [weak self] in self?.showMarks() }
        session.actions.onLabelRefused = { [weak self] refusal in
            self?.say(
                "Posthouse couldn’t save that label",
                because: refusal.explanation ?? "A label needs a name.")
        }
        watchSignOut()
        showMarks()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    // MARK: - Writing mail

    @objc func newMessage(_ sender: Any?) {
        composers.newMessage(in: listController.list.view?.mailboxId)
    }

    /// Opens the draft that the reader or the list is on, whichever has the keyboard.
    @objc func openDraft(_ sender: Any?) {
        guard let draft = draftToOpen else {
            beep()
            return
        }
        composers.open(draft: draft.message, in: draft.mailbox)
    }

    private var draftToOpen: (message: Uuid, mailbox: Uuid)? {
        guard session.takesChanges else { return nil }
        let (list, reader) = (listController.list, readerController.reader)
        if !readerHasKeyboard, let draft = list.selectedDraftID, let view = list.view {
            return (draft, view.mailboxId)
        }
        guard let mailbox = reader.shown?.mailboxID,
            let message = readerController.messageWithKeyboard, reader.isDraft(message)
        else { return nil }
        return (message.id, mailbox)
    }

    // MARK: - Replying

    @objc func reply(_ sender: Any?) { beginReply(to: .sender, from: replyTarget) }
    @objc func replyAll(_ sender: Any?) { beginReply(to: .everyone, from: replyTarget) }

    /// A Message to reply to.
    private typealias ReplyTarget = (message: Message, mailbox: Uuid)

    private func beginReply(to who: ReplyTo, from target: ReplyTarget?) {
        guard !keyIsHeld else { return }
        guard let target, canReply(to: who, from: target) else {
            beep()
            return
        }
        composers.reply(to: who, of: target.message, in: target.mailbox)
    }

    private func canReply(to who: ReplyTo, from target: ReplyTarget?) -> Bool {
        guard let target, composers.canCompose(in: target.mailbox) else { return false }
        return who == .sender
            || composers.canReplyToEveryone(of: target.message.id, in: target.mailbox)
    }

    /// The Message that a reply is to. In the reader it is the one with the keyboard, or else the
    /// newest that is open. From the list it is the selected Thread's newest. No draft and nothing
    /// in Trash can be replied to.
    private var replyTarget: ReplyTarget? {
        let list = listController.list
        if !readerHasKeyboard, list.selectedThreadID != nil {
            guard let mailbox = list.view?.mailboxId, let row = list.selectedRow else { return nil }
            return session.actions.newestAnswerable(ofThread: row.threadId, in: mailbox)
                .map { ($0, mailbox) }
        }
        return readerReplyTarget(readerController.messageWithKeyboard?.id)
    }

    /// This Message of the reader's, or its newest open one, if it can be replied to.
    private func readerReplyTarget(_ messageID: Uuid?) -> ReplyTarget? {
        let reader = readerController.reader
        guard let mailbox = reader.shown?.mailboxID else { return nil }
        return session.actions.answerable(reader.messages, in: mailbox)
            .last { messageID == nil ? reader.isOpen($0.id) : $0.id == messageID }
            .map { ($0, mailbox) }
    }

    /// The windows of any drafts that a delete is for, by Message. Each is deleted from its window,
    /// since what was last typed there has yet to be kept.
    private func openDrafts(
        in target: Target, messageID: Uuid?, for move: MailMove
    ) -> [Uuid: ComposerWindowController] {
        guard move == .delete else { return [:] }
        let (mailboxID, threadID) = (target.mailboxID, target.threadID)
        let thread = try? session.engine?.thread(mailboxId: mailboxID, threadId: threadID)
        let messages = messageID.map { [$0] } ?? thread?.map(\.id) ?? []
        return composers.windows(for: messages, in: mailboxID).filter { id, _ in
            session.actions.part(holding: id, of: threadID, in: mailboxID) == target.part
        }
    }

    /// Deletes these, then calls `then`, unless the person would rather keep one of them.
    private func delete(
        _ drafts: [Uuid: ComposerWindowController], then: @escaping () -> Void
    ) {
        guard !drafts.isEmpty else { return then() }
        var left = drafts.count
        for draft in drafts.values {
            composers.delete(draft) {
                left -= 1
                if left == 0 { then() }
            }
        }
    }

    // MARK: - Attachments

    @objc func openAttachment(_ sender: Any?) { readerController.attachmentsInUse?.openChosen() }

    @objc func quickLookAttachment(_ sender: Any?) {
        readerController.attachmentsInUse?.quickLook()
    }

    @objc func saveAttachment(_ sender: Any?) { readerController.attachmentsInUse?.saveChosen() }

    @objc func saveAllAttachments(_ sender: Any?) { readerController.attachmentsInUse?.saveAll() }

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

    private func move(_ move: MailMove) {
        guard !keyIsHeld else { return }
        self.move(move, of: target)
    }

    /// Moves the Thread, and goes on to the next if that takes it out of the View on show.
    private func move(_ move: MailMove, of target: Target?) {
        guard let target, canMove(move, target) else {
            beep()
            return
        }
        let drafts = openDrafts(in: target, messageID: nil, for: move)
        session.actions.move(
            move, mailboxID: target.mailboxID, threadID: target.threadID, part: target.part,
            except: Set(drafts.keys), undo: window?.undoManager)
        delete(drafts) { [weak self] in
            self?.moveOn(from: target, leavesReader: move == .delete)
            self?.showMarks()
        }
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
        let drafts = openDrafts(in: target, messageID: messageID, for: move)
        if drafts.isEmpty {
            session.actions.move(
                move, mailboxID: target.mailboxID, threadID: target.threadID, messageID: messageID,
                undo: window?.undoManager)
        }
        delete(drafts) { [weak self] in
            guard let self else { return }
            if !canMove(move, target) { moveOn(from: target, leavesReader: move == .delete) }
            showMarks()
        }
    }

    // MARK: - Deleting for good

    /// `#` moves the Thread to Trash, or asks to delete it for good if it is there already.
    private func deleteByKey() {
        let target = target
        if target?.part == .trash { askToDeleteForever(of: target) } else { move(.delete) }
    }

    /// Asks to delete the Thread's Messages in Trash for good.
    @objc func deleteForever(_ sender: Any?) { askToDeleteForever(of: target) }

    /// As `deleteForever`, for the one Message in the reader that has the keyboard.
    @objc func deleteMessageForever(_ sender: Any?) {
        guard let message = readerController.messageWithKeyboard else {
            if !keyIsHeld { beep() }
            return
        }
        askToDeleteForever(message.id, of: readerTarget)
    }

    /// What deleting for good is for: this Message if it is in Trash, or without one, the Thread's
    /// in Trash, where the Thread is shown for those.
    private func unwanted(_ messageID: Uuid? = nil, of target: Target?) -> [Message] {
        guard session.takesChanges, let target, messageID != nil || target.part == .trash else {
            return []
        }
        return session.actions.inTrash(
            mailboxID: target.mailboxID, threadID: target.threadID, messageID: messageID)
    }

    /// Asks first, and then deletes only what is still as it was when the person was asked. It says
    /// so if anything isn't.
    private func askToDeleteForever(_ messageID: Uuid? = nil, of target: Target?) {
        guard !keyIsHeld else { return }
        let messages = unwanted(messageID, of: target)
        guard canAsk, let window, var target, !messages.isEmpty else {
            beep()
            return
        }
        let thread = try? session.engine?.thread(
            mailboxId: target.mailboxID, threadId: target.threadID)
        let othersStay = messageID == nil && (thread?.count ?? 0) > messages.count
        // One Message can be shown among those of its Thread that aren't in Trash.
        target.part = .trash
        ask(DeleteForeverAlert.make(messages, othersStay: othersStay), window) { [weak self] in
            guard let self, DeleteForeverAlert.agreed($0), session.takesChanges else { return }
            let asked = messages.count
            let still = session.actions.stillInTrash(messages, mailboxID: target.mailboxID)
            guard !still.isEmpty else { return sayKept(deleted: 0, of: asked) }
            session.actions.deleteForever(
                still, mailboxID: target.mailboxID, writing: composers.windows.map(\.keeper.id)
            ) { [weak self] in self?.sayKept(deleted: $0, of: asked) }
            if unwanted(of: target).isEmpty { moveOn(from: target, leavesReader: true) }
            showMarks()
        }
    }

    private func sayKept(deleted: Int, of asked: Int) {
        guard let kept = DeleteForeverAlert.kept(deleted: deleted, of: asked) else { return }
        say(kept.message, because: kept.because)
    }

    // MARK: - Labels

    /// Shows the person's Labels, to put one on the Thread or take it off. Any other change can
    /// reach the Thread meanwhile, but not another Thread the choice.
    @objc func chooseLabel(_ sender: Any?) {
        guard !keyIsHeld else { return }
        guard let target, let choices = choices(for: target), window?.attachedSheet == nil else {
            beep()
            return
        }
        let mailboxID = target.mailboxID
        showPicker(
            LabelPicker(choices: choices, refusal: refusal(in: mailboxID)) { [weak self] row in
                switch row {
                case .choice(let choice): self?.move(choice.move, of: target)
                case .make(let name):
                    self?.session.actions.makeLabel(named: name, in: mailboxID) { label in
                        self?.sidebarController.reveal(label.id)
                        self?.move(.label(label.id, name: label.name, on: true), of: target)
                    }
                }
            })
    }

    /// The Labels to choose from for the Thread, or nil when it can't have any.
    private func choices(for target: Target?) -> [LabelChoice]? {
        guard session.takesChanges, let target else { return nil }
        return session.actions.labelChoices(
            mailboxID: target.mailboxID, threadID: target.threadID, part: target.part)
    }

    /// Lists the person's Labels in the menu, each marked if the Thread has it. Each does what it
    /// offered, to that Thread, whatever has changed since. They are off when there is no Thread, or
    /// it can't have any.
    func fillLabels(_ menu: NSMenu) {
        let target = target
        guard let choices = choices(for: target) else {
            for name in sidebarController.shownOwnNames {
                menu.addItem(withTitle: name, action: nil, keyEquivalent: "").isEnabled = false
            }
            return
        }
        for choice in choices {
            let item = MenuItem(choice.label.name) { [weak self] in
                self?.move(choice.move, of: target)
            }
            item.state =
                switch choice.carried {
                case .all: .on
                case .some: .mixed
                case .none: .off
                }
            menu.addItem(item)
        }
    }

    private func refusal(in mailboxID: Uuid, renaming: Uuid? = nil) -> (String) -> LabelRefusal? {
        { [weak session] name in
            try? session?.engine?.labelRefusal(
                mailboxId: mailboxID, name: name, renaming: renaming)
        }
    }

    @objc func newLabel(_ sender: Any?) {
        guard let mailboxID = listController.list.view?.mailboxId else { return }
        askForNewLabel(in: mailboxID, under: nil)
    }

    @objc func renameLabel(_ sender: Any?) { sidebarController.shownOwnLabel.map(askToRename) }
    @objc func deleteLabel(_ sender: Any?) { sidebarController.shownOwnLabel.map(askToDelete) }

    /// Whether the person can be asked something now.
    private var canAsk: Bool {
        session.takesChanges && window?.attachedSheet == nil && naming == nil
    }

    private func askForNewLabel(in mailboxID: Uuid, under parent: String?) {
        let naming = LabelNameAlert.toMake(
            under: parent, in: session.addressesToTellApart[mailboxID],
            refusal: refusal(in: mailboxID))
        ask(naming) { [weak self] name in
            self?.session.actions.makeLabel(named: name, in: mailboxID) {
                self?.sidebarController.reveal($0.id)
            }
        }
    }

    private func askToRename(_ own: SidebarViewController.OwnLabel) {
        let naming = LabelNameAlert.toRename(
            own.label.name, nested: own.nested,
            refusal: refusal(in: own.mailboxID, renaming: own.label.id))
        ask(naming) { [weak self] name in
            self?.session.actions.renameLabel(own.label.id, in: own.mailboxID, to: name)
        }
    }

    /// Asks for a name, and hands it over if the person agrees.
    private func ask(_ naming: LabelNameAlert, then use: @escaping (String) -> Void) {
        guard canAsk, let window else {
            beep()
            return
        }
        self.naming = naming
        ask(naming.alert, window) { [weak self] answer in
            self?.naming = nil
            if answer == .alertFirstButtonReturn { use(naming.name) }
        }
        naming.didShow()
    }

    private func askToDelete(_ own: SidebarViewController.OwnLabel) {
        guard canAsk, let window else {
            beep()
            return
        }
        ask(LabelDeletionAlert.make(own.label.name, nested: own.nested), window) { [weak self] in
            guard LabelDeletionAlert.agreed($0) else { return }
            self?.session.actions.deleteLabel(own.label.id, in: own.mailboxID)
        }
    }

    // MARK: - After a move

    /// Selects the Thread next to one that is leaving the View on show, at once, so the next key
    /// acts on that. One that other mail keeps there stays selected. If the reader showed the same
    /// part of the one leaving, it opens the next, or empties when there is none. The keyboard
    /// stays in its pane. What is deleted `leavesReader` whatever View is on show.
    private func moveOn(from target: Target, leavesReader: Bool) {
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
        guard wasSelected || wasOpen && (view != nil || leavesReader) else { return }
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

    /// Empties the reader once the list shows another Mailbox. Nothing in it says which Mailbox its
    /// Thread is in, and with none selected in the list, a key would change that one.
    private func closeAnotherMailboxsThread() {
        let (list, reader) = (listController.list, readerController.reader)
        if let view = list.view, let shown = reader.shown, shown.mailboxID != view.mailboxId {
            reader.close()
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
        return session.actions.movable(reader.messages, mailboxID: shown.mailboxID)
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
        case #selector(newMessage(_:)): return canCompose
        case #selector(openDraft(_:)): return draftToOpen != nil
        case #selector(reply(_:)): return canReply(to: .sender, from: replyTarget)
        case #selector(replyAll(_:)): return canReply(to: .everyone, from: replyTarget)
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
        case #selector(deleteForever(_:)): return canAsk && !unwanted(of: target).isEmpty
        case #selector(deleteMessageForever(_:)):
            let message = readerController.messageWithKeyboard
            return canAsk
                && message.map { !unwanted($0.id, of: readerTarget).isEmpty } ?? false
        case #selector(junkMessage(_:)):
            let marked = junkTarget
            let move = MailMove.junk(of: marked?.isJunk ?? false)
            menuItem.title = move.title(oneMessage: true)
            menuItem.tag = move == .junk ? Self.setTag : Self.clearTag
            return canMark(marked, move)
        case #selector(openAttachment(_:)):
            return readerController.attachmentsInUse?.chosen.isEmpty == false
        case #selector(quickLookAttachment(_:)): return readerController.attachmentsInUse != nil
        case #selector(saveAttachment(_:)):
            let chosen = readerController.attachmentsInUse?.chosen ?? []
            menuItem.title = chosen.count > 1 ? "Save Attachments…" : "Save Attachment…"
            return window?.attachedSheet == nil && !chosen.isEmpty
        case #selector(saveAllAttachments(_:)):
            let count = readerController.attachmentsInUse?.count ?? 0
            return window?.attachedSheet == nil && count > 1
        case #selector(chooseLabel(_:)):
            return window?.attachedSheet == nil && choices(for: target) != nil
        case #selector(newLabel(_:)): return canAsk && listController.list.view != nil
        case #selector(renameLabel(_:)), #selector(deleteLabel(_:)):
            return canAsk && sidebarController.shownOwnLabel != nil
        default: break
        }
        guard let flag = Self.flag(of: menuItem.action) else { return true }
        let target = target
        let set = target.map { !$0.shows(flag) } ?? true
        menuItem.title = flag.title(set: set)
        menuItem.tag = set ? Self.setTag : Self.clearTag
        return session.takesChanges && target != nil
    }

    private var canCompose: Bool { composers.canCompose(in: listController.list.view?.mailboxId) }

    func validateToolbarItem(_ item: NSToolbarItem) -> Bool {
        if item.action == #selector(newMessage(_:)) { return canCompose }
        if item.action == #selector(reply(_:)) {
            return canReply(to: .sender, from: replyTarget)
        }
        if item.action == #selector(replyAll(_:)) {
            return canReply(to: .everyone, from: replyTarget)
        }
        if item.action == #selector(archiveThread(_:)) { return canMove(.archive, target) }
        if item.action == #selector(chooseLabel(_:)) { return choices(for: target) != nil }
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
        sidebarController.showNewLabelButton()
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
    private func say(_ message: String, because: String) {
        guard let window, failure == nil else { return }
        let alert = NSAlert()
        alert.messageText = message
        alert.informativeText = because
        failure = alert
        present(alert, window) { [weak self] in self?.failure = nil }
    }

    // MARK: - Toolbar

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [
            .toggleSidebar, .sidebarTrackingSeparator, .compose, .flexibleSpace, .reply,
            .replyAll, .archive, .trash, .junk, .label, .markRead, .markStarred,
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
        case .compose: action = #selector(newMessage(_:))
        case .reply: action = #selector(reply(_:))
        case .replyAll: action = #selector(replyAll(_:))
        case .archive: action = #selector(archiveThread(_:))
        case .trash: action = #selector(trashThread(_:))
        case .junk: action = #selector(junkMessage(_:))
        case .label: action = #selector(chooseLabel(_:))
        case .markRead: action = #selector(markRead(_:))
        case .markStarred: action = #selector(markStarred(_:))
        default: return nil
        }
        let item = NSToolbarItem(itemIdentifier: itemIdentifier)
        item.isBordered = true
        item.target = self
        item.action = action
        if itemIdentifier == .compose {
            offer("New Message", symbol: "square.and.pencil", set: true, on: item)
        }
        for (own, who) in [(NSToolbarItem.Identifier.reply, ReplyTo.sender), (.replyAll, .everyone)]
        where itemIdentifier == own {
            offer(who.title, symbol: who.symbol, set: true, on: item)
        }
        if itemIdentifier == .archive {
            offer(
                MailMove.archive.title(), symbol: MailMove.archive.symbol, set: true, on: item)
        }
        if itemIdentifier == .label {
            offer("Add or Remove Label", symbol: "tag", set: true, on: item)
        }
        item.isEnabled = validateToolbarItem(item)
        return item
    }
}

/// The main window, or a draft's. It has nothing to undo or redo while no change is taken.
@MainActor
final class MailWindow: NSWindow {
    var takesChanges: () -> Bool = { true }

    override func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        let undoes = [Selector(("undo:")), Selector(("redo:"))].contains(menuItem.action)
        guard !undoes || takesChanges() else { return false }
        return super.validateMenuItem(menuItem)
    }
}

/// A pane whose keys change mail: `e` archives it, `#` deletes it, or asks to delete it for good in
/// Trash, `!` marks it as Junk, `l` chooses a Label for it, `u` marks it as read or unread, `s`
/// stars it, `r` replies to its sender and `a` to everyone.
@MainActor
protocol ChangesMail: NSResponder {
    var onMark: (MarkedFlag) -> Void { get set }
    var onArchive: () -> Void { get set }
    var onDelete: () -> Void { get set }
    var onJunk: () -> Void { get set }
    var onLabel: () -> Void { get set }
    var onReply: (ReplyTo) -> Void { get set }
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
        case "l": onLabel()
        case "u": onMark(.read)
        case "s": onMark(.starred)
        case "r": onReply(.sender)
        case "a": onReply(.everyone)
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
        case .label: "tag"
        }
    }
}

extension ReplyTo {
    /// What a menu or the toolbar calls it.
    var title: String {
        switch self {
        case .sender: "Reply"
        case .everyone: "Reply All"
        }
    }

    fileprivate var symbol: String {
        switch self {
        case .sender: "arrowshape.turn.up.left"
        case .everyone: "arrowshape.turn.up.left.2"
        }
    }
}

extension NSToolbarItem.Identifier {
    static let compose = Self("Compose")
    static let reply = Self("Reply")
    static let replyAll = Self("ReplyAll")
    static let archive = Self("Archive")
    static let trash = Self("Trash")
    static let junk = Self("Junk")
    static let label = Self("Label")
    static let markRead = Self("MarkRead")
    static let markStarred = Self("MarkStarred")
}
