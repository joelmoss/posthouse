import AppKit

extension NSAlert {
    /// Makes Return cancel, for a question that habit mustn't answer with a loss. Escape and ⌘-period
    /// still do too: a button has one key, and Return takes Escape's place on Cancel.
    func cancelByDefault(_ cancel: NSButton) {
        cancel.keyEquivalent = "\r"
        window.contentView?.addSubview(CancelKeys { [weak cancel] in cancel?.performClick(nil) })
    }
}

/// Takes the keys that cancel, in whatever window it is in. It has no size, so nothing shows.
@MainActor
private final class CancelKeys: NSView {
    private let cancel: () -> Void

    init(_ cancel: @escaping () -> Void) {
        self.cancel = cancel
        super.init(frame: .zero)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        let modifiers = event.modifierFlags.intersection([.command, .option, .control, .shift])
        switch (event.charactersIgnoringModifiers, modifiers) {
        case ("\r", []), ("\u{1b}", []), (".", .command):
            cancel()
            return true
        default:
            return super.performKeyEquivalent(with: event)
        }
    }
}
