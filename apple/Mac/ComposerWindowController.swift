import AppKit
import PosthouseShared

/// The window a draft is written in.
@MainActor
final class ComposerWindowController: NSWindowController, NSWindowDelegate, NSMenuItemValidation,
    NSToolbarDelegate, NSToolbarItemValidation
{
    let keeper: DraftKeeper
    let composer: ComposerViewController
    /// Called once it has closed.
    var onClose: () -> Void = {}
    var onNewMessage: () -> Void = {}
    /// Deletes the draft's Message, as deleting it from the list does.
    var onDelete: () -> Void = {}
    /// Asks on the window, and hands over the answer. Tests give one. Without `@MainActor`, it
    /// would ask off the main thread, which AppKit ends the app for.
    var ask: @MainActor (NSAlert, NSWindow) async -> NSApplication.ModalResponse = {
        await $0.ask(on: $1)
    }
    /// How many attempts to close it, quit or sign out are under way. Nothing can be typed
    /// meanwhile, so that what each finds is still so as it ends.
    private var holds = 0 { didSet { showEditable() } }
    private var closing: Task<Bool, Never>?
    private var hasClosed = false
    /// The one question up, whose answer is for everyone who asks meanwhile.
    private var question: Task<Bool, Never>?
    /// Whether the person has said that it goes with no subject, so it isn't asked again.
    private var goesWithoutSubject = false
    /// Why what is typed can't be sent, if that can be told before it is kept.
    private let refusal: (DraftContent) -> SendRefusal?
    /// Says a line through VoiceOver.
    var announce: (String) -> Void = { VoiceOver.say($0, quietly: false) }
    /// The event under way, which a test gives.
    var currentEvent: () -> NSEvent? = { NSApplication.shared.currentEvent }
    private static let size = NSSize(width: 640, height: 520)
    /// Asks which files to attach. Tests give some.
    var chooseFiles: @MainActor (NSWindow) async -> [URL] = { window in
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = true
        panel.canChooseDirectories = false
        // Only then does macOS let the app open the original.
        panel.resolvesAliases = true
        panel.prompt = "Attach"
        panel.message = "Choose files to attach."
        return await panel.beginSheetModal(for: window) == .OK ? panel.urls : []
    }
    /// Opens a copy of a file in its own app, and says whether there is one.
    var openCopy: @MainActor (URL) async -> Bool = { url in
        let opened = try? await NSWorkspace.shared.open(url, configuration: .init())
        return opened != nil
    }
    /// How long an upload goes on before it is worth showing.
    var uploadPause: @Sendable () async throws -> Void = { try await Task.sleep(for: .seconds(2)) }
    /// How long another app has to write the next file it promised.
    var promisePause: @Sendable () async throws -> Void = { try await Task.sleep(for: .seconds(60)) }
    private var showingUpload: Task<Void, Never>?
    private var showsUpload = false
    /// The copy each file has been opened as.
    private var copies: [Uuid: URL] = [:]
    /// How many times something wasn't attached.
    private(set) var failures = 0

    /// `address` is the one it is from, if its Mailbox is still here. `quote` is the message it
    /// quotes, if it does, and the view to show that in. `leftOut` are files of a message forwarded
    /// that there is no room for.
    init(
        keeper: DraftKeeper, content: DraftContent, quote: ComposerViewController.Quoted? = nil,
        leftOut: [LeftOutFile] = [], address: String?,
        refusal: @escaping (DraftContent) -> SendRefusal? = { _ in nil }
    ) {
        self.keeper = keeper
        self.refusal = refusal
        composer = ComposerViewController(
            content: content, quote: quote, leftOut: leftOut, from: address)
        let window = MailWindow(contentViewController: composer)
        // An undo asked for meanwhile would change nothing, and be used up.
        window.takesChanges = { [composer] in composer.isEditable }
        window.styleMask = [.titled, .closable, .miniaturizable, .resizable]
        window.minSize = NSSize(width: 380, height: 380)
        window.setContentSize(Self.size)
        window.tabbingIdentifier = "Composer"
        window.isReleasedWhenClosed = false
        super.init(window: window)
        window.delegate = self
        let toolbar = NSToolbar(identifier: "Composer")
        toolbar.delegate = self
        toolbar.displayMode = .iconOnly
        window.toolbarStyle = .unified
        window.toolbar = toolbar
        window.center()
        window.setFrameUsingName("Composer")
        window.initialFirstResponder = composer.firstResponder
        // Held while the window closes, so there is always something to ask.
        keeper.content = { [composer] in composer.content }
        keeper.isComposing = { [composer] in composer.isComposing }
        keeper.onStatus = { [weak self] in self?.showStatus() }
        composer.onChange = { [weak self] in
            self?.keeper.changed()
            self?.showTitle()
        }
        keeper.onFiles = { [weak self] in self?.composer.show(files: keeper.files) }
        keeper.onUpload = { [weak self] in self?.showUpload() }
        composer.takeFiles(if: { [weak self] in self?.canAttach ?? false }) { [weak self] in
            self?.attach($0)
        }
        composer.attachments.onRemove = { [weak self] in
            guard let self else { return }
            remove($0.compactMap(attached))
        }
        composer.attachments.onOpen = { [weak self] in
            if let file = self?.attached($0) { self?.open(file) }
        }
        composer.attachments.copy = { [weak self] in
            guard let self, let file = attached($0) else { return nil }
            return await copy(of: file)
        }
        composer.show(files: keeper.files)
        showTitle()
        showStatus()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    private func showTitle() {
        let subject = composer.subject.textView.string
            .trimmingCharacters(in: .whitespacesAndNewlines)
        window?.title = subject.isEmpty ? "New Message" : subject
    }

    private func showStatus() {
        composer.show(keeper.status, isInTrash: keeper.isInTrash)
        showEditable()
    }

    /// As it stops taking text, a word still being composed is taken as it shows.
    private func showEditable() {
        let editable = holds == 0 && keeper.status != .ended && !keeper.isInTrash
        guard composer.isEditable != editable else { return }
        // AppKit takes the word as editing goes off. This tells the input method too.
        if !editable { composer.endComposing() }
        composer.isEditable = editable
        window?.toolbar?.validateVisibleItems()
    }

    // MARK: - Files

    private var canAttach: Bool {
        closing == nil && composer.isEditable && window?.attachedSheet == nil
    }

    /// Asks for files to attach.
    @objc func attachFiles(_ sender: Any?) {
        guard canAttach, let window else { return }
        Task {
            let urls = await chooseFiles(window)
            if !urls.isEmpty { attach(urls) }
        }
    }

    /// Attaches what was pasted or dropped.
    func attach(_ found: Attachable) {
        guard canAttach else { return NSSound.beep() }
        if let picture = found.picture {
            attach { [keeper] in
                [
                    NewFile(
                        name: Attachable.pictureName(besides: keeper.files.map(\.name)),
                        contentType: "image/png", source: .bytes(bytes: picture))
                ]
            }
        }
        let promises = found.promises
        if !promises.isEmpty { attach(promises) }
        let urls = found.urls
        if !urls.isEmpty { attach(urls) }
    }

    @discardableResult
    func attach(_ urls: [URL]) -> Task<Void, Never> {
        // Another app's leave to read them, if they come with one.
        let scoped = urls.filter { $0.startAccessingSecurityScopedResource() }
        return keeper.add { [weak self] in
            await self?.add(urls)
            for url in scoped { url.stopAccessingSecurityScopedResource() }
        }
    }

    private func attach(_ files: @escaping @MainActor () -> [NewFile]) {
        keeper.add { [weak self] in
            var (added, refused) = (Added(), Refused())
            for file in files() { await self?.add(file, to: &added, or: &refused) }
            self?.tell(added, refused)
        }
    }

    /// They are written to a folder of ours, and that goes once each has been copied.
    func attach(_ promises: [any PromisedFiles]) {
        let folder = OpenedCopies.folder.appending(
            path: "Dropped \(UUID().uuidString)", directoryHint: .isDirectory)
        let files = receive(promises, in: folder, pause: promisePause)
        keeper.add { [weak self] in
            let received = await files()
            await self?.add(received.compactMap { try? $0.get() })
            if received.contains(where: { (try? $0.get()) == nil }) {
                self?.failures += 1
                self?.composer.explain("Something you dropped couldn’t be added. Try again.")
            }
            try? FileManager.default.removeItem(at: folder)
        }
    }

    /// Waits for all that is still being added. Returns whether all of it was, since there were this
    /// many `failures`, which must be read before anything else is waited for. If not, the line at
    /// the foot says why, and the window must stay for that to be read.
    func addsAll(since before: Int) async -> Bool {
        await keeper.addAll()
        return failures == before
    }

    private typealias Added = [AttachedFile]
    private typealias Refused = [(name: String, why: NotAttached)]

    /// Adds these one after another, and says how that went once all are done.
    private func add(_ urls: [URL]) async {
        var (added, refused) = (Added(), Refused())
        for url in urls {
            do {
                await add(try await NewFile.read(url), to: &added, or: &refused)
            } catch {
                refused.append((FileManager.default.displayName(atPath: url.path), .init(error)))
            }
        }
        tell(added, refused)
    }

    private func add(
        _ file: NewFile, to added: inout Added, or refused: inout Refused
    ) async {
        for same in keeper.files where same.name == file.name {
            if let path = keeper.path(of: same), await file.holdsSame(as: path) {
                refused.append((file.name, .already))
                return
            }
        }
        do {
            added.append(
                try await keeper.attach(
                    file.source, name: file.name, contentType: file.contentType))
        } catch {
            refused.append((file.name, .init(error)))
        }
    }

    private func tell(_ added: Added, _ refused: Refused) {
        if !added.isEmpty {
            offerUndo("Add \(added.count == 1 ? "Attachment" : "Attachments")") {
                $0.remove(added, by: "Add")
            }
            announce(added.count == 1 ? "\(added[0].name) added" : "\(added.count) files added")
        }
        guard !refused.isEmpty else { return }
        failures += 1
        // Each reason once, with the files it is for. What there is room for is said as it is now.
        var reasons: [(why: NotAttached, names: [String])] = []
        for (name, why) in refused {
            var why = why
            if case .tooLarge(let room) = why {
                why = .tooLarge(room: added.isEmpty ? room : min(room, keeper.room))
            }
            let at = reasons.firstIndex {
                if case (.tooLarge, .tooLarge) = ($0.why, why) { return true }
                return $0.why == why
            }
            if let at { reasons[at].names.append(name) } else { reasons.append((why, [name])) }
        }
        composer.explain(reasons.map { $0.why.text(of: $0.names) }.joined(separator: " "))
    }

    /// Takes these out of the draft. Undoing that puts each back where it was. `action` is what the
    /// Edit menu calls it.
    private func remove(_ files: [AttachedFile], by action: String = "Remove") {
        let places = keeper.files.enumerated().filter { files.contains($0.element) }
        guard !places.isEmpty else { return }
        offerUndo("\(action) \(files.count == 1 ? "Attachment" : "Attachments")") {
            $0.putBack(places.map { ($0.element, $0.offset) }, by: action)
        }
        for (_, file) in places { keeper.remove(file) }
        announce(files.count == 1 ? "\(files[0].name) removed" : "\(files.count) files removed")
    }

    private func putBack(_ places: [(file: AttachedFile, at: Int)], by action: String) {
        let files = places.map(\.file)
        offerUndo("\(action) \(files.count == 1 ? "Attachment" : "Attachments")") {
            $0.remove(files, by: action)
        }
        for (file, at) in places { keeper.restore(file, at: at) }
        announce(files.count == 1 ? "\(files[0].name) added" : "\(files.count) files added")
    }

    /// For whatever has the keyboard and takes no typing, such as the files or the quote. A field has
    /// its own.
    func windowWillReturnUndoManager(_ window: NSWindow) -> UndoManager? { composer.textView.undo }

    /// In with what was typed, so that Undo goes back through both in turn.
    private func offerUndo(
        _ name: String, _ undoing: @escaping @MainActor (ComposerWindowController) -> Void
    ) {
        composer.textView.breakUndoCoalescing()
        let undo = composer.textView.undo
        undo.registerUndo(withTarget: self) { controller in
            MainActor.assumeIsolated { undoing(controller) }
        }
        undo.setActionName(name)
    }

    /// The draft's own file that this line is for.
    private func attached(_ listed: ListedFile) -> AttachedFile? {
        keeper.files.first { $0.id.uuidString == listed.id }
    }

    /// A copy of the file to look at, made once.
    private func copy(of file: AttachedFile) async -> URL? {
        // Another app can have moved it since.
        if let copy = copies[file.id], (try? copy.checkResourceIsReachable()) == true {
            return copy
        }
        guard let path = keeper.path(of: file) else { return nil }
        let name = AttachmentName(file.name, contentType: file.contentType)
        let copy = try? await OpenedCopies.make(of: path, called: name)
        copies[file.id] = copy
        return copy
    }

    private func open(_ file: AttachedFile) {
        Task {
            guard let copy = await copy(of: file), await openCopy(copy) else {
                let name = file.name.shortenedInside(to: 40)
                return composer.explain("“\(name)” can’t be opened. No app here may know its kind.")
            }
        }
    }

    /// Shows how far a large upload has got, once it has gone on for a while.
    private func showUpload() {
        guard let upload = keeper.upload else {
            showingUpload?.cancel()
            (showingUpload, showsUpload) = (nil, false)
            return composer.show(nil as DraftUpload?)
        }
        if showsUpload { return composer.show(upload) }
        guard showingUpload == nil else { return }
        showingUpload = Task { [weak self, uploadPause] in
            guard (try? await uploadPause()) != nil, !Task.isCancelled, let self else { return }
            showsUpload = true
            composer.show(keeper.upload)
        }
    }

    /// Lets nothing more be typed until as many `release()`s.
    func hold() { holds += 1 }

    func release() { holds -= 1 }

    // MARK: - Closing

    /// It closes once all of it is kept, which takes a moment. If that can't be, it asks.
    func windowShouldClose(_ sender: NSWindow) -> Bool {
        Task { await finishAndClose() }
        return false
    }

    /// Closes it once all that has been typed is kept, or the person agrees to lose what can't be.
    /// Returns whether it closed. `beforeClosing` runs after the answer, and only for whoever began
    /// to close it. If that is to delete the draft, text too large to save is lost too, and the
    /// window stays if there is nothing of the draft to delete by then: its line says why.
    @discardableResult
    func finishAndClose(
        deleting: Bool = false, beforeClosing: @escaping @MainActor () -> Void = {}
    ) async -> Bool {
        if let closing { return await closing.value }
        let before = failures
        let task = Task {
            hold()
            guard await addsAll(since: before) || deleting else {
                closing = nil
                release()
                return false
            }
            await keeper.finishToLeave()
            // Read before the question, since what comes later wasn't agreed to.
            let agreed = loss != .nothing
            // Another Device can replace it as it is saved, or while the question is up.
            let mayGo = { [keeper] in !deleting || keeper.canGoToTrash }
            if mayGo(), await answer(deleting: deleting), hasClosed || mayGo() {
                // Signing out can have closed it meanwhile.
                guard !hasClosed else { return true }
                let mayLose = agreed || deleting && keeper.status == .tooLarge
                beforeClosing()
                if agreed { await forgetIfUnreachable() }
                // If the sign-in has just ended, text that was on its way may be lost after all.
                let closes = await window?.closeFromRunLoop { mayLose || self.loss == .nothing }
                if closes != false { return true }
            }
            // First, since the toolbar is looked at again as the window takes text.
            closing = nil
            release()
            return false
        }
        closing = task
        return await task.value
    }

    /// Forgets a draft that nobody could find again, once the person has agreed to that. Otherwise
    /// it would count for ever among what signing out loses.
    func forgetIfUnreachable() async {
        if loss == .wayBack { await keeper.discard() }
    }

    /// What closing it now would lose. One that has closed has nothing left to ask about.
    var loss: DraftKeeper.Loss { hasClosed ? .nothing : keeper.loss }

    /// Whether nothing would be lost, or the person agrees that it is. They agree to this one
    /// attempt: another asks again. If it is being closed already, what comes of that is the
    /// answer.
    func agreesToLoss() async -> Bool {
        if let closing { return await closing.value }
        return await answer()
    }

    private func answer(deleting: Bool = false) async -> Bool {
        guard loss != .nothing || deleting && keeper.status == .tooLarge else { return true }
        if let question { return await question.value }
        let task = Task {
            defer { question = nil }
            // Closing it ends the question, and leaves nothing to lose.
            return await ask(deleting: deleting) || hasClosed
        }
        question = task
        return await task.value
    }

    private func ask(deleting: Bool) async -> Bool {
        // It can have closed since it was to be asked.
        guard let window, !hasClosed else { return true }
        let alert = NSAlert()
        alert.alertStyle = .warning
        var action = "Close Without Saving"
        switch keeper.loss {
        case .nothing:
            guard deleting else { return true }
            alert.messageText = "Delete this draft without its latest text?"
            alert.informativeText =
                "The latest text is too large to save, so it will be lost. What was saved before "
                + "goes to Trash. To keep your text, cancel, and \(makeRoom) or copy it "
                + "somewhere safe."
            action = "Delete Draft"
        case .wayBack:
            alert.messageText = "Close this draft for good?"
            alert.informativeText =
                "It couldn’t be saved to Drafts, so you can’t open it again once it’s closed. To "
                + "keep your text, cancel, and \(makeRoom) or copy it somewhere safe."
        case .text:
            alert.messageText = "Close this draft without saving it?"
            alert.informativeText =
                "Posthouse couldn’t save all of it. To keep your text, cancel, and copy it "
                + "somewhere safe."
        }
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        let button = alert.addButton(withTitle: action)
        button.hasDestructiveAction = true
        button.tag = Self.agreed
        return await ask(alert, window).rawValue == Self.agreed
    }

    private var makeRoom: String { keeper.files.isEmpty ? "make it shorter" : "remove a file" }

    /// A button's tag is what the alert answers with.
    static let agreed = 1

    func windowWillClose(_ notification: Notification) {
        hasClosed = true
        window?.saveFrame(usingName: "Composer")
        showingUpload?.cancel()
        // The way to put them back goes with it.
        Task { [keeper] in await keeper.forgetRemovedFiles() }
        onClose()
    }

    // MARK: - Sending

    private var canSend: Bool {
        closing == nil && composer.isEditable && window?.attachedSheet == nil
    }

    /// Sends it from the menu or the toolbar. A key held down goes on asking, and the second click
    /// of a double one asks again, so only the first is heard.
    @objc func sendDraft(_ sender: Any?) {
        if let event = currentEvent(), event.type == .keyDown, event.isARepeat { return }
        send()
    }

    /// Sends it, and closes the window at once. If it can't go, the window stays and says why. From
    /// here on nothing can be typed, so what goes is what the person saw. Returns whether it was
    /// sent, or nil if it can't be asked for now.
    @discardableResult
    func send() -> Task<Bool, Never>? {
        guard canSend else { return nil }
        composer.forgetProblems()
        guard !composer.isComposing else {
            // As it shows, the word may be half of what the person means.
            composer.explain("Finish the word you’re typing, then send.")
            return nil
        }
        hold()
        let before = failures
        let sending = Task {
            let problem = await sendNow(since: before)
            if problem == nil {
                announce(keeper.sentText)
                await window?.closeFromRunLoop()
                return true
            }
            closing = nil
            release()
            problem?()
            return false
        }
        closing = sending
        window?.toolbar?.validateVisibleItems()
        return sending
    }

    /// Sends it, and returns nil, or what says why it wasn't once the window takes text again.
    /// `before` is how many `failures` there were as it was asked for.
    private func sendNow(since before: Int) async -> (() -> Void)? {
        // What is still being copied goes with it. If some of it can't, the line below says so.
        guard await addsAll(since: before) else { return {} }
        let content = composer.content
        if let refusal = refusal(content) { return { [composer] in composer.show(refusal) } }
        let subject = content.subject.trimmingCharacters(in: .whitespacesAndNewlines)
        if subject.isEmpty, !goesWithoutSubject {
            guard await agreesToNoSubject() else {
                return { [composer] in
                    composer.view.window?.makeFirstResponder(composer.subject.textView)
                }
            }
            goesWithoutSubject = true
        }
        let was = keeper.status
        var outcome = await keeper.send()
        if outcome == .refused(.alreadySent) {
            // Every time, since saying no changes nothing.
            guard await agreesToSecondCopy() else { return {} }
            outcome = await keeper.send(again: true)
        }
        switch outcome {
        case .sent: return nil
        case .refused(let refusal): return { [composer] in composer.show(refusal) }
        case .failed:
            // The line below may say something worse, such as that the text isn't safe. VoiceOver
            // has heard it, unless it was there already.
            if keeper.status.isWarning, keeper.status != .here {
                let isNew = keeper.status != was
                return { [composer] in if !isNew { composer.repeatWarning() } }
            }
            return { [composer] in
                composer.explain("Posthouse couldn’t send this. It’s still here, so try again.")
            }
        }
    }

    private func agreesToNoSubject() async -> Bool {
        guard let window, !hasClosed else { return false }
        let alert = NSAlert()
        alert.messageText = "Send this message without a subject?"
        alert.informativeText = "A subject helps people find your message and see what it’s about."
        alert.addButton(withTitle: "Send Without Subject").tag = Self.agreed
        alert.addButton(withTitle: "Cancel")
        alert.ignoreHeldSpace()
        return await ask(alert, window).rawValue == Self.agreed
    }

    /// The window may have been open since before anyone could tell that it had been sent.
    private func agreesToSecondCopy() async -> Bool {
        guard let window, !hasClosed else { return false }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Send this message a second time?"
        alert.informativeText =
            "It was already sent, perhaps from another device. If you send it again, the people "
            + "it’s to may get it twice. To see what was sent, cancel, and look in Sent."
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        alert.addButton(withTitle: "Send Again").tag = Self.agreed
        alert.ignoreHeldSpace()
        return await ask(alert, window).rawValue == Self.agreed
    }

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [.flexibleSpace, .attach, .send]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        toolbarDefaultItemIdentifiers(toolbar)
    }

    func toolbar(
        _ toolbar: NSToolbar, itemForItemIdentifier itemIdentifier: NSToolbarItem.Identifier,
        willBeInsertedIntoToolbar flag: Bool
    ) -> NSToolbarItem? {
        let item = NSToolbarItem(itemIdentifier: itemIdentifier)
        if itemIdentifier == .attach {
            item.label = "Attach"
            item.toolTip = "Attach files"
            item.image = NSImage(
                systemSymbolName: "paperclip", accessibilityDescription: "Attach files")
            item.isBordered = true
            item.target = self
            item.action = #selector(attachFiles(_:))
            return item
        }
        guard itemIdentifier == .send else { return nil }
        item.label = "Send"
        item.toolTip = "Send"
        item.image = NSImage(systemSymbolName: "paperplane", accessibilityDescription: "Send")
        item.isBordered = true
        // The one thing to do here once it is written.
        item.style = .prominent
        item.target = self
        item.action = #selector(sendDraft(_:))
        return item
    }

    func validateToolbarItem(_ item: NSToolbarItem) -> Bool {
        item.itemIdentifier == .attach ? canAttach : canSend
    }

    // MARK: - Commands

    @objc func newMessage(_ sender: Any?) { onNewMessage() }

    /// Saves it now, for those who are used to asking.
    @objc func saveDraft(_ sender: Any?) {
        Task { await keeper.finish() }
    }

    /// The Message menu's Delete, which here is for the draft.
    @objc func trashThread(_ sender: Any?) {
        guard canDelete else { return }
        onDelete()
    }

    private var canDelete: Bool { closing == nil && keeper.canBeDeleted }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        switch menuItem.action {
        case #selector(sendDraft(_:)): return canSend
        case #selector(attachFiles(_:)): return canAttach
        case #selector(saveDraft(_:)): return ![.new, .ended].contains(keeper.status)
        case #selector(trashThread(_:)):
            menuItem.title = "Delete Draft"
            return canDelete
        default: return true
        }
    }
}

extension NSToolbarItem.Identifier {
    static let attach = Self("Attach")
    static let send = Self("Send")
}
