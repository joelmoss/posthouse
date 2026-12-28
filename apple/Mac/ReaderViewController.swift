import AppKit
import PosthouseShared

/// The reader: the opened Thread's subject, then each of its Messages,
/// oldest first, in one scroll view. An open Message has a native header and
/// its own web view; a closed one is a single line, opened by a click.
@MainActor
final class ReaderViewController: NSViewController {
    let reader: Reader
    let scrollView = NSScrollView()
    let documentView = ReaderDocumentView()
    private let session: Session
    private let stack = NSStackView()
    private let subject = NSTextField(wrappingLabelWithString: "")
    private let nothingOpen = NSTextField(labelWithString: "No Thread Selected")
    private(set) var messageViews: [MessageView] = []
    /// Opens a web link clicked in a body.
    private let openURL: @MainActor (URL) -> Void
    /// The Thread the views show, and the side of Trash it was opened from, so another opens at its
    /// top.
    private var shownThread: (mailbox: Uuid, id: Uuid, fromTrash: Bool)?
    private var noting: Task<Void, Never>?
    /// Called when the Thread shown, or its Messages, may have changed.
    var onChange: () -> Void = {}
    /// Stands for the Thread's Messages on the other side of Trash.
    let othersLine = OthersLine()
    /// What is done with the Messages' attachments.
    let files: ReceivedFiles
    /// What a Message's header says. A test fixes the time and the place.
    var headerText: (Message, _ primaryAddress: String?) -> MessageHeaderText = {
        MessageHeaderText($0, primaryAddress: $1)
    }
    /// Which of the Messages can be moved to the other side of Trash, and into Junk or out of it.
    var movable: () -> MailActions.Movable = { .init() }
    /// Moves one of the Messages.
    var onMove: (MailMove, Uuid) -> Void = { _, _ in }
    /// Opens a draft to be written.
    var onEditDraft: (Uuid) -> Void = { _ in }
    /// Asks to delete a Message for good.
    var onDeleteForever: (Uuid) -> Void = { _ in }
    /// Called when the Thread's last Message goes while the reader has the keyboard, which it can't
    /// keep.
    var onEmptied: () -> Void = {}
    /// Whether the person can see any of the window. Tests, whose windows never show, say so.
    var windowIsVisible: (NSWindow?) -> Bool = {
        $0?.occlusionState.contains(.visible) ?? false
    }

    init(
        session: Session, reader: Reader,
        openURL: @escaping @MainActor (URL) -> Void = { NSWorkspace.shared.open($0) }
    ) {
        self.session = session
        self.reader = reader
        self.openURL = openURL
        files = ReceivedFiles(attachments: reader.attachments)
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func loadView() {
        subject.font = .systemFont(ofSize: 20, weight: .semibold)
        subject.textColor = .labelColor
        subject.isSelectable = true
        subject.setAccessibilityRole(.staticText)

        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 0
        stack.edgeInsets = NSEdgeInsets(top: 0, left: 0, bottom: 24, right: 0)
        stack.translatesAutoresizingMaskIntoConstraints = false

        add(makeHeading(), at: 0)
        add(othersLine, at: 1)
        othersLine.onClick = { [weak self] in self?.reader.toggleOthers() }

        documentView.translatesAutoresizingMaskIntoConstraints = false
        documentView.addSubview(stack)
        documentView.reader = reader

        scrollView.documentView = documentView
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false
        scrollView.automaticallyAdjustsContentInsets = true

        nothingOpen.font = .preferredFont(forTextStyle: .title3)
        nothingOpen.textColor = .tertiaryLabelColor

        let view = NSView()
        for subview in [scrollView, nothingOpen] as [NSView] {
            subview.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(subview)
        }
        let clip = scrollView.contentView
        NSLayoutConstraint.activate([
            scrollView.topAnchor.constraint(equalTo: view.topAnchor),
            scrollView.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            scrollView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            documentView.topAnchor.constraint(equalTo: clip.topAnchor),
            documentView.leadingAnchor.constraint(equalTo: clip.leadingAnchor),
            documentView.widthAnchor.constraint(equalTo: clip.widthAnchor),
            stack.topAnchor.constraint(equalTo: documentView.topAnchor),
            stack.leadingAnchor.constraint(equalTo: documentView.leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: documentView.trailingAnchor),
            stack.bottomAnchor.constraint(equalTo: documentView.bottomAnchor),
            nothingOpen.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            nothingOpen.centerYAnchor.constraint(equalTo: view.centerYAnchor),
        ])
        self.view = view

        reader.onReload = { [weak self] in self?.reload() }
        reader.onMessageChange = { [weak self] id in
            self?.messageViews.first { $0.messageID == id }?.update()
            self?.noteOnScreen()
        }
        reader.attachments.onChange = { [weak self] in
            for view in self?.messageViews ?? [] { view.showAttachments() }
        }

        // Whatever moves a body on or off the screen: a scroll, a new height or size, or the
        // window being covered, closed or put in the Dock.
        clip.postsBoundsChangedNotifications = true
        documentView.postsFrameChangedNotifications = true
        for (name, object) in [
            (NSView.boundsDidChangeNotification, clip),
            (NSView.frameDidChangeNotification, documentView),
            (NSWindow.didChangeOcclusionStateNotification, nil),
        ] as [(Notification.Name, NSView?)] {
            NotificationCenter.default.addObserver(
                self, selector: #selector(somethingMoved(_:)), name: name, object: object)
        }
        reload()
    }

    override func viewDidLayout() {
        super.viewDidLayout()
        noteOnScreen()
    }

    @objc private func somethingMoved(_ notification: Notification) {
        noteOnScreen()
    }

    /// Tells the reader which bodies are on screen, once the layout under way has placed them all.
    /// A pane hears that it has moved before what is in it has.
    private func noteOnScreen() {
        guard noting == nil else { return }
        noting = Task { [weak self] in
            guard let self else { return }
            self.noting = nil
            self.view.layoutSubtreeIfNeeded()
            self.noteOnScreenNow()
        }
    }

    /// Those open, loaded, and with at least a line in view.
    private func noteOnScreenNow() {
        guard windowIsVisible(view.window) else {
            reader.onScreen = []
            return
        }
        reader.onScreen = Set(messageViews.filter(\.bodyIsInView).map(\.messageID))
    }

    // MARK: - Showing the Thread

    /// Builds a view for each Message, keeping those it already has where they are. An open body
    /// isn't loaded again when new mail joins the Thread, and the keyboard stays in the header or
    /// body that has it. If that goes, the reader keeps it.
    private func reload() {
        let readerHadKeyboard = responder(isIn: view)
        let hadKeyboard = responder(isIn: stack)
        let lineHadKeyboard = responder(isIn: othersLine)
        let thread = reader.shown.map {
            (mailbox: $0.mailboxID, id: $0.threadID, fromTrash: reader.openedFromTrash)
        }
        let newMailbox = thread?.mailbox != shownThread?.mailbox
        let newThread =
            newMailbox || thread?.id != shownThread?.id
            || thread?.fromTrash != shownThread?.fromTrash
        let sameSide = !newMailbox && thread?.fromTrash == shownThread?.fromTrash
        let still = sameSide ? messageInView() : nil
        shownThread = thread
        nothingOpen.isHidden = !reader.messages.isEmpty
        scrollView.isHidden = reader.messages.isEmpty
        subject.stringValue = reader.subject ?? ""
        othersLine.show(reader.othersText, open: reader.showsOthers)

        // Another Mailbox can have a draft with the same ID, and a view reads from its own.
        if newMailbox {
            for view in messageViews { view.removeFromSuperview() }
            messageViews = []
        }
        let before = Dictionary(uniqueKeysWithValues: messageViews.map { ($0.messageID, $0) })
        messageViews = reader.messages.map { message in
            let view =
                before[message.id]
                ?? MessageView(
                    message: message, reader: reader, files: files,
                    makeWebView: { [weak self] in
                        self?.makeWebView(for: message.id)
                    })
            view.onMove = { [weak self] in self?.onMove($0, message.id) }
            view.onEdit = { [weak self] in self?.onEditDraft(message.id) }
            view.onDeleteForever = { [weak self] in self?.onDeleteForever(message.id) }
            view.headerText = { [headerText, address = reader.primaryAddress] in
                headerText($0, address)
            }
            view.update()
            return view
        }
        let kept = Set(messageViews.map(\.messageID))
        for (id, view) in before where !kept.contains(id) {
            view.removeFromSuperview()
        }
        for (index, view) in messageViews.enumerated() {
            // The heading and the line for the others are first.
            let place = index + 2
            if stack.arrangedSubviews.dropFirst(place).first !== view { add(view, at: place) }
        }
        linkKeyViews()
        // AppKit gives the keyboard of a view that hides to another of its own choice.
        if readerHadKeyboard, reader.messages.isEmpty {
            onEmptied()
        } else if hadKeyboard, !responder(isIn: stack) || lineHadKeyboard && othersLine.isHidden {
            view.window?.makeFirstResponder(documentView)
        }
        if newThread, let still, kept.contains(still.view.messageID) {
            // The Message being read has moved to another Thread, so it holds still.
            view.layoutSubtreeIfNeeded()
            let clip = scrollView.contentView
            let y = still.view.convert(still.view.bounds, to: documentView).minY - still.offset
            clip.scroll(to: NSPoint(x: 0, y: max(y, -clip.contentInsets.top)))
            scrollView.reflectScrolledClipView(clip)
        } else if newThread {
            let clip = scrollView.contentView
            clip.scroll(to: NSPoint(x: 0, y: -clip.contentInsets.top))
            scrollView.reflectScrolledClipView(clip)
        }
        noteOnScreen()
        showMoves()
        onChange()
    }

    /// The topmost Message in view, and how far down the reader it starts.
    private func messageInView() -> (view: MessageView, offset: CGFloat)? {
        let top = scrollView.contentView.bounds.minY
        for view in messageViews {
            let frame = view.convert(view.bounds, to: documentView)
            if frame.maxY > top { return (view, frame.minY - top) }
        }
        return nil
    }

    private func responder(isIn view: NSView) -> Bool {
        (self.view.window?.firstResponder as? NSView)?.isDescendant(of: view) ?? false
    }

    /// The Message with the keyboard, in its header or its body. When the reader has the keyboard
    /// and shows only one Message, it is that.
    var messageWithKeyboard: Message? {
        guard responder(isIn: view) else { return nil }
        let id = messageViews.first(where: responder(isIn:))?.messageID
        let only = reader.messages.count == 1 ? reader.messages.first : nil
        return reader.messages.first { $0.id == id } ?? only
    }

    /// The attachments that a command is for: those of the Message with the keyboard, or of the
    /// newest that shows some.
    var attachmentsInUse: MessageAttachmentsView? {
        let shown = messageViews.filter { !$0.attachments.isHidden }
        let withKeyboard = shown.first { responder(isIn: $0) }
        return withKeyboard?.attachments ?? shown.last?.attachments
    }

    /// Turns each Message's buttons on or off. One that had the keyboard gives it to the reader as
    /// it goes off.
    func showMoves() {
        let movable = movable()
        for view in messageViews {
            for (button, movable) in [
                (view.moveButton, movable.trash), (view.junkButton, movable.junk),
            ] {
                let hadKeyboard = responder(isIn: button)
                button.isEnabled = movable.contains(view.messageID)
                if hadKeyboard, !button.isEnabled {
                    view.window?.makeFirstResponder(documentView)
                }
            }
        }
    }

    /// The subject, above the first Message.
    private func makeHeading() -> NSView {
        let heading = NSView()
        subject.translatesAutoresizingMaskIntoConstraints = false
        heading.addSubview(subject)
        NSLayoutConstraint.activate([
            subject.topAnchor.constraint(equalTo: heading.topAnchor, constant: 18),
            subject.bottomAnchor.constraint(equalTo: heading.bottomAnchor, constant: -10),
            subject.leadingAnchor.constraint(equalTo: heading.leadingAnchor, constant: 20),
            subject.trailingAnchor.constraint(equalTo: heading.trailingAnchor, constant: -20),
        ])
        return heading
    }

    private func add(_ view: NSView, at index: Int) {
        view.translatesAutoresizingMaskIntoConstraints = false
        stack.insertArrangedSubview(view, at: index)
        view.widthAnchor.constraint(equalTo: stack.widthAnchor).isActive = true
    }

    private func makeWebView(for messageID: Uuid) -> MessageWebView? {
        guard let mailboxID = reader.shown?.mailboxID else { return nil }
        return session.makeMessageWebView(for: messageID, in: mailboxID, openURL: openURL)
    }

    /// Where Tab goes after the reader and its buttons, such as the
    /// sidebar.
    var nextKeyViewAfterReader: NSView? {
        didSet { linkKeyViews() }
    }

    /// Tab moves from the reader to the line for the others, then through each Message's buttons,
    /// such as "Load images", then on. Hidden ones are skipped.
    private func linkKeyViews() {
        var last: NSView = documentView
        for view in [othersLine] + messageViews.flatMap(\.keyViews) {
            last.nextKeyView = view
            last = view
        }
        last.nextKeyView = nextKeyViewAfterReader
    }
}

/// The reader's scrolling content. It takes the keyboard once a Thread is
/// shown, so Space, the arrows and Page Up and Down scroll it, `e` archives the
/// Thread, `#` deletes it, `!` marks a Message as Junk, `l` chooses a Label for the Thread, and `u`
/// and `s` mark it.
@MainActor
final class ReaderDocumentView: NSView, ChangesMail {
    var onMark: (MarkedFlag) -> Void = { _ in }
    var onArchive: () -> Void = {}
    var onDelete: () -> Void = {}
    var onJunk: () -> Void = {}
    var onLabel: () -> Void = {}
    /// The reader whose Thread this shows, which says whether there is
    /// anything to focus.
    weak var reader: Reader?
    private static let line: CGFloat = 40

    override var isFlipped: Bool { true }

    override var acceptsFirstResponder: Bool {
        reader?.messages.isEmpty == false
    }

    override func keyDown(with event: NSEvent) {
        let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            .subtracting([.capsLock, .numericPad, .function])
        if event.charactersIgnoringModifiers == " " && modifiers.subtracting(.shift).isEmpty {
            scroll(byPages: modifiers.contains(.shift) ? -1 : 1)
        } else if tookMailKey(event) {
            return
        } else {
            interpretKeyEvents([event])
        }
    }

    override func insertTab(_ sender: Any?) { window?.selectNextKeyView(self) }
    override func insertBacktab(_ sender: Any?) { window?.selectPreviousKeyView(self) }
    override func moveDown(_ sender: Any?) { scroll(by: Self.line) }
    override func moveUp(_ sender: Any?) { scroll(by: -Self.line) }
    override func scrollLineDown(_ sender: Any?) { scroll(by: Self.line) }
    override func scrollLineUp(_ sender: Any?) { scroll(by: -Self.line) }
    override func pageDown(_ sender: Any?) { scroll(byPages: 1) }
    override func pageUp(_ sender: Any?) { scroll(byPages: -1) }
    override func scrollPageDown(_ sender: Any?) { scroll(byPages: 1) }
    override func scrollPageUp(_ sender: Any?) { scroll(byPages: -1) }
    override func scrollToBeginningOfDocument(_ sender: Any?) {
        scroll(by: -.greatestFiniteMagnitude)
    }
    override func scrollToEndOfDocument(_ sender: Any?) { scroll(by: .greatestFiniteMagnitude) }
    override func moveToBeginningOfDocument(_ sender: Any?) {
        scroll(by: -.greatestFiniteMagnitude)
    }
    override func moveToEndOfDocument(_ sender: Any?) { scroll(by: .greatestFiniteMagnitude) }

    /// Unhandled keys go up the chain rather than beeping here.
    override func doCommand(by selector: Selector) {
        if responds(to: selector) {
            perform(selector, with: nil)
        } else {
            nextResponder?.doCommand(by: selector)
        }
    }

    private func scroll(byPages pages: CGFloat) {
        guard let clip = enclosingScrollView?.contentView else { return }
        // A page keeps a line of what was in view, as a browser does.
        scroll(by: pages * max(clip.bounds.height - Self.line, Self.line), animated: true)
    }

    /// Scrolls by `delta`. Only pages animate: a held arrow key repeats
    /// faster than an animation ends, which would cut each step short.
    private func scroll(by delta: CGFloat, animated: Bool = false) {
        guard let scrollView = enclosingScrollView else { return }
        let clip = scrollView.contentView
        let top = -clip.contentInsets.top
        let bottom = max(top, bounds.height - clip.bounds.height + clip.contentInsets.bottom)
        let y = min(max(clip.bounds.minY + delta, top), bottom)
        let origin = NSPoint(x: clip.bounds.minX, y: y)
        if animated {
            clip.animator().setBoundsOrigin(origin)
        } else {
            clip.setBoundsOrigin(origin)
        }
        scrollView.reflectScrolledClipView(clip)
    }
}

/// One Message in the reader: its header, then, while it is open, its
/// attachments, the bar over hidden remote images and its body.
@MainActor
final class MessageView: NSView, NSMenuDelegate {
    let messageID: Uuid
    var headerText: (Message) -> MessageHeaderText = {
        MessageHeaderText($0, primaryAddress: nil)
    }
    /// The body, made when the Message opens and dropped when it closes.
    private(set) var webView: MessageWebView?
    let remoteBar = RemoteImagesBar()
    /// Says that the Message waits to be sent, open or closed.
    let sendingBar = SendingBar()
    let attachments: MessageAttachmentsView
    /// Moves the Message to Trash, or out of it, while it is open.
    let moveButton = MoveButton()
    /// Marks the Message as Junk, or as not Junk, while it is open and out of Trash.
    let junkButton = MoveButton()
    /// Opens a draft to be written.
    let editButton = NSButton(title: "Edit Draft", target: nil, action: nil)
    var onMove: (MailMove) -> Void = { _ in }
    var onEdit: () -> Void = {}
    var onDeleteForever: () -> Void = {}

    private var message: Message
    private weak var reader: Reader?
    private let makeWebView: () -> MessageWebView?
    let header = MessageHeaderView()
    private let stack = NSStackView()
    private let bodyState = BodyStateView()
    private let separator = NSBox()
    private var webHeight: NSLayoutConstraint?
    /// The body the web view shows, so the same one isn't shown again.
    private var shownBody: Body?

    init(
        message: Message, reader: Reader, files: ReceivedFiles,
        makeWebView: @escaping () -> MessageWebView?
    ) {
        attachments = MessageAttachmentsView(actions: files)
        self.message = message
        self.messageID = message.id
        self.reader = reader
        self.makeWebView = makeWebView
        super.init(frame: .zero)

        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 0
        stack.translatesAutoresizingMaskIntoConstraints = false
        separator.boxType = .separator
        separator.translatesAutoresizingMaskIntoConstraints = false
        addSubview(separator)
        addSubview(stack)
        NSLayoutConstraint.activate([
            separator.topAnchor.constraint(equalTo: topAnchor),
            separator.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 20),
            separator.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -20),
            stack.topAnchor.constraint(equalTo: separator.bottomAnchor),
            stack.leadingAnchor.constraint(equalTo: leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: trailingAnchor),
            stack.bottomAnchor.constraint(equalTo: bottomAnchor),
        ])
        for view in [header, sendingBar, attachments, remoteBar, bodyState] as [NSView] {
            add(view)
        }
        for (place, button) in [moveButton, junkButton].enumerated() {
            button.onMove = { [weak self] in self?.onMove($0) }
            button.translatesAutoresizingMaskIntoConstraints = false
            // Over the header rather than in it: the header is one element to VoiceOver.
            addSubview(button)
            NSLayoutConstraint.activate([
                button.centerXAnchor.constraint(
                    equalTo: header.trailingAnchor,
                    constant: -MessageHeaderView.buttonInset
                        - CGFloat(place) * MessageHeaderView.buttonPitch),
                button.centerYAnchor.constraint(equalTo: header.firstLine),
            ])
        }

        // In place of the button for Junk, which a draft hasn't.
        editButton.bezelStyle = .accessoryBarAction
        editButton.controlSize = .small
        editButton.image = NSImage(
            systemSymbolName: "square.and.pencil", accessibilityDescription: nil)
        editButton.imagePosition = .imageOnly
        editButton.showsBorderOnlyWhileMouseInside = true
        editButton.contentTintColor = .secondaryLabelColor
        editButton.toolTip = "Edit Draft"
        editButton.setAccessibilityLabel("Edit Draft")
        editButton.target = self
        editButton.action = #selector(edit)
        editButton.translatesAutoresizingMaskIntoConstraints = false
        addSubview(editButton)
        NSLayoutConstraint.activate([
            editButton.centerXAnchor.constraint(equalTo: junkButton.centerXAnchor),
            editButton.centerYAnchor.constraint(equalTo: junkButton.centerYAnchor),
        ])

        let menu = NSMenu()
        menu.autoenablesItems = false
        menu.delegate = self
        header.menu = menu

        header.onClick = { [weak self] in
            guard let self else { return }
            self.reader?.toggle(self.messageID)
        }
        remoteBar.onLoad = { [weak self] in
            guard let self else { return }
            self.reader?.loadImages(of: self.messageID)
        }
        bodyState.onRetry = { [weak self] in
            guard let self else { return }
            self.reader?.retry(self.messageID)
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    @objc private func edit() { onEdit() }

    /// What can be done to the Message while it is open. Deleting it for good is offered here and
    /// in the menu bar, by name, and has no button: one beside the others would look like theirs,
    /// and it can't be undone.
    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        if !editButton.isHidden {
            menu.addItem(MenuItem("Edit Draft") { [weak self] in self?.onEdit() })
        }
        for button in [moveButton, junkButton] where !button.isHidden {
            guard let move = button.move else { continue }
            // It does what it said, even if the Message has moved since.
            let item = MenuItem(move.title(oneMessage: true)) { [weak self] in self?.onMove(move) }
            item.isEnabled = button.isEnabled
            menu.addItem(item)
        }
        guard moveButton.move == .takeOutOfTrash, !moveButton.isHidden else { return }
        menu.addItem(.separator())
        let title = DeleteForeverAlert.title(oneMessage: true)
        let item = MenuItem(title) { [weak self] in self?.onDeleteForever() }
        item.isEnabled = moveButton.isEnabled
        menu.addItem(item)
    }

    /// Whether at least a line of the body is in view, in a window that may not be.
    var bodyIsInView: Bool {
        guard let webView, !webView.isHidden else { return false }
        let line = min(20, webView.bounds.height)
        // A view doesn't clip to its bounds, so the visible rect can lie outside them.
        return line > 0 && webView.visibleRect.intersection(webView.bounds).height >= line
    }

    /// The buttons Tab can reach, in order.
    var keyViews: [NSView] {
        [
            header, junkButton, editButton, moveButton, attachments.saveButton,
            attachments.list.table, attachments.moreButton, remoteBar.button, bodyState.retry,
        ]
    }

    /// Shows what the buttons do.
    private func showMoves(_ reader: Reader) {
        let (open, inTrash) = (reader.isOpen(messageID), reader.isInTrash(message))
        moveButton.isHidden = !open
        moveButton.offer(.trash(of: inTrash))
        let isDraft = reader.isDraft(message)
        editButton.isHidden = !open || !isDraft
        junkButton.isHidden =
            !open || inTrash || isDraft || message.isSending || !reader.hasJunk
        junkButton.offer(.junk(of: reader.isInJunk(message)))
    }

    /// Shows what is attached and how each is getting on, while the Message is open.
    func showAttachments() {
        guard let reader, let mailboxID = reader.shown?.mailboxID, reader.isOpen(messageID) else {
            return attachments.clear()
        }
        attachments.show(message, in: mailboxID)
    }

    /// Shows the Message as the reader has it now.
    func update() {
        guard let reader else { return }
        if let current = reader.messages.first(where: { $0.id == messageID }) {
            message = current
        }
        let open = reader.isOpen(messageID)
        header.show(
            headerText(message), snippet: message.snippet, inTrash: reader.isInTrash(message),
            inJunk: reader.isInJunk(message), isSending: message.isSending,
            hasAttachments: !message.attachments.isEmpty, open: open,
            canClose: reader.messages.count > 1)
        sendingBar.show(reader.sendingText(of: message))
        showMoves(reader)
        remoteBar.isHidden = !open || !reader.hidesRemoteContent(of: messageID)
        showAttachments()

        guard open else {
            dropWebView()
            bodyState.isHidden = true
            return
        }
        switch reader.body(of: messageID) {
        case .loaded(let body):
            showBody(body)
        case .failed(let failure):
            dropWebView()
            bodyState.show(failure)
        case .loading, nil:
            // A body already shown stays while another loads.
            if webView == nil { bodyState.showLoading() }
        }
    }

    private func showBody(_ body: Body) {
        let webView = webView ?? addWebView()
        guard let webView else { return }
        guard body != shownBody else { return }
        shownBody = body
        // Hidden until it has measured its content, so it never shows at a
        // wrong height.
        if webView.contentHeight == nil {
            bodyState.showLoading()
        }
        webView.show(body.html)
    }

    private func addWebView() -> MessageWebView? {
        guard let webView = makeWebView() else { return nil }
        self.webView = webView
        webView.isHidden = true
        add(webView)
        let height = webView.heightAnchor.constraint(equalToConstant: 0)
        height.isActive = true
        webHeight = height
        webView.onHeightChange = { [weak self, weak webView] height in
            guard let self, let webView else { return }
            self.webHeight?.constant = height
            webView.isHidden = false
            self.bodyState.isHidden = true
        }
        return webView
    }

    private func dropWebView() {
        guard let webView else { return }
        stack.removeArrangedSubview(webView)
        webView.removeFromSuperview()
        self.webView = nil
        webHeight = nil
        shownBody = nil
    }

    private func add(_ view: NSView) {
        view.translatesAutoresizingMaskIntoConstraints = false
        stack.addArrangedSubview(view)
        view.widthAnchor.constraint(equalTo: stack.widthAnchor).isActive = true
    }
}

/// A button over an open Message's header that moves the Message.
@MainActor
final class MoveButton: NSButton {
    var onMove: (MailMove) -> Void = { _ in }
    /// What it offers, and does even if the Message has moved since.
    private(set) var move: MailMove?

    init() {
        super.init(frame: .zero)
        bezelStyle = .accessoryBarAction
        showsBorderOnlyWhileMouseInside = true
        imagePosition = .imageOnly
        contentTintColor = .secondaryLabelColor
        target = self
        action = #selector(clicked)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    func offer(_ move: MailMove) {
        guard self.move != move else { return }
        self.move = move
        let title = move.title(oneMessage: true)
        image = NSImage(systemSymbolName: move.symbol, accessibilityDescription: title)
        toolTip = title
        setAccessibilityLabel(title)
    }

    @objc private func clicked() {
        if let move { onMove(move) }
    }
}

/// Something in the reader that a click, Return or Space presses, and that Tab reaches while it can
/// be. To VoiceOver it is one button.
@MainActor
class PressableView: NSView {
    var onClick: () -> Void = {}
    var canPress: Bool { true }
    /// Where the focus ring goes.
    var focusRing: NSRect { bounds.insetBy(dx: 12, dy: 4) }

    init() {
        super.init(frame: .zero)
        setAccessibilityElement(true)
        setAccessibilityRole(.button)
        focusRingType = .default
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func mouseUp(with event: NSEvent) {
        guard canPress, bounds.contains(convert(event.locationInWindow, from: nil)) else { return }
        onClick()
    }

    // Takes the click, so a drag starting here doesn't select text.
    override func mouseDown(with event: NSEvent) {}

    override var acceptsFirstResponder: Bool { canPress }

    override func keyDown(with event: NSEvent) {
        let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            .subtracting([.capsLock, .numericPad, .function])
        switch (event.charactersIgnoringModifiers, modifiers.isEmpty) {
        case ("\r", true), ("\u{3}", true), (" ", true): onClick()
        default: super.keyDown(with: event)
        }
    }

    override var focusRingMaskBounds: NSRect { focusRing }

    override func drawFocusRingMask() {
        NSBezierPath(roundedRect: focusRing, xRadius: 6, yRadius: 6).fill()
    }

    override func accessibilityPerformPress() -> Bool {
        guard canPress else { return false }
        onClick()
        return true
    }
}

/// A Message's header. Open, it names the sender, who it went to and when;
/// closed, it is one line: the sender, the snippet and the date. A click
/// opens or closes the Message.
@MainActor
final class MessageHeaderView: PressableView {
    private let sender = NSTextField(labelWithString: "")
    private let address = NSTextField(labelWithString: "")
    private let date = NSTextField(labelWithString: "")
    private let recipients = NSTextField(labelWithString: "")
    private let snippet = NSTextField(labelWithString: "")
    private let dot = UnreadDot()
    private let star = StarMark()
    private let trash = LabelMark(symbol: "trash")
    let junkMark = LabelMark(symbol: MailMove.junk.symbol)
    /// While the Message is closed. Open, it shows them.
    private let clip = LabelMark(symbol: "paperclip")
    /// Whether the Message can be opened or closed.
    private var canToggle = false
    override var canPress: Bool { canToggle }
    /// How far the middle of an open Message's last button is from the trailing edge.
    static let buttonInset: CGFloat = 26
    /// How far apart the middles of its buttons are.
    static let buttonPitch: CGFloat = 28
    /// The middle of the first line.
    var firstLine: NSLayoutYAxisAnchor { date.centerYAnchor }
    private var openConstraints: [NSLayoutConstraint] = []
    private var closedConstraints: [NSLayoutConstraint] = []

    override init() {
        super.init()
        sender.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
        for label in [address, date, recipients, snippet] {
            label.font = .systemFont(ofSize: NSFont.smallSystemFontSize + 1)
            label.textColor = .secondaryLabelColor
        }
        for label in [sender, address, recipients, snippet] {
            label.lineBreakMode = .byTruncatingTail
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        }
        address.setContentCompressionResistancePriority(.defaultLow - 1, for: .horizontal)
        snippet.setContentCompressionResistancePriority(.defaultLow - 1, for: .horizontal)
        date.setContentCompressionResistancePriority(.required, for: .horizontal)
        date.setContentHuggingPriority(.required, for: .horizontal)
        sender.setContentHuggingPriority(.required, for: .horizontal)
        address.setContentHuggingPriority(.defaultHigh, for: .horizontal)

        // Hidden ones take no room.
        let marks = NSStackView(views: [junkMark, trash, clip, star])
        marks.spacing = 6
        marks.setHuggingPriority(.required, for: .horizontal)
        for label in [sender, address, date, recipients, snippet, dot, marks] as [NSView] {
            label.translatesAutoresizingMaskIntoConstraints = false
            addSubview(label)
        }
        let inset: CGFloat = 20
        let shared = [
            sender.leadingAnchor.constraint(equalTo: leadingAnchor, constant: inset),
            sender.topAnchor.constraint(equalTo: topAnchor, constant: 12),
            date.firstBaselineAnchor.constraint(equalTo: sender.firstBaselineAnchor),
            dot.centerXAnchor.constraint(equalTo: leadingAnchor, constant: inset / 2),
            dot.centerYAnchor.constraint(equalTo: sender.centerYAnchor),
            dot.widthAnchor.constraint(equalToConstant: UnreadDot.size),
            dot.heightAnchor.constraint(equalToConstant: UnreadDot.size),
            marks.trailingAnchor.constraint(equalTo: date.leadingAnchor, constant: -6),
            marks.centerYAnchor.constraint(equalTo: date.centerYAnchor),
        ]
        NSLayoutConstraint.activate(shared)
        openConstraints = [
            // Clear of the buttons.
            date.trailingAnchor.constraint(
                equalTo: trailingAnchor, constant: -Self.buttonInset - Self.buttonPitch - 16),
            address.leadingAnchor.constraint(equalTo: sender.trailingAnchor, constant: 6),
            address.firstBaselineAnchor.constraint(equalTo: sender.firstBaselineAnchor),
            address.trailingAnchor.constraint(
                lessThanOrEqualTo: marks.leadingAnchor, constant: -6),
            recipients.leadingAnchor.constraint(equalTo: sender.leadingAnchor),
            recipients.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -inset),
            recipients.topAnchor.constraint(equalTo: sender.bottomAnchor, constant: 3),
            recipients.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -10),
        ]
        closedConstraints = [
            date.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -inset),
            snippet.leadingAnchor.constraint(equalTo: sender.trailingAnchor, constant: 8),
            snippet.firstBaselineAnchor.constraint(equalTo: sender.firstBaselineAnchor),
            snippet.trailingAnchor.constraint(
                lessThanOrEqualTo: marks.leadingAnchor, constant: -6),
            sender.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -12),
        ]
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Shows the Message open or as one line. `canClose` is false for a
    /// Thread's only Message, which stays open.
    func show(
        _ text: MessageHeaderText, snippet: String, inTrash: Bool, inJunk: Bool, isSending: Bool,
        hasAttachments: Bool, open: Bool, canClose: Bool
    ) {
        sender.stringValue = text.sender
        address.stringValue = text.senderAddress.map { "<\($0)>" } ?? ""
        date.stringValue = open ? text.date : text.shortDate
        recipients.stringValue = [text.to.map { "To: \($0)" }, text.cc.map { "Cc: \($0)" }]
            .compactMap { $0 }.joined(separator: "   ")
        self.snippet.stringValue = snippet
        dot.isHidden = !text.unread
        star.isHidden = !text.starred
        trash.isHidden = !inTrash
        junkMark.isHidden = !inJunk
        clip.isHidden = open || !hasAttachments
        address.isHidden = !open
        recipients.isHidden = !open
        self.snippet.isHidden = open
        NSLayoutConstraint.deactivate(open ? closedConstraints : openConstraints)
        NSLayoutConstraint.activate(open ? openConstraints : closedConstraints)
        canToggle = !open || canClose
        let marks = [
            text.unread ? "Unread" : nil, text.starred ? "Starred" : nil,
            inTrash ? "In Trash" : nil, inJunk ? "In Junk" : nil,
            isSending ? "Waiting to send" : nil,
            hasAttachments ? "Has attachments" : nil,
        ]
        let about: [String?]
        if open {
            about = [text.sender, text.to.map { "to \($0)" }, text.date]
        } else {
            about = [text.sender, text.shortDate, snippet]
        }
        setAccessibilityLabel((marks + about).compactMap(\.self).joined(separator: ", "))
        setAccessibilityHelp(canToggle ? (open ? "Closes the message" : "Opens the message") : nil)
    }
}

/// The mark a Message in Trash or in Junk carries, or one with attachments. The header says so to
/// VoiceOver itself.
@MainActor
final class LabelMark: NSImageView {
    init(symbol: String) {
        super.init(frame: .zero)
        image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        symbolConfiguration = .init(pointSize: NSFont.smallSystemFontSize, weight: .regular)
        contentTintColor = .secondaryLabelColor
        setContentHuggingPriority(.required, for: .horizontal)
        setContentCompressionResistancePriority(.required, for: .horizontal)
        setAccessibilityElement(false)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}

/// One line that stands for the Thread's Messages on the other side of Trash, such as "3 messages
/// in Trash". A click, Return or Space shows them among the rest, or hides them again.
@MainActor
final class OthersLine: PressableView {
    private let label = NSTextField(labelWithString: "")
    private let chevron = NSImageView()

    override init() {
        super.init()
        label.font = .systemFont(ofSize: NSFont.smallSystemFontSize + 1)
        label.textColor = .secondaryLabelColor
        label.lineBreakMode = .byTruncatingTail
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        chevron.symbolConfiguration = .init(
            pointSize: NSFont.smallSystemFontSize - 1, weight: .semibold)
        chevron.contentTintColor = .secondaryLabelColor
        for view in [chevron, label] as [NSView] {
            view.translatesAutoresizingMaskIntoConstraints = false
            view.setAccessibilityElement(false)
            addSubview(view)
        }
        NSLayoutConstraint.activate([
            // In the margin, where an unread Message has its dot.
            chevron.centerXAnchor.constraint(equalTo: leadingAnchor, constant: 10),
            chevron.centerYAnchor.constraint(equalTo: label.centerYAnchor),
            label.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 20),
            label.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -20),
            label.topAnchor.constraint(equalTo: topAnchor, constant: 4),
            label.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -12),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Says the line, or hides when there is none. `open` is whether those Messages are on show.
    func show(_ text: String?, open: Bool) {
        isHidden = text == nil
        label.stringValue = text ?? ""
        chevron.image = NSImage(
            systemSymbolName: open ? "chevron.down" : "chevron.right",
            accessibilityDescription: nil)
        setAccessibilityLabel(text)
        setAccessibilityExpanded(open)
        setAccessibilityHelp(open ? "Hides them" : "Shows them")
    }

    override var canPress: Bool { !isHidden }

    override var focusRing: NSRect {
        NSRect(
            x: 4, y: label.frame.minY - 3, width: label.frame.maxX + 4,
            height: label.frame.height + 6)
    }
}

/// Says that a Message waits to be sent, and what becomes of it.
@MainActor
final class SendingBar: NSView {
    let label = NSTextField(wrappingLabelWithString: "")

    init() {
        super.init(frame: .zero)
        let icon = NSImageView(
            image: NSImage(systemSymbolName: "paperplane", accessibilityDescription: nil)
                ?? NSImage())
        icon.contentTintColor = .secondaryLabelColor
        icon.setAccessibilityElement(false)
        icon.setContentHuggingPriority(.required, for: .horizontal)
        icon.setContentCompressionResistancePriority(.required, for: .horizontal)
        label.font = .systemFont(ofSize: NSFont.smallSystemFontSize + 1)
        label.textColor = .secondaryLabelColor
        label.isSelectable = false
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        let row = NSStackView(views: [icon, label])
        row.orientation = .horizontal
        row.alignment = .firstBaseline
        row.spacing = 6
        row.translatesAutoresizingMaskIntoConstraints = false
        addSubview(row)
        NSLayoutConstraint.activate([
            row.topAnchor.constraint(equalTo: topAnchor),
            row.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -10),
            row.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 20),
            row.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -20),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Says the line, or hides when there is none.
    func show(_ text: String?) {
        isHidden = text == nil
        label.stringValue = text ?? ""
    }
}

/// "Remote images are hidden", with a button that loads them for this open.
@MainActor
final class RemoteImagesBar: NSView {
    var onLoad: () -> Void = {}
    let button = NSButton(title: "Load images", target: nil, action: nil)

    init() {
        super.init(frame: .zero)
        let icon = NSImageView(
            image: NSImage(systemSymbolName: "photo", accessibilityDescription: nil) ?? NSImage())
        icon.contentTintColor = .secondaryLabelColor
        let label = NSTextField(labelWithString: "Remote images are hidden")
        label.font = .systemFont(ofSize: NSFont.smallSystemFontSize + 1)
        label.textColor = .secondaryLabelColor
        button.controlSize = .small
        button.bezelStyle = .push
        button.target = self
        button.action = #selector(load)

        let row = NSStackView(views: [icon, label, NSView(), button])
        row.orientation = .horizontal
        row.spacing = 6
        row.edgeInsets = NSEdgeInsets(top: 6, left: 10, bottom: 6, right: 8)
        row.wantsLayer = true
        row.layer?.cornerRadius = 8
        row.translatesAutoresizingMaskIntoConstraints = false
        addSubview(row)
        NSLayoutConstraint.activate([
            row.topAnchor.constraint(equalTo: topAnchor, constant: 2),
            row.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -10),
            row.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 20),
            row.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -20),
        ])
        self.row = row
        applyColours()
    }

    private var row: NSStackView?

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        applyColours()
    }

    private func applyColours() {
        effectiveAppearance.performAsCurrentDrawingAppearance {
            row?.layer?.backgroundColor = NSColor.quaternarySystemFill.cgColor
        }
    }

    @objc private func load() {
        onLoad()
    }
}

/// What shows in place of a body that isn't ready: a spinner while it
/// loads, or why it can't be shown.
@MainActor
final class BodyStateView: NSView {
    var onRetry: () -> Void = {}
    private let spinner = NSProgressIndicator()
    private let label = NSTextField(wrappingLabelWithString: "")
    let retry = NSButton(title: "Try Again", target: nil, action: nil)
    private var spinnerDelay: Task<Void, Never>?

    init() {
        super.init(frame: .zero)
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.isDisplayedWhenStopped = false
        label.textColor = .secondaryLabelColor
        label.alignment = .center
        retry.controlSize = .small
        retry.target = self
        retry.action = #selector(retryPressed)

        let column = NSStackView(views: [spinner, label, retry])
        column.orientation = .vertical
        column.spacing = 8
        column.translatesAutoresizingMaskIntoConstraints = false
        addSubview(column)
        NSLayoutConstraint.activate([
            heightAnchor.constraint(greaterThanOrEqualToConstant: 72),
            column.centerXAnchor.constraint(equalTo: centerXAnchor),
            column.centerYAnchor.constraint(equalTo: centerYAnchor),
            column.topAnchor.constraint(greaterThanOrEqualTo: topAnchor, constant: 16),
            column.leadingAnchor.constraint(greaterThanOrEqualTo: leadingAnchor, constant: 20),
            column.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -20),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// The spinner shows only if loading takes a moment, so a cached body
    /// never flashes one.
    func showLoading() {
        isHidden = false
        label.isHidden = true
        retry.isHidden = true
        spinnerDelay?.cancel()
        spinnerDelay = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(250))
            guard !Task.isCancelled, let self, !self.isHidden, self.label.isHidden else { return }
            self.spinner.startAnimation(nil)
        }
    }

    /// Says why the body can't be shown, offering to try again when that
    /// might help.
    func show(_ failure: Reader.BodyFailure) {
        isHidden = false
        spinnerDelay?.cancel()
        spinner.stopAnimation(nil)
        label.isHidden = false
        switch failure {
        case .offline:
            label.stringValue = "This message hasn’t downloaded yet. It will once you’re online."
            retry.isHidden = false
        case .gone:
            label.stringValue = "This message is no longer on the server."
            retry.isHidden = true
        case .broken:
            label.stringValue = "This message couldn’t be shown."
            retry.isHidden = false
        }
    }

    override var isHidden: Bool {
        didSet {
            if isHidden {
                spinnerDelay?.cancel()
                spinner.stopAnimation(nil)
            }
        }
    }

    @objc private func retryPressed() {
        onRetry()
    }
}
