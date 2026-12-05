import AppKit
import PosthouseShared
import SwiftUI

/// The small window a signed-out app shows, holding the shared sign-in
/// screen.
@MainActor
final class SignInWindowController: NSWindowController {
    init(session: Session, device: NewDevice) {
        let host = NSHostingController(rootView: SignInView(session: session, device: device))
        host.sizingOptions = [.preferredContentSize]
        let window = NSWindow(contentViewController: host)
        window.styleMask = [.titled, .closable, .miniaturizable, .fullSizeContentView]
        window.titlebarAppearsTransparent = true
        window.titleVisibility = .hidden
        window.isMovableByWindowBackground = true
        window.title = "Sign In to \(Posthouse.name)"
        super.init(window: window)
        window.center()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}
