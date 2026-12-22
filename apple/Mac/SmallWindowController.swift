import AppKit
import SwiftUI

/// The small window the app shows in place of the main one, holding one of
/// the shared screens: sign-in, or that Posthouse needs updating.
@MainActor
final class SmallWindowController: NSWindowController {
    /// The title isn't drawn, but VoiceOver and the Window menu read it.
    init(title: String, screen: some View) {
        let host = NSHostingController(rootView: screen)
        host.sizingOptions = [.preferredContentSize]
        let window = NSWindow(contentViewController: host)
        window.styleMask = [.titled, .closable, .miniaturizable, .fullSizeContentView]
        window.titlebarAppearsTransparent = true
        window.titleVisibility = .hidden
        window.isMovableByWindowBackground = true
        window.title = title
        super.init(window: window)
        window.center()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }
}
