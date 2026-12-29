import AppKit

/// A line of the composer's header: who the draft is to, or its subject. It grows with what is
/// typed up to a few lines, then scrolls a line at a time, so a long list never takes the window
/// and no line is cut through.
///
/// Each is a text view of its own, not a text field, whose editor every field in the window shares.
/// So each keeps its own undo, and can say whether an input method is part-way through a word.
@MainActor
final class ComposerField: NSScrollView, NSTextViewDelegate {
    /// What is typed into one.
    enum Kind {
        /// People, whom a line break parts as a comma does.
        case people
        /// Words, which are one line however they are pasted.
        case words
    }

    let textView = ComposerTextView()
    /// Says below it why the draft can't be sent, until the person changes it.
    let problem = ProblemLine()
    /// Called when the person has changed it.
    var onChange: () -> Void = {}
    private let kind: Kind
    private lazy var height = heightAnchor.constraint(equalToConstant: 0)
    let line: CGFloat
    private let evenLines: EvenLines
    /// How far the person has scrolled towards the next line.
    private var scrolled: CGFloat = 0
    static let mostLines: CGFloat = 3

    /// `label` is what VoiceOver calls it. Nothing corrects people as they are typed, only words.
    init(label: String, font: NSFont, kind: Kind) {
        self.kind = kind
        line = ceil(NSLayoutManager().defaultLineHeight(for: font))
        evenLines = EvenLines(line)
        super.init(frame: .zero)
        contentView = WholeLinesClipView(line: line)
        problem.label.font = font
        textView.setUp(font: font, inset: .zero)
        textView.layoutManager?.delegate = evenLines
        // A curly quote round a name isn't one that a header reads.
        textView.correctsWords(kind == .words)
        // Nobody wants an address rewritten.
        if kind == .people { textView.writingToolsBehavior = .none }
        textView.setAccessibilityLabel(label)
        textView.delegate = self
        documentView = textView
        hasVerticalScroller = true
        autohidesScrollers = true
        verticalScrollElasticity = .none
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

    /// Puts in what the draft opens with. Its first line shows until the person comes to it.
    func open(with text: String) {
        textView.string = text
        textView.opensAtStart()
    }

    /// Makes it as tall as what it holds, up to the most lines.
    private func fit() {
        guard let layout = textView.layoutManager, let container = textView.textContainer
        else { return }
        layout.ensureLayout(for: container)
        let lines = (layout.usedRect(for: container).height / line).rounded()
        let tall = line * min(max(lines, 1), Self.mostLines)
        if height.constant != tall { height.constant = tall }
    }

    /// Goes on by whole lines, however little each event moves.
    override func scrollWheel(with event: NSEvent) {
        guard let documentView, documentView.frame.height > contentView.bounds.height else {
            return super.scrollWheel(with: event)
        }
        if event.phase == .began { scrolled = 0 }
        scrolled -= event.scrollingDeltaY * (event.hasPreciseScrollingDeltas ? 1 : line)
        let lines = (scrolled / line).rounded(.towardZero)
        guard lines != 0 else { return }
        scrolled -= lines * line
        var origin = contentView.bounds.origin
        origin.y += lines * line
        contentView.scroll(to: contentView.constrainBoundsRect(
            NSRect(origin: origin, size: contentView.bounds.size)).origin)
        reflectScrolledClipView(contentView)
    }

    func undoManager(for view: NSTextView) -> UndoManager? { textView.undo }

    /// Selects one of the people typed, or goes to the end if nobody is there as this says.
    func select(person: String?) {
        let end = NSRange(location: (textView.string as NSString).length, length: 0)
        let range = person.flatMap(range(ofPerson:)) ?? end
        textView.setSelectedRange(range)
        textView.scrollRangeToVisible(range)
    }

    /// Where the person is, from one comma, semicolon or line break to the next. The same letters
    /// may be part of somebody else. Quotes round all of it aren't in what the engine calls it.
    private func range(ofPerson person: String) -> NSRange? {
        let name = NSRegularExpression.escapedPattern(for: person)
        let part = "[,;\\n\\r\\u2028\\u2029]"
        let pattern = "(?:\\A|\(part))\\s*(\(name)|\"\(name)\")\\s*(?=\(part)|\\z)"
        let typed = textView.string
        return try? NSRegularExpression(pattern: pattern)
            .firstMatch(in: typed, range: NSRange(typed.startIndex..., in: typed))?.range(at: 1)
    }

    func textDidChange(_ notification: Notification) {
        fit()
        problem.show(nil)
        onChange()
    }

    /// Words pasted from several lines become one. People keep a line break between them, and at
    /// either end, where it parts them from who is already there or is pasted next. Nothing stands
    /// in for it, since a quote left open ends at a line break but not at a comma.
    func textView(
        _ textView: NSTextView, shouldChangeTextIn range: NSRange, replacementString text: String?
    ) -> Bool {
        guard let text, text.contains(where: \.isNewline) else { return true }
        // What undoing puts back has been through here already.
        guard !self.textView.undo.isUndoing, !self.textView.undo.isRedoing else { return true }
        let lines = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
        let kept = lines.enumerated().filter { index, line in
            let isEnd = index == lines.count - 1 || index == 0 && range.location > 0
            return !line.isEmpty || kind == .people && isEnd
        }
        let settled = kept.map(\.element).joined(separator: kind == .people ? "\n" : " ")
        // Inserting it comes back here.
        if settled == text { return true }
        textView.insertText(settled, replacementRange: range)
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

/// A field with its problem below, in the same column. Not a stack view, whose width would come
/// from what it holds, and a field has none of its own.
@MainActor
final class FieldWithProblem: NSView {
    init(_ field: ComposerField) {
        super.init(frame: .zero)
        let problem = field.problem
        for view in [field, problem] as [NSView] {
            view.translatesAutoresizingMaskIntoConstraints = false
            addSubview(view)
            view.leadingAnchor.constraint(equalTo: leadingAnchor).isActive = true
            view.trailingAnchor.constraint(equalTo: trailingAnchor).isActive = true
        }
        field.topAnchor.constraint(equalTo: topAnchor).isActive = true
        problem.topAnchor.constraint(equalTo: field.bottomAnchor, constant: 3).isActive = true
        let (alone, both) = (
            bottomAnchor.constraint(equalTo: field.bottomAnchor),
            bottomAnchor.constraint(equalTo: problem.bottomAnchor)
        )
        func fit() {
            // One goes before the other comes, or the two would be at odds.
            (problem.isHidden ? both : alone).isActive = false
            (problem.isHidden ? alone : both).isActive = true
        }
        problem.onToggle = fit
        fit()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}

/// A warning with its symbol.
@MainActor
final class ProblemLine: NSStackView {
    let label = NSTextField(wrappingLabelWithString: "")
    /// Called as it comes and goes.
    var onToggle: () -> Void = {}

    init() {
        super.init(frame: .zero)
        let symbol = NSImageView()
        symbol.image = NSImage(
            systemSymbolName: "exclamationmark.triangle", accessibilityDescription: nil)
        symbol.contentTintColor = .systemOrange
        symbol.setAccessibilityElement(false)
        symbol.setContentHuggingPriority(.required, for: .horizontal)
        symbol.setContentCompressionResistancePriority(.required, for: .horizontal)
        label.isSelectable = false
        label.textColor = .labelColor
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        // Or a short one, or none, would make its field as narrow.
        label.setContentHuggingPriority(.init(1), for: .horizontal)
        setHuggingPriority(.init(1), for: .horizontal)
        for view in [symbol, label] as [NSView] { addArrangedSubview(view) }
        spacing = 5
        alignment = .firstBaseline
        isHidden = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    func show(_ text: String?) {
        guard text != nil || !isHidden else { return }
        label.stringValue = text ?? ""
        isHidden = text == nil
        onToggle()
    }

    /// Shows a text that is short for another, which the tooltip and VoiceOver give. A label only
    /// ever has VoiceOver read what it shows, so the line is read in its place.
    func show(_ text: String, for whole: String) {
        show(text)
        label.toolTip = whole
        setAccessibilityElement(true)
        setAccessibilityRole(.staticText)
        setAccessibilityValue(whole)
        setAccessibilityChildren([])
    }
}

/// Makes each line as tall as the next, whatever script it is in. A paragraph style can say so, but
/// isn't heeded in plain English.
private final class EvenLines: NSObject, NSLayoutManagerDelegate {
    private let line: CGFloat

    init(_ line: CGFloat) { self.line = line }

    func layoutManager(
        _ layoutManager: NSLayoutManager,
        shouldSetLineFragmentRect rect: UnsafeMutablePointer<NSRect>,
        lineFragmentUsedRect used: UnsafeMutablePointer<NSRect>,
        baselineOffset: UnsafeMutablePointer<CGFloat>, in container: NSTextContainer,
        forGlyphRange glyphs: NSRange
    ) -> Bool {
        baselineOffset.pointee += (line - rect.pointee.height) / 2
        rect.pointee.size.height = line
        used.pointee.size.height = line
        used.pointee.origin.y = rect.pointee.origin.y
        return true
    }
}

/// Shows whole lines, wherever it is scrolled to.
@MainActor
private final class WholeLinesClipView: NSClipView {
    private let line: CGFloat

    init(line: CGFloat) {
        self.line = line
        super.init(frame: .zero)
        drawsBackground = false
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func constrainBoundsRect(_ proposed: NSRect) -> NSRect {
        var bounds = super.constrainBoundsRect(proposed)
        bounds.origin.y = (bounds.origin.y / line).rounded() * line
        return bounds
    }
}

/// Plain text, with the system's spelling, input methods and undo.
@MainActor
final class ComposerTextView: NSTextView {
    /// Its own, so that undoing in one never changes another. Its delegate gives it to it.
    let undo = UndoManager()
    /// Whether the keyboard has yet to come here, when it goes on from the end.
    private var goesToEnd = false
    /// Attaches files or a picture pasted here.
    var onAttach: ((Attachable) -> Void)?
    /// Takes files dropped here, as anywhere else in the window.
    weak var drop: DropView? { didSet { updateDragTypeRegistration() } }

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
        // AppKit puts its grey guess at the next words, or at a sum, in the text as it does a word
        // being composed, and nothing it documents tells the two apart. So a guess that nobody took
        // would be kept, keep the rest from being saved, and be accepted as the window closes.
        inlinePredictionType = .no
        mathExpressionCompletionType = .no
        // These show what they would write in a panel, until the person takes it.
        writingToolsBehavior = .limited
        allowedWritingToolsResultOptions = .plainText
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

    // MARK: - Files

    /// Files and pictures too, or Paste would be off for them.
    override var readablePasteboardTypes: [NSPasteboard.PasteboardType] {
        super.readablePasteboardTypes + (onAttach == nil ? [] : Attachable.pastedTypes)
    }

    /// Text goes in as text. A file or a picture is attached.
    override func paste(_ sender: Any?) {
        guard isEditable, let onAttach, let files = Attachable(.general) else {
            return super.paste(sender)
        }
        onAttach(files)
    }

    /// What a service gives comes in here, such as a photo taken with an iPhone.
    override func readSelection(from pboard: NSPasteboard) -> Bool {
        guard isEditable, let onAttach, let files = Attachable(pboard) else {
            return super.readSelection(from: pboard)
        }
        onAttach(files)
        return true
    }

    override var acceptableDragTypes: [NSPasteboard.PasteboardType] {
        super.acceptableDragTypes + (drop == nil ? [] : Attachable.droppedTypes)
    }

    /// The window's own, if files are what is dragged. The text would take their names.
    private func drop(for sender: any NSDraggingInfo) -> DropView? {
        Attachable(sender.draggingPasteboard, isDropped: true) == nil ? nil : drop
    }

    override func draggingEntered(_ sender: any NSDraggingInfo) -> NSDragOperation {
        drop(for: sender)?.enter(sender) ?? super.draggingEntered(sender)
    }

    override func draggingUpdated(_ sender: any NSDraggingInfo) -> NSDragOperation {
        drop(for: sender)?.enter(sender) ?? super.draggingUpdated(sender)
    }

    override func draggingExited(_ sender: (any NSDraggingInfo)?) {
        drop?.leave()
        super.draggingExited(sender)
    }

    override func prepareForDragOperation(_ sender: any NSDraggingInfo) -> Bool {
        drop(for: sender) != nil || super.prepareForDragOperation(sender)
    }

    override func performDragOperation(_ sender: any NSDraggingInfo) -> Bool {
        drop(for: sender)?.take(sender) ?? super.performDragOperation(sender)
    }

    override func concludeDragOperation(_ sender: (any NSDraggingInfo)?) {
        if let sender, drop(for: sender) != nil { return }
        super.concludeDragOperation(sender)
    }

    // MARK: - In a reply

    /// What it scrolls with, if that is more than itself.
    private var page: ScrollingPage? { superview as? ScrollingPage }

    /// The keys that scroll and leave the caret alone go on into the quote.
    override func scrollPageDown(_ sender: Any?) {
        if let page { page.scrollPageDown(sender) } else { super.scrollPageDown(sender) }
    }
    override func scrollPageUp(_ sender: Any?) {
        if let page { page.scrollPageUp(sender) } else { super.scrollPageUp(sender) }
    }
    override func scrollToEndOfDocument(_ sender: Any?) {
        if let page { page.scrollToEndOfDocument(sender) } else { super.scrollToEndOfDocument(sender) }
    }
    override func scrollToBeginningOfDocument(_ sender: Any?) {
        if let page {
            page.scrollToBeginningOfDocument(sender)
        } else {
            super.scrollToBeginningOfDocument(sender)
        }
    }

    /// Whether it checks spelling and corrects what is typed, as the system's settings say.
    func correctsWords(_ corrects: Bool) {
        typealias Checker = NSSpellChecker
        isContinuousSpellCheckingEnabled = corrects
        isAutomaticSpellingCorrectionEnabled =
            corrects && Checker.isAutomaticSpellingCorrectionEnabled
        isAutomaticQuoteSubstitutionEnabled =
            corrects && Checker.isAutomaticQuoteSubstitutionEnabled
        isAutomaticDashSubstitutionEnabled = corrects && Checker.isAutomaticDashSubstitutionEnabled
        isAutomaticTextReplacementEnabled = corrects && Checker.isAutomaticTextReplacementEnabled
    }

    /// Keeps the start on show. AppKit scrolls to the caret whenever the window's width changes.
    func opensAtStart() {
        setSelectedRange(NSRange(location: 0, length: 0))
        goesToEnd = true
    }

    /// AppKit scrolls to the first line, which would leave the space above it out.
    override func scrollToVisible(_ rect: NSRect) -> Bool {
        guard rect.minY <= textContainerInset.height else { return super.scrollToVisible(rect) }
        return super.scrollToVisible(
            NSRect(x: rect.minX, y: 0, width: rect.width, height: max(rect.maxY, 0)))
    }

    override func becomeFirstResponder() -> Bool {
        let becomes = super.becomeFirstResponder()
        if becomes, goesToEnd {
            goesToEnd = false
            // A click says where the caret goes, so what is under the pointer mustn't move first.
            guard NSApplication.shared.currentEvent?.type != .leftMouseDown else { return becomes }
            setSelectedRange(NSRange(location: (string as NSString).length, length: 0))
            scrollRangeToVisible(selectedRange())
        }
        return becomes
    }

    /// AppKit says when a marked word is taken as it is, but not as it is composed, nor when it
    /// goes with whatever was selected as it began.
    override func setMarkedText(
        _ string: Any, selectedRange: NSRange, replacementRange: NSRange
    ) {
        super.setMarkedText(
            string, selectedRange: selectedRange, replacementRange: replacementRange)
        didChangeText()
    }

    /// Takes what an input method has shown so far as it is, as when the window closes.
    func endComposing() {
        guard hasMarkedText() else { return }
        unmarkText()
        inputContext?.discardMarkedText()
    }
}
