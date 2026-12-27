import AppKit
import PosthouseShared

/// Writes one draft: who it is to, its subject and its text, with a line below that says how far it
/// has got.
///
/// What it holds is set once, as it opens. After that only the person changes it.
@MainActor
final class ComposerViewController: NSViewController, NSTextViewDelegate {
    let to, cc, bcc, subject: ComposerField
    let textView = ComposerTextView()
    let statusLine = NSTextField(labelWithString: "")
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
        content: DraftContent, from address: String? = nil,
        font: NSFont = .preferredFont(forTextStyle: .body)
    ) {
        self.font = font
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
        super.init(nibName: nil, bundle: nil)
        textView.setUp(font: font, inset: NSSize(width: 15, height: 12))
        // Only what shows is laid out, or a very long draft would take a minute to open.
        textView.layoutManager?.allowsNonContiguousLayout = true
        textView.string = content.text
        // AppKit leaves the caret at the end, and would scroll there.
        textView.setSelectedRange(NSRange(location: 0, length: 0))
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
        scrollView.documentView = textView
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
        let footer = NSStackView(views: [statusSymbol, statusLine])
        footer.spacing = 5
        footer.alignment = .firstBaseline

        let (above, below) = (NSBox(), NSBox())
        above.boxType = .separator
        below.boxType = .separator
        let view = NSView()
        for subview in [header, above, scrollView, below, footer] as [NSView] {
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
            below.topAnchor.constraint(equalTo: scrollView.bottomAnchor),
            below.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            below.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            footer.topAnchor.constraint(equalTo: below.bottomAnchor, constant: 6),
            footer.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 15),
            footer.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -15),
            footer.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -7),
            footer.heightAnchor.constraint(greaterThanOrEqualToConstant: 16),
        ])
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
        for (view, next) in zip(textViews, textViews.dropFirst() + textViews.prefix(1)) {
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
            explain("Too large to send. Make it shorter.")
            view.window?.makeFirstResponder(textView)
        case .inTrash: explain("This draft is in Trash. Move it out of Trash to send it.")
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
        set { for view in textViews { view.isEditable = newValue } }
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
        statusLine.stringValue = explanation ?? line.text
        statusLine.textColor = isWarning ? .labelColor : .secondaryLabelColor
        statusSymbol.isHidden = !isWarning
    }
}
