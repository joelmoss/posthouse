import AppKit
import PosthouseShared

/// Writes one draft: who it is to, its subject, its text and its files, with a line below that says
/// how far it has got. A reply or a forward has the message it quotes below its text.
///
/// What it says is set once, as it opens. After that only the person changes it.
@MainActor
final class ComposerViewController: NSViewController, NSTextViewDelegate {
    let to, cc, bcc, subject: ComposerField
    let textView = ComposerTextView()
    /// Holds the text and what it quotes, if it quotes a message.
    let page: ComposerPage?
    typealias Quoted = (quote: Quote, webView: MessageWebView)
    let statusLine = NSTextField(labelWithString: "")
    let attachments: AttachmentsList
    let dropView = DropView()
    /// How much of a large draft the server has.
    let progress = NSProgressIndicator()
    private var upload: DraftUpload?
    private var status = DraftStatus.new
    /// Above the files, if there are any.
    private let filesLine = NSBox()
    /// Says which files of a message forwarded aren't attached, if any. It stays as long as the
    /// window, since nothing in the draft says so.
    let leftOut: ProblemLine?
    /// Called when the person has changed anything.
    var onChange: () -> Void = {}
    /// Says a line through VoiceOver.
    var announce: (String) -> Void = { VoiceOver.say($0, quietly: true) }
    private let statusSymbol = NSImageView()
    /// How far the draft has got, and whether that is a warning.
    private var line = (text: "", isWarning: false)
    /// Shown in its place, once the person has tried to send it.
    private var explanation: String?
    /// Whether what To says is wrong goes for Cc and Bcc too.
    private var isAboutEveryone = false
    /// The address it is from. It has a line of its own, since the title bar has no room for it
    /// beside a long subject.
    let from: NSTextField
    private let font: NSFont

    /// The four lines above the text, in order.
    var fields: [ComposerField] { [to, cc, bcc, subject] }
    private var textViews: [ComposerTextView] { fields.map(\.textView) + [textView] }

    /// `from` is nil if nobody can say, as when its Mailbox has gone.
    init(
        content: DraftContent, quote: Quoted? = nil, leftOut: [LeftOutFile] = [],
        from address: String? = nil, font: NSFont = .preferredFont(forTextStyle: .body)
    ) {
        self.font = font
        attachments = AttachmentsList(font: font)
        self.leftOut = leftOut.isEmpty ? nil : ProblemLine()
        if let line = self.leftOut {
            // There can be thousands.
            line.show(
                Self.text(of: leftOut, naming: 5), for: Self.text(of: leftOut, naming: 100))
            line.label.font = font
            line.label.maximumNumberOfLines = 4
            line.label.cell?.truncatesLastVisibleLine = true
        }
        from = NSTextField(wrappingLabelWithString: address ?? "")
        from.font = font
        // An address has no spaces to break at.
        from.lineBreakMode = .byCharWrapping
        from.setAccessibilityLabel("From")
        from.isHidden = address == nil
        func people(_ label: String, _ text: String) -> ComposerField {
            let field = ComposerField(label: label, font: font, kind: .people)
            field.open(with: text)
            return field
        }
        to = people("To", content.to)
        cc = people("Cc", content.cc)
        bcc = people("Bcc", content.bcc)
        subject = ComposerField(label: "Subject", font: font, kind: .words)
        subject.open(with: content.subject)
        textView.setUp(font: font, inset: NSSize(width: 15, height: 12))
        page = quote.map { [textView] in
            ComposerPage(textView: textView, quote: $0.quote, in: $0.webView, font: font)
        }
        super.init(nibName: nil, bundle: nil)
        // Only what shows is laid out, or a very long draft would take a minute to open.
        textView.layoutManager?.allowsNonContiguousLayout = true
        textView.string = content.text
        // AppKit leaves the caret at the end, and would scroll there.
        textView.setSelectedRange(NSRange(location: 0, length: 0))
        attachments.table.undo = textView.undo
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func loadView() {
        textView.correctsWords(true)
        textView.usesFindBar = true
        textView.isIncrementalSearchingEnabled = true
        textView.setAccessibilityLabel("Message")
        textView.delegate = self
        let scrollView = NSScrollView()
        scrollView.documentView = page ?? textView
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false

        // What is wrong with one goes below it, in the same column.
        var rows: [(String, NSView)] = zip(["To:", "Cc:", "Bcc:", "Subject:"], fields).map {
            ($0, FieldWithProblem($1))
        }
        if !from.isHidden { rows.append(("From:", from)) }
        let header = NSGridView(views: rows.map {
            let label = NSTextField(labelWithString: $0)
            label.font = font
            label.textColor = .secondaryLabelColor
            // The field says its own name.
            label.setAccessibilityElement(false)
            label.setContentCompressionResistancePriority(.required, for: .horizontal)
            $1.setContentHuggingPriority(.defaultLow, for: .horizontal)
            return [label, $1]
        })
        header.column(at: 0).xPlacement = .trailing
        header.columnSpacing = 8
        header.rowSpacing = 2 * Self.gap + 1
        // Each label is beside the first line of its field.
        for index in 0..<header.numberOfRows {
            let cell = header.cell(atColumnIndex: 0, rowIndex: index)
            guard let label = cell.contentView else { continue }
            cell.yPlacement = .none
            cell.customPlacementConstraints = [
                label.topAnchor.constraint(equalTo: rows[index].1.topAnchor)
            ]
        }

        statusLine.font = .preferredFont(forTextStyle: .subheadline)
        statusLine.lineBreakMode = .byWordWrapping
        statusLine.maximumNumberOfLines = 2
        statusLine.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        statusLine.setContentHuggingPriority(.defaultLow, for: .horizontal)
        statusSymbol.image = NSImage(
            systemSymbolName: "exclamationmark.triangle", accessibilityDescription: nil)
        statusSymbol.contentTintColor = .systemOrange
        showLine()
        statusSymbol.setAccessibilityElement(false)
        statusSymbol.setContentHuggingPriority(.required, for: .horizontal)
        progress.isIndeterminate = false
        progress.controlSize = .small
        progress.minValue = 0
        progress.isHidden = true
        progress.setAccessibilityLabel("Saving")
        progress.widthAnchor.constraint(equalToConstant: 90).isActive = true
        let footer = NSStackView(views: [statusSymbol, statusLine, progress])
        footer.spacing = 5
        footer.alignment = .firstBaseline

        let (above, below) = (NSBox(), NSBox())
        above.boxType = .separator
        below.boxType = .separator
        filesLine.boxType = .separator
        filesLine.isHidden = true
        let view = dropView
        for subview in [header, above, scrollView, attachments, filesLine, below, footer]
            as [NSView]
        {
            subview.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(subview)
        }
        NSLayoutConstraint.activate([
            header.topAnchor.constraint(
                equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 6 + Self.gap),
            header.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 15),
            header.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -8),
            above.topAnchor.constraint(equalTo: header.bottomAnchor, constant: 6 + Self.gap),
            above.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            above.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            scrollView.topAnchor.constraint(equalTo: above.bottomAnchor),
            scrollView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            scrollView.heightAnchor.constraint(greaterThanOrEqualToConstant: 60),
            attachments.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            attachments.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            filesLine.topAnchor.constraint(equalTo: attachments.topAnchor),
            filesLine.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            filesLine.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            below.topAnchor.constraint(equalTo: attachments.bottomAnchor),
            below.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            below.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            footer.topAnchor.constraint(equalTo: below.bottomAnchor, constant: 6),
            footer.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 15),
            footer.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -15),
            footer.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -7),
            footer.heightAnchor.constraint(greaterThanOrEqualToConstant: 16),
        ])
        if let leftOut {
            let line = NSBox()
            line.boxType = .separator
            for subview in [line, leftOut] as [NSView] {
                subview.translatesAutoresizingMaskIntoConstraints = false
                view.addSubview(subview)
            }
            NSLayoutConstraint.activate([
                line.topAnchor.constraint(equalTo: scrollView.bottomAnchor),
                line.leadingAnchor.constraint(equalTo: view.leadingAnchor),
                line.trailingAnchor.constraint(equalTo: view.trailingAnchor),
                leftOut.topAnchor.constraint(equalTo: line.bottomAnchor, constant: 6),
                leftOut.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 15),
                leftOut.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -15),
                attachments.topAnchor.constraint(equalTo: leftOut.bottomAnchor, constant: 6),
            ])
        } else {
            attachments.topAnchor.constraint(equalTo: scrollView.bottomAnchor).isActive = true
        }
        // Between the fields, so that each can be seen while empty, and ends where it scrolls.
        for (_, field) in rows.dropLast() {
            let line = NSBox()
            line.boxType = .separator
            line.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(line)
            NSLayoutConstraint.activate([
                line.topAnchor.constraint(equalTo: field.bottomAnchor, constant: Self.gap),
                line.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 15),
                line.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            ])
        }
        self.view = view

        for field in fields { field.onChange = { [weak self] in self?.hasChanged() } }
        for field in [cc, bcc] {
            field.onChange = { [weak self] in
                guard let self else { return }
                if isAboutEveryone { to.problem.show(nil) }
                hasChanged()
            }
        }
        for textView in textViews { textView.drop = dropView }
        // One that is hidden is passed over.
        let stops = textViews + [page?.quote, attachments.table].compactMap { $0 }
        for (view, next) in zip(stops, stops.dropFirst() + stops.prefix(1)) {
            view.nextKeyView = next
        }
    }

    /// Where the keyboard goes as the window opens: who a new draft is to, or the text of one that
    /// says so already.
    var firstResponder: NSView { to.textView.string.isEmpty ? to.textView : textView }

    /// The space above and below each of the lines.
    private static let gap: CGFloat = 5

    /// What is on screen, with a word that an input method is part-way through as it shows.
    var content: DraftContent {
        DraftContent(
            to: to.textView.string, cc: cc.textView.string, bcc: bcc.textView.string,
            subject: subject.textView.string, text: textView.string)
    }

    /// Has files and pictures that are pasted or dropped attached by `attach`.
    func takeFiles(if takes: @escaping () -> Bool, attach: @escaping (Attachable) -> Void) {
        for textView in textViews { textView.onAttach = attach }
        dropView.takesFiles = takes
        dropView.onDrop = attach
    }

    /// Shows the files that the draft has now.
    func show(files: [AttachedFile]) {
        if files.isEmpty, view.window?.firstResponder === attachments.table {
            view.window?.makeFirstResponder(textView)
        }
        attachments.show(files.map(ListedFile.init))
        attachments.isHidden = files.isEmpty
        filesLine.isHidden = files.isEmpty
        if explanation != nil {
            explanation = nil
            showLine()
        }
    }

    /// Which files of a message forwarded aren't attached, and why. It names so many of them, or one
    /// more rather than say that there is one other.
    private static func text(of leftOut: [LeftOutFile], naming most: Int) -> String {
        let names = leftOut.prefix(leftOut.count == most + 1 ? most + 1 : most).map {
            let name = AttachmentName($0.name, contentType: "").text.shortenedInside(to: 40)
            return "“\(name)” (\(NotAttached.size($0.size)))"
        }
        let mostFiles = leftOut.lazy.compactMap { file -> UInt32? in
            if case .tooMany(let most) = file.why { most } else { nil }
        }.first
        let limits = [
            leftOut.contains { $0.why == .tooLarge } ? "a message can be up to 25 MB" : nil,
            mostFiles.map { "\($0) files at most are forwarded" },
        ]
        let why = "since " + limits.compactMap(\.self).formatted(.list(type: .and))
        if let only = names.first, leftOut.count == 1 { return "\(only) isn’t attached, \(why)." }
        let more = leftOut.count - names.count
        let list = (names + (more > 0 ? ["\(more) others"] : [])).formatted(.list(type: .and))
        return "\(leftOut.count) of the original’s files aren’t attached, \(why): \(list)."
    }

    /// VoiceOver reads a window as it comes up, but not that.
    func announceLeftOut() {
        if let leftOut { announce(leftOut.label.stringValue) }
    }

    /// Shows how far the upload of a large draft has got, or that there is none.
    func show(_ upload: DraftUpload?) {
        self.upload = upload
        showLine()
    }

    /// Says why it can't be sent, where that is, and puts the keyboard there.
    func show(_ refusal: SendRefusal) {
        isAboutEveryone = false
        switch refusal {
        case .nobodyNamed:
            isAboutEveryone = true
            show("Add someone to send this to.", at: to)
        case .badRecipient(let field, let text):
            let field =
                switch field {
                case .to: to
                case .cc: cc
                case .bcc: bcc
                }
            show(
                "“\(text.shortened(to: 60))” isn’t a whole email address.", at: field,
                selecting: text)
        case .tooManyRecipients(let count):
            isAboutEveryone = true
            show("This is to \(count.formatted()) people. The most is 1,000.", at: to)
        case .tooLarge:
            let hasFiles = !attachments.files.isEmpty
            let whole = page == nil ? "Too large to send." : "Too large to send with its quote."
            explain("\(whole) \(hasFiles ? "Remove a file or make it shorter." : "Make it shorter.")")
            view.window?.makeFirstResponder(hasFiles ? attachments.table : textView)
        case .inTrash: explain("This draft is in Trash. Move it out of Trash to send it.")
        // The window asks about it instead.
        case .alreadySent: explain("This message was already sent.")
        }
    }

    private func show(_ problem: String, at field: ComposerField, selecting person: String? = nil) {
        field.problem.show(problem)
        view.window?.makeFirstResponder(field.textView)
        field.select(person: person)
        announce(problem)
    }

    /// Says why it can't be sent, in the line below, until the person changes something.
    func explain(_ why: String) {
        explanation = why
        showLine()
        announce(why)
    }

    func forgetProblems() {
        for field in fields { field.problem.show(nil) }
        explanation = nil
        showLine()
    }

    /// Whether an input method is part-way through a word.
    var isComposing: Bool { textViews.contains { $0.hasMarkedText() } }

    /// Takes a word that an input method is part-way through as it shows.
    func endComposing() {
        for view in textViews { view.endComposing() }
    }

    /// The text can still be selected and copied when it can't be changed.
    var isEditable: Bool {
        get { textView.isEditable }
        set {
            for view in textViews { view.isEditable = newValue }
            attachments.isEditable = newValue
        }
    }

    func undoManager(for view: NSTextView) -> UndoManager? { textView.undo }

    func textDidChange(_ notification: Notification) {
        hasChanged()
    }

    private func hasChanged() {
        if explanation != nil {
            explanation = nil
            showLine()
        }
        onChange()
    }

    func textView(_ textView: NSTextView, doCommandBy selector: Selector) -> Bool {
        guard selector == #selector(NSResponder.insertBacktab(_:)) else { return false }
        view.window?.selectKeyView(preceding: textView)
        return true
    }

    /// Says how far the draft has got, and why it can't be edited if it is in Trash. VoiceOver
    /// hears it only if there is something to do about it. That takes the place of why it couldn't
    /// be sent, which was before it.
    func show(_ status: DraftStatus, isInTrash: Bool = false) {
        var text = status.text
        if isInTrash, status.isWarning, status != .inTrash {
            text += " This draft is in Trash, so it can’t be edited."
        }
        self.status = status
        let isNews = text != line.text
        line = (text, status.isWarning)
        let isNewWarning = isNews && line.isWarning
        if isNewWarning { explanation = nil }
        showLine()
        if isNewWarning { announce(text) }
    }

    /// Says the warning below again, as the answer to a second try.
    func repeatWarning() { announce(line.text) }

    private func showLine() {
        let isWarning = explanation != nil || line.isWarning
        // What couldn't be added can take more to say.
        statusLine.maximumNumberOfLines = explanation == nil ? 2 : 6
        statusLine.toolTip = explanation
        let uploading = isWarning || status != .saving ? nil : upload
        progress.isHidden = uploading == nil
        if let uploading {
            progress.maxValue = Double(uploading.total)
            progress.doubleValue = Double(uploading.held)
            let held = NotAttached.size(max(uploading.held, 1000), down: true)
            statusLine.stringValue = "Saving… \(held) of \(NotAttached.size(uploading.total))"
        } else {
            statusLine.stringValue = explanation ?? line.text
        }
        statusLine.textColor = isWarning ? .labelColor : .secondaryLabelColor
        statusSymbol.isHidden = !isWarning
    }
}
