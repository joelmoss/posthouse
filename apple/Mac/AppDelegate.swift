import AppKit
import PosthouseShared

/// The Mac app's entry point. An empty window for now: the mail list, reader
/// and sign-in arrive once the engine and the sync protocol exist.
@main
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    private var window: NSWindow?
    #if DEBUG
    private var passkeyProbe: PasskeyProbe?
    #endif

    static func main() {
        let app = NSApplication.shared
        let delegate = AppDelegate()
        app.delegate = delegate
        app.setActivationPolicy(.regular)
        app.run()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1100, height: 720),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        window.title = Posthouse.name
        window.setFrameAutosaveName("Main")
        window.center()
        #if DEBUG
        passkeyProbe = PasskeyProbe(window: window)
        #endif
        window.makeKeyAndOrderFront(nil)
        self.window = window
        NSApp.activate()
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }
}
