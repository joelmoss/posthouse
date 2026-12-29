import AppKit
import PosthouseShared

/// Stands in for a draft's window while the draft is downloaded, or the message that it quotes and
/// that one's files, and says why if it can't be opened. Closing it gives up on that.
@MainActor
final class OpeningDraftWindowController: NSWindowController, NSWindowDelegate {
    /// Called once it has closed.
    var onClose: () -> Void = {}
    var isShown = false
    /// Says a line through VoiceOver.
    var announce: (String) -> Void = { VoiceOver.say($0, quietly: true) }
    let label: NSTextField
    /// What the engine is to call the draft, if it has yet to begin.
    let draftID: Uuid?
    /// How much of the files it waits for has come.
    let progress = NSProgressIndicator()
    private let spinner = NSProgressIndicator()
    private var hasFailed = false

    /// `says` is what it says until it is told how far a download has got.
    init(title: String, says: String, draftID: Uuid? = nil) {
        self.draftID = draftID
        label = NSTextField(wrappingLabelWithString: says)
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.setAccessibilityElement(false)
        spinner.startAnimation(nil)
        label.isSelectable = false
        label.textColor = .secondaryLabelColor
        let row = NSStackView(views: [spinner, label])
        row.spacing = 8
        progress.isIndeterminate = false
        progress.minValue = 0
        progress.isHidden = true
        progress.setAccessibilityLabel("Downloading attachments")
        // The same digits take the same room, so the line doesn't shift as it counts.
        label.font = .monospacedDigitSystemFont(ofSize: NSFont.systemFontSize, weight: .regular)
        let rows = NSStackView(views: [row, progress])
        rows.orientation = .vertical
        rows.spacing = 12
        rows.translatesAutoresizingMaskIntoConstraints = false
        let view = NSView(frame: NSRect(x: 0, y: 0, width: 360, height: 120))
        view.addSubview(rows)
        NSLayoutConstraint.activate([
            rows.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            rows.centerYAnchor.constraint(equalTo: view.centerYAnchor),
            rows.widthAnchor.constraint(lessThanOrEqualTo: view.widthAnchor, constant: -40),
            progress.widthAnchor.constraint(equalToConstant: 280),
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

    /// Shows how far the files that it waits for have got, once there are any.
    func show(_ download: BeginningDownload?) {
        guard let download, !hasFailed else { return }
        let (received, total) = (download.received, download.total)
        progress.isHidden = false
        spinner.isHidden = true
        progress.maxValue = Double(total)
        progress.doubleValue = Double(received)
        // Never more than there is, nor less than it can say.
        let come = NotAttached.size(min(max(received, 1000), total), down: total > 1000)
        var says = "Downloading attachments… \(come) of \(NotAttached.size(total))"
        if download.isWaiting { says = "The connection was lost. Trying again…" }
        if label.stringValue != says { label.stringValue = says }
    }

    /// Says that the draft can't be opened, and why. The window stays until the person closes it.
    func show(failure: String, because reason: String) {
        hasFailed = true
        spinner.isHidden = true
        progress.isHidden = true
        label.textColor = .labelColor
        label.stringValue = "\(failure). \(reason)"
        // VoiceOver reads a window as it comes up, but not what changes in one that is up.
        if isShown { announce(label.stringValue) }
    }

    func windowWillClose(_ notification: Notification) {
        onClose()
    }
}
