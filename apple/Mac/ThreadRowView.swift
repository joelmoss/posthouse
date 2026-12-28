import AppKit
import PosthouseShared

/// One Thread in the list: its people, Message count and date on the first
/// line, then the subject, with a paperclip if any Message has an attachment
/// and a star if any is Starred, then the snippet in grey. An unread Thread is bold, with a blue dot. Laid out by
/// hand, since every row is the same height.
@MainActor
final class ThreadRowView: NSTableCellView {
    static let identifier = NSUserInterfaceItemIdentifier("ThreadRow")
    static let height: CGFloat = 64

    private let dot = UnreadDot()
    private let star = StarMark()
    let clip = LabelMark(symbol: "paperclip")
    private let people = ThreadRowView.label()
    private let count = ThreadRowView.label()
    private let date = ThreadRowView.label()
    private let subject = ThreadRowView.label()
    private let snippet = ThreadRowView.label()
    private var text: ThreadRowText?

    private static let gutter: CGFloat = 20
    private static let trailing: CGFloat = 10
    private static let lineHeight: CGFloat = 16
    private static let lineGap: CGFloat = 2

    init() {
        super.init(frame: NSRect(x: 0, y: 0, width: 300, height: Self.height))
        identifier = Self.identifier
        for view in [dot, star, clip, people, count, date, subject, snippet] as [NSView] {
            addSubview(view)
        }
        count.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        date.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        date.alignment = .right
        snippet.font = .systemFont(ofSize: NSFont.systemFontSize)
        applyColours()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Shows the Thread, or an empty row while its page is read.
    func show(_ text: ThreadRowText?) {
        self.text = text
        let weight: NSFont.Weight = text?.unread == true ? .bold : .regular
        people.font = .systemFont(ofSize: NSFont.systemFontSize, weight: weight)
        subject.font = .systemFont(ofSize: NSFont.systemFontSize, weight: weight)
        people.stringValue = text?.people ?? ""
        count.stringValue = text?.count ?? ""
        date.stringValue = text?.date ?? ""
        subject.stringValue = text?.subject ?? ""
        snippet.stringValue = text.map(Self.lastLine) ?? ""
        dot.isHidden = text?.unread != true
        star.isHidden = text?.starred != true
        clip.isHidden = text?.hasAttachments != true
        setAccessibilityLabel(text.map(Self.spoken))
        needsLayout = true
    }

    /// The snippet, after what matters more of a message that has yet to go.
    private static func lastLine(_ text: ThreadRowText) -> String {
        guard text.isSending else { return text.snippet }
        return text.snippet.isEmpty ? waiting : "\(waiting) · \(text.snippet)"
    }

    private static let waiting = "Waiting to send"

    override var backgroundStyle: NSView.BackgroundStyle {
        didSet { applyColours() }
    }

    /// On a selected row in a key window the row is filled with the accent
    /// colour, so every label and the dot turn white.
    private func applyColours() {
        let selected = backgroundStyle == .emphasized
        let primary: NSColor = selected ? .alternateSelectedControlTextColor : .labelColor
        let secondary: NSColor =
            selected
            ? .alternateSelectedControlTextColor.withAlphaComponent(0.8) : .secondaryLabelColor
        people.textColor = primary
        subject.textColor = primary
        count.textColor = secondary
        date.textColor = secondary
        snippet.textColor = secondary
        star.contentTintColor = secondary
        clip.contentTintColor = secondary
        dot.colour = selected ? .alternateSelectedControlTextColor : .systemBlue
    }

    override func layout() {
        super.layout()
        let width = bounds.width
        let left = Self.gutter
        let right = width - Self.trailing
        let line = Self.lineHeight
        // Flipped or not, the first line is the top one.
        func y(_ lineNumber: Int) -> CGFloat {
            let top = (Self.height - 3 * line - 2 * Self.lineGap) / 2
            let fromTop = top + CGFloat(lineNumber) * (line + Self.lineGap)
            return isFlipped ? fromTop : bounds.height - fromTop - line
        }

        let dateWidth = Self.textWidth(date)
        date.frame = NSRect(x: right - dateWidth, y: y(0), width: dateWidth, height: line)
        let countWidth = count.stringValue.isEmpty ? 0 : Self.textWidth(count)
        let peopleSpace = max(0, date.frame.minX - 8 - left - (countWidth > 0 ? countWidth + 6 : 0))
        let peopleWidth = min(Self.textWidth(people), peopleSpace)
        people.frame = NSRect(x: left, y: y(0), width: peopleWidth, height: line)
        count.frame = NSRect(x: people.frame.maxX + 6, y: y(0), width: countWidth, height: line)
        let starWidth = star.isHidden ? 0 : star.intrinsicContentSize.width
        star.frame = NSRect(x: right - starWidth, y: y(1), width: starWidth, height: line)
        let beforeStar = right - (starWidth > 0 ? starWidth + 6 : 0)
        let clipWidth = clip.isHidden ? 0 : clip.intrinsicContentSize.width
        clip.frame = NSRect(x: beforeStar - clipWidth, y: y(1), width: clipWidth, height: line)
        let subjectWidth = beforeStar - left - (clipWidth > 0 ? clipWidth + 6 : 0)
        subject.frame = NSRect(x: left, y: y(1), width: subjectWidth, height: line)
        snippet.frame = NSRect(x: left, y: y(2), width: right - left, height: line)

        let size = UnreadDot.size
        dot.frame = NSRect(
            x: (left - size) / 2, y: people.frame.midY - size / 2, width: size, height: size)
    }

    /// The width the label's text needs on one line. A truncating label's
    /// intrinsic size depends on the width it already has, so it can't say.
    private static func textWidth(_ label: NSTextField) -> CGFloat {
        ceil(label.cell?.cellSize(forBounds: NSRect(x: 0, y: 0, width: 10_000, height: lineHeight)).width ?? 0)
    }

    private static func label() -> NSTextField {
        let label = NSTextField(labelWithString: "")
        label.lineBreakMode = .byTruncatingTail
        label.maximumNumberOfLines = 1
        label.cell?.usesSingleLineMode = true
        label.cell?.truncatesLastVisibleLine = true
        label.setAccessibilityElement(false)
        return label
    }

    /// What VoiceOver reads for the row, as one line.
    private static func spoken(_ text: ThreadRowText) -> String {
        [
            text.unread ? "Unread" : nil,
            text.starred ? "Starred" : nil,
            text.isSending ? waiting : nil,
            text.hasAttachments ? "Has attachments" : nil,
            text.people,
            text.count.map { "\($0) messages" },
            text.subject,
            text.snippet.isEmpty ? nil : text.snippet,
            text.date,
        ]
        .compactMap(\.self)
        .joined(separator: ", ")
    }
}

/// The star a Starred row or Message carries. The row or header says so to
/// VoiceOver itself.
@MainActor
final class StarMark: NSImageView {
    init() {
        super.init(frame: .zero)
        image = NSImage(systemSymbolName: "star.fill", accessibilityDescription: nil)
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

/// The blue dot an unread row or Message carries.
@MainActor
final class UnreadDot: NSView {
    static let size: CGFloat = 8

    var colour: NSColor = .systemBlue {
        didSet { needsDisplay = true }
    }

    override func draw(_ dirtyRect: NSRect) {
        colour.setFill()
        NSBezierPath(ovalIn: bounds).fill()
    }
}
