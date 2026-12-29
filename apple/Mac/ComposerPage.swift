import AppKit
import PosthouseShared

/// The text of a reply or a forward, and below it the message it quotes, as one page that scrolls as
/// one.
///
/// Its parts are placed by hand, each below the one before. The text says how tall it is as it is
/// laid out, and the quote once it has loaded, so a letter typed lays out neither again.
@MainActor
final class ComposerPage: ScrollingPage {
    /// Who wrote what is quoted, and when.
    let attribution: NSTextField
    /// Says that the quote has pictures that don't show.
    let hiddenImages = NSTextField(
        wrappingLabelWithString:
            "Remote images are hidden here. The people you write to can load them.")
    /// Says that the quote isn't the whole of the message.
    let shortened = NSTextField(
        wrappingLabelWithString:
            "Some of the original is left out, since it’s too large to send.")
    /// The message quoted, which can be read and copied but not changed.
    let quote: MessageWebView
    /// In its place while it loads.
    let loading = BodyStateView()
    private let textView: ComposerTextView
    private let line = NSBox()
    private var isPlacing = false
    /// The text has room for this many lines at least, so there is somewhere to click.
    private static let fewestLines: CGFloat = 4
    private static let inset: CGFloat = 15
    private static let gap: CGFloat = 10

    init(textView: ComposerTextView, quote: Quote, in webView: MessageWebView, font: NSFont) {
        self.textView = textView
        self.quote = webView
        attribution = NSTextField(wrappingLabelWithString: quote.attribution)
        super.init(frame: .zero)
        autoresizingMask = [.width]
        autoresizesSubviews = false
        let line = ceil(NSLayoutManager().defaultLineHeight(for: font))
        textView.minSize = NSSize(
            width: 0, height: Self.fewestLines * line + 2 * textView.textContainerInset.height)

        attribution.font = font
        // A sender can go by any name, however long. Above what is forwarded is a line for each thing
        // it says, and one of those can go on for as long.
        attribution.maximumNumberOfLines = quote.attribution.contains("\n") ? 12 : 3
        attribution.cell?.truncatesLastVisibleLine = true
        attribution.toolTip = quote.attribution
        hiddenImages.isHidden = !quote.hasRemoteContent
        shortened.isHidden = !quote.isShortened
        for label in [shortened, hiddenImages] {
            label.font = .preferredFont(forTextStyle: .subheadline)
        }
        for label in [attribution, shortened, hiddenImages] {
            label.isSelectable = false
            label.textColor = .secondaryLabelColor
        }
        self.line.boxType = .separator
        webView.isHidden = true
        let views: [NSView] = [
            textView, self.line, attribution, shortened, hiddenImages, loading, webView,
        ]
        for view in views {
            addSubview(view)
        }

        textView.postsFrameChangedNotifications = true
        NotificationCenter.default.addObserver(
            self, selector: #selector(textMoved(_:)), name: NSView.frameDidChangeNotification,
            object: textView)
        NotificationCenter.default.addObserver(
            self, selector: #selector(textChanged(_:)), name: NSText.didChangeNotification,
            object: textView)
        webView.onHeightChange = { [weak self] _ in self?.showQuote() }
        loading.showLoading()
        webView.show(quote.html)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Whether there is nothing to see of the message, which may have been empty.
    var quotesNothing: Bool { quote.contentHeight != nil && quote.isEmpty }

    /// Not until it has measured itself, so it never shows at a wrong height.
    private func showQuote() {
        loading.isHidden = true
        let hadKeyboard = (window?.firstResponder as? NSView)?.isDescendant(of: quote) ?? false
        quote.isHidden = quotesNothing
        if hadKeyboard, quote.isHidden { window?.makeFirstResponder(textView) }
        place()
    }

    @objc private func textMoved(_ notification: Notification) { place() }

    @objc private func textChanged(_ notification: Notification) {
        layOutText()
        place()
    }

    /// Lays out all of the text, but for one so long that only what shows can be. AppKit only
    /// guesses how tall the rest of that is, and the quote moves as it finds out.
    private func layOutText() {
        guard let layout = textView.layoutManager, let container = textView.textContainer,
            let length = textView.textStorage?.length
        else { return }
        let isLong = length > Self.mostLaidOut
        if layout.allowsNonContiguousLayout != isLong { layout.allowsNonContiguousLayout = isLong }
        if !isLong { layout.ensureLayout(for: container) }
    }

    /// How many characters are all laid out as each letter is typed.
    private static let mostLaidOut = 50_000

    override func setFrameSize(_ newSize: NSSize) {
        let widthChanges = newSize.width != frame.width
        super.setFrameSize(newSize)
        if widthChanges { place() }
    }

    private func place() {
        guard !isPlacing else { return }
        isPlacing = true
        defer { isPlacing = false }
        // A scroller that comes or goes with the new height can take some of the width.
        for _ in 0..<3 {
            let width = superview?.bounds.width ?? bounds.width
            guard width > 2 * Self.inset else { return }
            place(within: width)
            if superview?.bounds.width ?? width == width { return }
        }
    }

    private func place(within width: CGFloat) {
        if textView.frame.width != width {
            textView.setFrameSize(NSSize(width: width, height: textView.frame.height))
            layOutText()
        }
        if textView.frame.origin != .zero { textView.setFrameOrigin(.zero) }
        var y = max(textView.frame.height, textView.minSize.height)

        func put(_ view: NSView, height: CGFloat, inset: CGFloat = 0) {
            let frame = NSRect(x: inset, y: y, width: width - 2 * inset, height: height)
            if view.frame != frame { view.frame = frame }
            y += height
        }
        put(line, height: 1, inset: Self.inset)
        y += Self.gap
        for label in [attribution, shortened, hiddenImages] where !label.isHidden {
            let room = NSSize(width: width - 2 * Self.inset + 4, height: .greatestFiniteMagnitude)
            // A label draws its words this far in from its side, and the text above doesn't.
            put(label, height: ceil(label.sizeThatFits(room).height), inset: Self.inset - 2)
            y += Self.gap
        }
        if let height = quote.contentHeight {
            if !quotesNothing { put(quote, height: height) }
        } else {
            // As wide as it will be, so that it is measured once.
            quote.setFrameSize(NSSize(width: width, height: Self.loadingHeight))
            put(loading, height: Self.loadingHeight)
        }
        if frame.size != NSSize(width: width, height: y) {
            setFrameSize(NSSize(width: width, height: y))
        }
    }

    private static let loadingHeight: CGFloat = 72

    // MARK: - From the quote

    /// The quote takes no change, so with the keyboard there, Undo is for the text.
    override var undoManager: UndoManager? { textView.undo }

    /// Find looks through the text, wherever the keyboard is.
    override func performTextFinderAction(_ sender: Any?) {
        textView.performTextFinderAction(sender)
    }
}
