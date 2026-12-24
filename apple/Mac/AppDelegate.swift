import AppKit
import Observation
import PosthouseShared
import SwiftUI
import SystemConfiguration
import os

/// The Mac app's entry point. It shows sign-in while signed out, the main
/// window while signed in, and that it needs updating or can't open the mail
/// when that is so, as the session's state says.
@main
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuItemValidation {
    private let session: Session
    /// Sign-in, or why there is no mail to show.
    private var smallWindow: SmallWindowController?
    private var mainWindow: MainWindowController?
    private var shownState: Session.State?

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
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.mainMenu = MainMenu.make()
        session.restore()
        showWindowForState()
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
        true
    }

    /// Keeps the changes just made, then stops the engine's loop and live
    /// connection before quitting, so no request is cut off halfway.
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard let engine = session.engine else { return .terminateNow }
        Task {
            await session.actions.finish()
            await engine.stop()
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    // MARK: - Windows

    /// Shows the window for the session's state, then watches for it to
    /// change.
    private func showWindowForState() {
        let state = withObservationTracking {
            session.state
        } onChange: { [weak self] in
            Task { @MainActor in self?.showWindowForState() }
        }
        guard state != shownState else { return }
        let before = shownState
        shownState = state

        // The new window opens before the old one closes, since closing the
        // last one quits the app.
        switch state {
        case .signedIn:
            let main = MainWindowController(session: session)
            mainWindow = main
            main.showWindow(nil)
            smallWindow?.close()
            smallWindow = nil
        case .signedOut:
            // A new screen each time, so no address or password is left over,
            // unless only the line saying why has changed.
            if case .signedOut = before { return }
            showSmallWindow(
                title: "Sign In to \(Posthouse.name)",
                screen: SignInView(session: session, device: Self.device))
        case .needsUpdate:
            showSmallWindow(
                title: "Update \(Posthouse.name)",
                screen: NeedsUpdateView(quit: { NSApp.terminate(nil) }))
        case .mailWontOpen:
            showSmallWindow(
                title: "\(Posthouse.name) Can’t Open Your Mail",
                screen: MailWontOpenView(session: session, quit: { NSApp.terminate(nil) }))
        }
    }

    private func showSmallWindow(title: String, screen: some View) {
        let old: [NSWindowController?] = [smallWindow, mainWindow]
        let small = SmallWindowController(title: title, screen: screen)
        smallWindow = small
        small.showWindow(nil)
        for window in old { window?.close() }
        mainWindow = nil
    }

    // MARK: - Syncing

    @objc func syncNow(_ sender: Any?) {
        session.engine?.syncNow()
    }

    // MARK: - Signing out

    @objc func signOut(_ sender: Any?) {
        Task { await askToSignOut() }
    }

    private func askToSignOut() async {
        var warnedOf: Int?
        repeat {
            guard let window = mainWindow?.window, session.canSignOut else { return }
            await session.actions.finish()
            warnedOf = session.unsentActions
            let answer = await SignOutAlert.make(unsent: warnedOf).beginSheetModal(for: window)
            guard SignOutAlert.agreed(answer) else { return }
            // One made while the question was up, as when a body became Read, is asked about too.
            await session.actions.finish()
        } while SignOutAlert.mustAskAgain(warnedOf: warnedOf, now: session.unsentActions)
        await confirmSignOut()
    }

    private func confirmSignOut() async {
        do {
            try await session.signOut()
        } catch EngineError.SignedOut {
            // Already signed out, as when the Device was revoked meanwhile:
            // the app is returning to sign-in on its own.
        } catch {
            guard let window = mainWindow?.window else { return }
            let alert = NSAlert()
            alert.messageText = "Posthouse couldn’t sign out"
            if case EngineError.Offline = error {
                alert.informativeText =
                    "The server can’t be reached. Try again once this Mac is online."
            } else {
                alert.informativeText = "Something went wrong. Try again."
            }
            await alert.beginSheetModal(for: window)
        }
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem.action == #selector(signOut(_:)) {
            return session.canSignOut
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
