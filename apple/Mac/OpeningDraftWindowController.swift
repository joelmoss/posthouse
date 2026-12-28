import AppKit
import PosthouseShared

/// Stands in for a draft's window while the draft is downloaded, or the message that a reply quotes,
/// and says why if it can't be opened. Closing it gives up on that.
@MainActor
final class OpeningDraftWindowController: NSWindowController, NSWindowDelegate {
    /// Called once it has closed.
    var onClose: () -> Void = {}
    var isShown = false
    /// Says a line through VoiceOver.
    var announce: (String) -> Void = { VoiceOver.say($0, quietly: true) }
    let label: NSTextField
    private let spinner = NSProgressIndicator()

    /// `says` is what it says meanwhile.
    init(title: String, says: String) {
        label = NSTextField(wrappingLabelWithString: says)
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
        window.title = title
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
        // VoiceOver reads a window as it comes up, but not what changes in one that is up.
        if isShown { announce(label.stringValue) }
    }

    func windowWillClose(_ notification: Notification) {
        onClose()
    }
}
