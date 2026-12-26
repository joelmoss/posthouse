import AppKit

/// Stands in for a draft's window while the draft is downloaded. Closing it gives up on that.
@MainActor
final class OpeningDraftWindowController: NSWindowController, NSWindowDelegate {
    /// Called once it has closed.
    var onClose: () -> Void = {}
    var isShown = false
    static let text = "Opening draft…"

    init() {
        let spinner = NSProgressIndicator()
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.setAccessibilityElement(false)
        spinner.startAnimation(nil)
        let label = NSTextField(labelWithString: Self.text)
        label.textColor = .secondaryLabelColor
        let row = NSStackView(views: [spinner, label])
        row.spacing = 8
        row.translatesAutoresizingMaskIntoConstraints = false
        let view = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 100))
        view.addSubview(row)
        NSLayoutConstraint.activate([
            row.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            row.centerYAnchor.constraint(equalTo: view.centerYAnchor),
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

    func windowWillClose(_ notification: Notification) {
        onClose()
    }
}
