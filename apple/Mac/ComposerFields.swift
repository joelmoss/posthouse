import AppKit

/// A line of the composer's header: who the draft is to, or its subject. It grows with what is typed
/// up to a few lines, then scrolls, so a long list never takes the window.
///
/// Each is a text view of its own, not a text field, whose editor every field in the window shares.
/// So each keeps its own undo, and can say whether an input method is part-way through a word.
@MainActor
final class ComposerField: NSScrollView, NSTextViewDelegate {
    let textView = ComposerTextView()
    /// Called when the person has changed it.
    var onChange: () -> Void = {}
    /// What a line break pasted into it becomes.
    private let lineBreak: String
    private lazy var height = heightAnchor.constraint(equalToConstant: 0)
    static let mostLines: CGFloat = 3

    /// `label` is what VoiceOver calls it. `checksSpelling` is for words, not addresses, which
    /// nothing may correct as they are typed.
    init(label: String, font: NSFont, lineBreak: String, checksSpelling: Bool) {
        self.lineBreak = lineBreak
        super.init(frame: .zero)
        textView.setUp(font: font, inset: NSSize(width: 0, height: 5))
        textView.isContinuousSpellCheckingEnabled = checksSpelling
        textView.isAutomaticSpellingCorrectionEnabled =
            checksSpelling && NSSpellChecker.isAutomaticSpellingCorrectionEnabled
        // A curly quote round a name isn't one that a header reads.
        textView.isAutomaticQuoteSubstitutionEnabled =
            checksSpelling && NSSpellChecker.isAutomaticQuoteSubstitutionEnabled
        textView.isAutomaticDashSubstitutionEnabled =
            checksSpelling && NSSpellChecker.isAutomaticDashSubstitutionEnabled
        textView.isAutomaticTextReplacementEnabled =
            checksSpelling && NSSpellChecker.isAutomaticTextReplacementEnabled
        textView.setAccessibilityLabel(label)
        textView.delegate = self
        documentView = textView
        hasVerticalScroller = true
        autohidesScrollers = true
        drawsBackground = false
        borderType = .noBorder
        height.isActive = true
        fit()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func layout() {
        super.layout()
        fit()
    }

    /// Makes it as tall as what it holds, up to the most lines.
    private func fit() {
        guard let layout = textView.layoutManager, let container = textView.textContainer,
            let font = textView.font
        else { return }
        layout.ensureLayout(for: container)
        let line = layout.defaultLineHeight(for: font)
        let text = max(layout.usedRect(for: container).height, line)
        let tall = ceil(min(text, line * Self.mostLines) + 2 * textView.textContainerInset.height)
        if height.constant != tall { height.constant = tall }
    }

    func undoManager(for view: NSTextView) -> UndoManager? { textView.undo }

    func textDidChange(_ notification: Notification) {
        fit()
        onChange()
    }

    /// It is one line, however long: a line break pasted into it would begin another header.
    func textView(
        _ textView: NSTextView, shouldChangeTextIn range: NSRange, replacementString text: String?
    ) -> Bool {
        guard let text, text.contains(where: \.isNewline) else { return true }
        let lines = text.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        textView.insertText(lines.joined(separator: lineBreak), replacementRange: range)
        return false
    }

    /// Return goes on to the next, as Tab does.
    func textView(_ textView: NSTextView, doCommandBy selector: Selector) -> Bool {
        switch selector {
        case #selector(NSResponder.insertNewline(_:)), #selector(NSResponder.insertTab(_:)),
            #selector(NSResponder.insertLineBreak(_:)),
            #selector(NSResponder.insertNewlineIgnoringFieldEditor(_:)),
            #selector(NSResponder.insertTabIgnoringFieldEditor(_:)):
            window?.selectKeyView(following: textView)
        case #selector(NSResponder.insertBacktab(_:)):
            window?.selectKeyView(preceding: textView)
        default: return false
        }
        return true
    }
}

/// Plain text, with the system's spelling, input methods and undo.
@MainActor
final class ComposerTextView: NSTextView {
    /// Its own, so that undoing in one never changes another. Its delegate gives it to it.
    let undo = UndoManager()
    /// What it holds without the word an input method is part-way through.
    var settledString: String {
        guard hasMarkedText() else { return string }
        return (string as NSString).replacingCharacters(in: markedRange(), with: "")
    }

    convenience init() {
        self.init(usingTextLayoutManager: false)
    }

    func setUp(font: NSFont, inset: NSSize) {
        isRichText = false
        importsGraphics = false
        allowsUndo = true
        drawsBackground = false
        usesFontPanel = false
        isAutomaticLinkDetectionEnabled = false
        self.font = font
        textColor = .labelColor
        insertionPointColor = .controlAccentColor
        textContainerInset = inset
        isVerticallyResizable = true
        isHorizontallyResizable = false
        autoresizingMask = [.width]
        minSize = .zero
        maxSize = NSSize(
            width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        textContainer?.widthTracksTextView = true
        textContainer?.containerSize = NSSize(
            width: 0, height: CGFloat.greatestFiniteMagnitude)
        textContainer?.lineFragmentPadding = 0
    }

    /// AppKit says when a marked word is taken as it is, but not when it goes, with whatever was
    /// selected as it began.
    override func setMarkedText(
        _ string: Any, selectedRange: NSRange, replacementRange: NSRange
    ) {
        super.setMarkedText(
            string, selectedRange: selectedRange, replacementRange: replacementRange)
        if !hasMarkedText() { didChangeText() }
    }

    /// Takes what an input method has shown so far as it is, as when the window closes.
    func endComposing() {
        guard hasMarkedText() else { return }
        unmarkText()
        inputContext?.discardMarkedText()
    }
}
