import AppKit
import PosthouseShared
import SystemConfiguration
import os

/// The Mac app's entry point, and what its menus do in every window.
@main
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuItemValidation {
    private let session: Session
    private let windows: AppWindows

    /// Where everything the app and the engine report goes on this Mac.
    /// Errors and warnings go to Sentry too.
    nonisolated private static let logger = Logger(
        subsystem: "email.posthouse.mac", category: "app")

    static func main() {
        let app = NSApplication.shared
        let delegate = AppDelegate()
        app.delegate = delegate
        app.setActivationPolicy(.regular)
        app.run()
    }

    override init() {
        // First, so a crash or error from here on is reported.
        ErrorReports.start(
            ErrorReports.Settings(
                dsn: Bundle.main.object(forInfoDictionaryKey: "SentryDSN") as? String,
                app: Self.appVersion,
                environment: Self.environment))
        // Each server has its own sign-in and engine folder, so Debug builds,
        // which use the local server, never share them with Release builds.
        session = Session(
            settings: Session.Settings(
                serverURL: Self.serverURL,
                app: Self.appVersion,
                applicationSupport: URL.applicationSupportDirectory
            ),
            keychain: TokenKeychain(
                accessGroup: Posthouse.keychainAccessGroup, serverURL: Self.serverURL),
            report: { level, message in Self.report(level, message) }
        )
        windows = AppWindows(session: session, device: Self.device)
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.mainMenu = MainMenu.make()
        OpenedCopies.clear()
        windows.onSignedOut = OpenedCopies.clear
        session.restore()
        windows.showForState()
        NSApp.activate()
        #if DEBUG
            // `-PosthouseReportTest error` or `crash` does what the Debug
            // menu's item does, for a check from the command line.
            // Only an argument: a saved setting would crash every launch.
            let arguments = ProcessInfo.processInfo.arguments
            let test = arguments.firstIndex(of: "-PosthouseReportTest")
                .flatMap { arguments.indices.contains($0 + 1) ? arguments[$0 + 1] : nil }
            switch test {
            case "error": reportTestError(nil)
            case "crash": crashForTest(nil)
            default: break
            }
        #endif
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        windows.quitsWithLastWindow
    }

    /// Keeps what has been typed into the drafts open, and asks about what can't be. AppKit waits,
    /// as does the Mac if it is shutting down, and shows the questions meanwhile.
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard session.engine != nil || !windows.composers.windows.isEmpty else {
            return .terminateNow
        }
        Task { sender.reply(toApplicationShouldTerminate: await windows.leaving.quit()) }
        return .terminateLater
    }

    /// A click in the Dock brings the mail back, or sign-in, if its window was closed.
    func applicationShouldHandleReopen(
        _ sender: NSApplication, hasVisibleWindows: Bool
    ) -> Bool {
        windows.reopen()
        return true
    }

    // MARK: - Windows

    /// The mail, or what is in its place while there is none to show.
    @objc func showMail(_ sender: Any?) {
        windows.showCurrent()
    }

    /// With no window in front that says which Mailbox.
    @objc func newMessage(_ sender: Any?) {
        windows.newMessage()
    }

    // MARK: - Syncing

    @objc func syncNow(_ sender: Any?) {
        session.engine?.syncNow()
    }

    // MARK: - Signing out

    @objc func signOut(_ sender: Any?) {
        Task { await windows.leaving.signOut() }
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem.action == #selector(signOut(_:)) {
            return session.canSignOut
        }
        if menuItem.action == #selector(newMessage(_:)) {
            return windows.canCompose
        }
        if menuItem.action == #selector(syncNow(_:)) {
            return session.engine != nil && !session.isSigningOut
        }
        return true
    }

    // MARK: - Checking reports

    #if DEBUG
        /// Sends an error to Sentry, from the Debug menu.
        @objc func reportTestError(_ sender: Any?) {
            Self.report(.warn, "a test warning from the Debug menu, before the error")
            Self.report(.error, "a test error from the Debug menu")
        }

        /// Crashes, from the Debug menu. The report is sent the next time
        /// Posthouse opens, if no debugger was attached.
        @objc func crashForTest(_ sender: Any?) {
            fatalError("a test crash from the Debug menu")
        }
    #endif

    // MARK: - Facts about this app and Mac

    private static var serverURL: String {
        #if DEBUG
            "https://posthouse.localhost"
        #else
            "https://posthouse.email"
        #endif
    }

    /// Debug builds report apart from the builds people use.
    private static var environment: String {
        #if DEBUG
            "development"
        #else
            "production"
        #endif
    }

    private static var appVersion: AppVersion {
        let info = Bundle.main.infoDictionary ?? [:]
        return AppVersion(
            platform: .mac,
            version: info["CFBundleShortVersionString"] as? String ?? "0.0.0",
            build: info["CFBundleVersion"] as? String ?? "0"
        )
    }

    /// Named after the Mac's name in Sharing settings, which, unlike
    /// `Host.current()`, never waits on DNS.
    private static var device: NewDevice {
        let name = SCDynamicStoreCopyComputerName(nil, nil) as String? ?? "Mac"
        return NewDevice(name: name, platform: .mac)
    }

    nonisolated private static func report(_ level: LogLevel, _ message: String) {
        ErrorReports.report(level, message)
        switch level {
        case .error:
            logger.error("\(message, privacy: .public)")
        case .warn:
            logger.warning("\(message, privacy: .public)")
        case .info:
            logger.info("\(message, privacy: .public)")
        case .debug, .trace:
            logger.debug("\(message, privacy: .public)")
        }
    }
}
