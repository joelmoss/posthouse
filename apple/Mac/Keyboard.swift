import AppKit

/// The window the person was typing in before the app asked them something, or showed them
/// something.
@MainActor
struct KeyboardHolder {
    private(set) weak var window: NSWindow?

    init() {
        // While another app is in front, the front window is the one that gets the keyboard back.
        let front = NSApp.keyWindow ?? NSApp.orderedWindows.first { $0.isVisible }
        window = front?.sheetParent ?? front
    }

    /// Gives it the keyboard back after a question on `asked`, unless the person has gone elsewhere
    /// meanwhile. The view in it that had the keyboard still does.
    func giveBack(after sheet: NSWindow, on asked: NSWindow) {
        guard let window, window !== asked, window.isVisible else { return }
        let key = NSApp.keyWindow
        guard key == nil || key === sheet || key === asked else { return }
        window.makeKeyAndOrderFront(nil)
    }
}

extension NSAlert {
    /// Asks on the window, then gives the keyboard back to the one that had it. The sheet brings
    /// its own window forward, one closed or minimised too, and AppKit would leave the keyboard
    /// there: the next letters meant for a draft would act on mail.
    func ask(on window: NSWindow, answered: @escaping (NSApplication.ModalResponse) -> Void) {
        let holder = KeyboardHolder()
        beginSheetModal(for: window) { response in
            // Before anything else, since more may have been typed already.
            holder.giveBack(after: self.window, on: window)
            answered(response)
        }
    }

    func ask(on window: NSWindow) async -> NSApplication.ModalResponse {
        await withCheckedContinuation { continuation in
            ask(on: window) { continuation.resume(returning: $0) }
        }
    }
}
