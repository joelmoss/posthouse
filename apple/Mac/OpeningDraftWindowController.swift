import AppKit

/// Stands in for a draft's window while the draft is downloaded, and says why if it can't be opened.
/// Closing it gives up on that.
@MainActor
final class OpeningDraftWindowController: NSWindowController, NSWindowDelegate {
    /// Called once it has closed.
    var onClose: () -> Void = {}
    var isShown = false
    let label = NSTextField(wrappingLabelWithString: "Opening draft…")
    private let spinner = NSProgressIndicator()

    init() {
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.setAccessibilityElement(false)
        spinner.startAnimation(nil)
        label.isSelectable = false
        label.textColor = .secondaryLabelColor
        let row = NSStackView(views: [spinner, label])
        row.spacing = 8
        row.translatesAutoresizingMaskIntoConstraints = false
        let view = NSView(frame: NSRect(x: 0, y: 0, width: 360, height: 120))
        view.addSubview(row)
        NSLayoutConstraint.activate([
            row.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            row.centerYAnchor.constraint(equalTo: view.centerYAnchor),
            row.widthAnchor.constraint(lessThanOrEqualTo: view.widthAnchor, constant: -40),
        ])
        let window = NSWindow(
            contentRect: view.frame, styleMask: [.titled, .closable], backing: .buffered,
            defer: true)
        window.contentView = view
        window.title = "Draft"
        window.isReleasedWhenClosed = false
        super.init(window: window)
        window.delegate = self
        window.center()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Says that the draft can't be opened, and why. The window stays until the person closes it.
    func show(failure: String, because reason: String) {
        spinner.isHidden = true
        label.textColor = .labelColor
        label.stringValue = "\(failure). \(reason)"
    }

    func windowWillClose(_ notification: Notification) {
        onClose()
    }
}

extension NSWindow {
    /// Closes it from the run loop. The last one to close quits the app, which waits for its own work
    /// to finish, and none would run while a task still held the main actor.
    func closeFromRunLoop() async {
        await withCheckedContinuation { continuation in
            RunLoop.main.perform(inModes: [.common]) {
                MainActor.assumeIsolated { self.close() }
                continuation.resume()
            }
        }
    }
}
