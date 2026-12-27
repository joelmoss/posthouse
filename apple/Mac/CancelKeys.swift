import AppKit

extension NSAlert {
    /// Makes Return cancel, for a question that habit mustn't answer with a loss. Escape and
    /// ⌘-period still do too: a button has one key, and Return takes Escape's place on Cancel. Nor
    /// can a Space held down answer it.
    func cancelByDefault(_ cancel: NSButton) {
        cancel.keyEquivalent = "\r"
        window.contentView?.addSubview(CancelKeys { [weak cancel] in cancel?.performClick(nil) })
        ignoreHeldSpace()
    }

    /// Lets no Space held down answer it, on whichever button the keyboard is. With full keyboard
    /// access, Space may be what pressed the button that asks.
    func ignoreHeldSpace() {
        window.contentView?.addSubview(HeldSpaceGuard())
    }
}

/// Lets no repeat of Space through to the window it is in: a button takes that as a press. It has
/// no size, so nothing shows.
@MainActor
private final class HeldSpaceGuard: NSView {
    private var monitor: Any?

    init() {
        super.init(frame: .zero)
        monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            let isHeldSpace = event.isARepeat && event.charactersIgnoringModifiers == " "
            guard isHeldSpace, let window = self?.window, event.window === window else {
                return event
            }
            return nil
        }
    }

    isolated deinit {
        monitor.map(NSEvent.removeMonitor)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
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
