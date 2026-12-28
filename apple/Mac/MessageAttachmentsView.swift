import AppKit
import PosthouseShared

/// What a Message in the reader has attached, above its body: how many there are and how large, a
/// button that saves them, and each on a line of its own. If there are very many, the first few
/// show until the rest are asked for.
@MainActor
final class MessageAttachmentsView: NSView {
    let list = AttachmentsList(font: .systemFont(ofSize: NSFont.systemFontSize), areReceived: true)
    let saveButton = NSButton(title: "Save…", target: nil, action: nil)
    let moreButton = NSButton(title: "", target: nil, action: nil)
    private let summary = NSTextField(labelWithString: "")
    private let box = NSStackView()
    private var received: [ReceivedFile] = []
    private var files: [ListedFile] = []
    private var showsAll = false
    private let actions: ReceivedFiles
    /// The most that show at first.
    static let mostLines = 6

    init(actions: ReceivedFiles) {
        self.actions = actions
        super.init(frame: .zero)
        let icon = NSImageView(
            image: NSImage(systemSymbolName: "paperclip", accessibilityDescription: nil)
                ?? NSImage())
        icon.contentTintColor = .secondaryLabelColor
        icon.setAccessibilityElement(false)
        icon.setContentHuggingPriority(.required, for: .horizontal)
        summary.font = .systemFont(ofSize: NSFont.smallSystemFontSize + 1)
        summary.textColor = .secondaryLabelColor
        summary.lineBreakMode = .byTruncatingTail
        summary.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        saveButton.controlSize = .small
        saveButton.bezelStyle = .push
        saveButton.target = self
        saveButton.action = #selector(savePressed)
        let top = NSStackView(views: [icon, summary, NSView(), saveButton])
        top.spacing = 6
        top.edgeInsets = NSEdgeInsets(top: 0, left: 12, bottom: 0, right: 8)
        top.heightAnchor.constraint(equalToConstant: 34).isActive = true

        moreButton.controlSize = .small
        moreButton.bezelStyle = .accessoryBarAction
        moreButton.contentTintColor = .secondaryLabelColor
        moreButton.target = self
        moreButton.action = #selector(morePressed)
        let more = NSStackView(views: [moreButton])
        more.edgeInsets = NSEdgeInsets(top: 0, left: 8, bottom: 0, right: 8)
        more.heightAnchor.constraint(equalToConstant: 32).isActive = true

        box.orientation = .vertical
        box.alignment = .leading
        box.spacing = 0
        box.wantsLayer = true
        box.layer?.cornerRadius = 8
        for view in [top, list, more] {
            view.translatesAutoresizingMaskIntoConstraints = false
            box.addArrangedSubview(view)
            view.widthAnchor.constraint(equalTo: box.widthAnchor).isActive = true
        }
        box.translatesAutoresizingMaskIntoConstraints = false
        addSubview(box)
        NSLayoutConstraint.activate([
            box.topAnchor.constraint(equalTo: topAnchor, constant: 2),
            box.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -10),
            box.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 20),
            box.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -20),
        ])
        list.onOpen = { [weak self] in self?.with($0) { $0.open($1) } }
        list.onDownload = { [weak self] in self?.with($0) { $0.download($1) } }
        list.onCancel = { [weak self] in self?.with($0) { $0.cancel($1) } }
        list.onRetry = { [weak self] in self?.with($0) { $0.retry($1) } }
        list.onSave = { [weak self] in self?.save($0) }
        list.promise = { [weak self] file in
            guard let self, let file = received(for: file) else { return nil }
            return actions.promise(file, on: window)
        }
        list.copy = { [weak self] in
            guard let self, let file = received(for: $0) else { return nil }
            return await actions.preview(file)
        }
        list.isHidden = false
        isHidden = true
        applyColours()
    }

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
            box.layer?.backgroundColor = NSColor.quaternarySystemFill.cgColor
        }
    }

    /// Shows the Message's attachments, or hides if it has none.
    func show(_ message: Message, in mailboxID: Uuid) {
        let states = actions.attachments.states(of: message, in: mailboxID)
        files = message.attachments.map {
            ListedFile($0, state: states[$0.part] ?? .notHere(isOffline: false))
        }
        received = zip(message.attachments, files).map { attachment, file in
            ReceivedFile(
                id: AttachmentID(mailboxID: mailboxID, message: message, part: attachment.part),
                name: file.kind)
        }
        isHidden = files.isEmpty
        let one = files.count == 1
        let total = files.reduce(0) { $0 + $1.size }
        let count = one ? "1 attachment" : "\(files.count) attachments"
        summary.stringValue = one ? count : "\(count), \(NotAttached.size(total))"
        saveButton.title = one ? "Save…" : "Save All…"
        showFiles()
    }

    /// Shows none, as while the Message is closed.
    func clear() {
        (files, received) = ([], [])
        isHidden = true
        showFiles()
    }

    private func showFiles() {
        // One more line takes no more room than saying that there is one.
        let isCut = !showsAll && files.count > Self.mostLines + 1
        list.show(isCut ? Array(files.prefix(Self.mostLines)) : files)
        moreButton.superview?.isHidden = !isCut
        moreButton.title = "Show \(files.count - Self.mostLines) More"
    }

    private func received(for file: ListedFile) -> ReceivedFile? {
        received.first { $0.id.part == file.id }
    }

    private func with(_ file: ListedFile, _ act: (ReceivedFiles, ReceivedFile) -> Void) {
        if let file = received(for: file) { act(actions, file) }
    }

    @objc private func savePressed() { saveAll() }

    @objc private func morePressed() {
        let hadKeyboard = window?.firstResponder === moreButton
        showsAll = true
        showFiles()
        if hadKeyboard { window?.makeFirstResponder(list.table) }
    }

    // MARK: - What the menu bar does

    /// Those that a command is for: what is selected while the list has the keyboard, or else the
    /// only one there is.
    var chosen: [ListedFile] {
        if window?.firstResponder === list.table {
            let rows = list.table.selectedRowIndexes
            return rows.filter(list.files.indices.contains).map { list.files[$0] }
        }
        return files.count == 1 ? files : []
    }

    var count: Int { files.count }

    func openChosen() { chosen.forEach(list.onOpen) }

    func saveChosen() { save(chosen) }

    func saveAll() { save(files) }

    /// Looks at what is selected, or at the first.
    func quickLook() {
        window?.makeFirstResponder(list.table)
        list.table.togglePreview()
    }

    private func save(_ files: [ListedFile]) {
        guard let window else { return }
        actions.save(files.compactMap(received(for:)), on: window)
    }
}
