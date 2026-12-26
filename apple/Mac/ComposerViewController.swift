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
    private let font: NSFont
    private var status = DraftStatus.new

    /// The four lines above the text, in order.
    var fields: [ComposerField] { [to, cc, bcc, subject] }
    private var textViews: [ComposerTextView] { fields.map(\.textView) + [textView] }

    init(content: DraftContent, font: NSFont = .preferredFont(forTextStyle: .body)) {
        self.font = font
        func people(_ label: String, _ text: String) -> ComposerField {
            let field = ComposerField(
                label: label, font: font, lineBreak: ", ", checksSpelling: false)
            field.textView.string = text
            return field
        }
        to = people("To", content.to)
        cc = people("Cc", content.cc)
        bcc = people("Bcc", content.bcc)
        subject = ComposerField(
            label: "Subject", font: font, lineBreak: " ", checksSpelling: true)
        subject.textView.string = content.subject
        super.init(nibName: nil, bundle: nil)
        textView.setUp(font: font, inset: NSSize(width: 15, height: 12))
        textView.string = content.text
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func loadView() {
        textView.isContinuousSpellCheckingEnabled = true
        textView.isAutomaticSpellingCorrectionEnabled =
            NSSpellChecker.isAutomaticSpellingCorrectionEnabled
        textView.isAutomaticQuoteSubstitutionEnabled =
            NSSpellChecker.isAutomaticQuoteSubstitutionEnabled
        textView.isAutomaticDashSubstitutionEnabled =
            NSSpellChecker.isAutomaticDashSubstitutionEnabled
        textView.isAutomaticTextReplacementEnabled =
            NSSpellChecker.isAutomaticTextReplacementEnabled
        textView.usesFindBar = true
        textView.isIncrementalSearchingEnabled = true
        textView.setAccessibilityLabel("Message")
        textView.delegate = self
        let scrollView = NSScrollView()
        scrollView.documentView = textView
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false

        let header = NSGridView(views: zip(["To:", "Cc:", "Bcc:", "Subject:"], fields).map {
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
        header.rowSpacing = 1
        // Each label is beside the first line of its field, which has the same space above.
        for index in 0..<header.numberOfRows {
            let cell = header.cell(atColumnIndex: 0, rowIndex: index)
            guard let label = cell.contentView else { continue }
            cell.yPlacement = .none
            cell.customPlacementConstraints = [
                label.topAnchor.constraint(equalTo: fields[index].topAnchor, constant: 5)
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
            header.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 6),
            header.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 15),
            header.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -8),
            above.topAnchor.constraint(equalTo: header.bottomAnchor, constant: 6),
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
        for field in fields.dropLast() {
            let line = NSBox()
            line.boxType = .separator
            line.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(line)
            NSLayoutConstraint.activate([
                line.topAnchor.constraint(equalTo: field.bottomAnchor),
                line.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 15),
                line.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            ])
        }
        self.view = view

        for field in fields { field.onChange = { [weak self] in self?.onChange() } }
        for (view, next) in zip(textViews, textViews.dropFirst() + textViews.prefix(1)) {
            view.nextKeyView = next
        }
        show(status)
    }

    /// Where the keyboard goes as the window opens: who a new draft is to, or the text of one that
    /// says so already.
    var firstResponder: NSView { to.textView.string.isEmpty ? to.textView : textView }

    /// What has been typed, without a word that an input method is part-way through.
    var content: DraftContent {
        DraftContent(
            to: to.textView.settledString, cc: cc.textView.settledString,
            bcc: bcc.textView.settledString, subject: subject.textView.settledString,
            text: textView.settledString)
    }

    /// Takes a word that an input method is part-way through as it shows.
    func endComposing() {
        // AppKit says nothing of the word it leaves.
        let ended = textViews.filter { $0.endComposing() }
        if !ended.isEmpty { onChange() }
    }

    /// The text can still be selected and copied when it can't be changed.
    var isEditable: Bool {
        get { textView.isEditable }
        set { for view in textViews { view.isEditable = newValue } }
    }

    func undoManager(for view: NSTextView) -> UndoManager? { textView.undo }

    func textDidChange(_ notification: Notification) {
        onChange()
    }

    func textView(_ textView: NSTextView, doCommandBy selector: Selector) -> Bool {
        guard selector == #selector(NSResponder.insertBacktab(_:)) else { return false }
        view.window?.selectKeyView(preceding: textView)
        return true
    }

    /// Says how far the draft has got. VoiceOver hears it only if there is something to do about it.
    func show(_ status: DraftStatus) {
        let isNews = status != self.status
        self.status = status
        statusLine.stringValue = status.text
        statusLine.textColor = status.isWarning ? .labelColor : .secondaryLabelColor
        statusSymbol.isHidden = !status.isWarning
        if isNews, status.isWarning { announce(status.text) }
    }
}
