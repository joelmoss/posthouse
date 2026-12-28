import AppKit
import Observation
import PosthouseShared
import SwiftUI

/// The app's windows. One is for the session's state: sign-in while signed out, the main window
/// while signed in, or why there is no mail to show. The others are those that drafts are written
/// in.
@MainActor
final class AppWindows {
    let composers: Composers
    let leaving: Leaving
    private(set) var main: MainWindowController?
    /// Sign-in, or why there is no mail to show.
    private(set) var small: SmallWindowController?
    /// Shows a window with the keyboard, or brings it forward. Tests, whose windows never show,
    /// only note it.
    var show: (NSWindowController) -> Void = { $0.showWindow(nil) }
    /// Asks on the main window, and hands over the answer. The sheet brings back a window that is
    /// closed or minimised. Tests give an answer.
    var ask: @MainActor (NSAlert, NSWindow) async -> NSApplication.ModalResponse = {
        await $0.ask(on: $1)
    }
    /// Quits the app, once `applicationShouldTerminate` allows it.
    var terminate: () -> Void = { NSApp.terminate(nil) }

    private let session: Session
    private let device: NewDevice
    private var shownState: Session.State?
    /// Called once signed out, for what is left of the mail outside the engine.
    var onSignedOut: () -> Void = {}
    /// The last message not sent that the main window has come back for.
    private var toldUnsentUpTo: Int64 = 0
    /// Draws the person to the app, if they are in another.
    var attract: () -> Void = { NSApp.requestUserAttention(.informationalRequest) }
    /// Puts this on the app's icon in the Dock, or takes it off.
    var badge: (String?) -> Void = { NSApp.dockTile.badgeLabel = $0 }

    /// `device` is what this Mac signs in as.
    init(session: Session, device: NewDevice) {
        self.session = session
        self.device = device
        composers = Composers(session: session)
        leaving = Leaving(session: session, composers: composers)
        leaving.askToSignOut = { [weak self] in await self?.askToSignOut(unsent: $0) ?? false }
        leaving.askToLoseFiles = { [weak self] in await self?.askToLoseFiles($0, to: $1) ?? true }
        composers.files.onFailure = { [weak self] in self?.tellOfFile() }
        leaving.onFailure = { [weak self] in await self?.signOutFailed($0) }
        watchUnsent()
    }

    /// Whether closing the last window quits the app. Not while a message waits to be sent, or it
    /// would go only once the app was next opened. Nor until the person has read of one that
    /// wasn't, which the app's icon tells of. Nor while a file of received mail is on its way to
    /// where the person saved or dropped it.
    var quitsWithLastWindow: Bool {
        unsent.isEmpty && !session.hasMessageWaiting && composers.files.count == 0
    }

    /// Shows the window for the session's state, then watches for it to change.
    func showForState() {
        let state = withObservationTracking {
            session.state
        } onChange: { [weak self] in
            Task { @MainActor in self?.showForState() }
        }
        guard state != shownState else { return }
        let before = shownState
        shownState = state

        // The new window opens before the old one closes, since closing the last one quits the app.
        switch state {
        case .signedIn:
            let main = MainWindowController(session: session, composers: composers)
            self.main = main
            showNew(main)
            small?.window?.closeWithItsSheets()
            small = nil
            composers.openStranded()
            // Each store counts its own.
            toldUnsentUpTo = 0
            tellOfUnsent()
        case .signedOut:
            onSignedOut()
            // A new screen each time, so no address or password is left over, unless only the line
            // saying why has changed.
            if case .signedOut = before { return }
            showSmall(
                title: "Sign In to \(Posthouse.name)",
                screen: SignInView(session: session, device: device))
        case .needsUpdate:
            showSmall(
                title: "Update \(Posthouse.name)",
                screen: NeedsUpdateView(quit: { [weak self] in self?.quit() }))
        case .mailWontOpen:
            showSmall(
                title: "\(Posthouse.name) Can’t Open Your Mail",
                screen: MailWontOpenView(session: session, quit: { [weak self] in self?.quit() }))
        }
    }

    /// The messages that weren't sent, which the person has yet to dismiss.
    private var unsent: [DroppedAction] { session.droppedActions.filter { $0.unsent != nil } }

    private func watchUnsent() {
        withObservationTracking {
            _ = session.droppedActions
        } onChange: { [weak self] in
            Task { @MainActor in
                self?.watchUnsent()
                self?.tellOfUnsent()
            }
        }
    }

    /// Whoever sent a message has long closed its window as the server refuses it. The main window
    /// says so, and comes back for that if it was closed too, behind a draft being written. One in
    /// the Dock stays there, so the app's icon says how many there are.
    private func tellOfUnsent() {
        let unsent = unsent
        badge(unsent.isEmpty ? nil : unsent.count.formatted())
        guard let main, let newest = unsent.map(\.position).max(), newest > toldUnsentUpTo
        else { return }
        toldUnsentUpTo = newest
        attract()
        bringBack(main)
    }

    /// A file couldn't be saved, which the main window says beside the attachment. It comes back
    /// for that if it was closed.
    private func tellOfFile() {
        if let main { bringBack(main) }
    }

    private func bringBack(_ main: MainWindowController) {
        guard let window = main.window, !window.isVisible, !window.isMiniaturized else { return }
        showNew(main)
    }

    private func showSmall(title: String, screen: some View) {
        let old: [NSWindowController?] = [small, main]
        let small = SmallWindowController(title: title, screen: screen)
        self.small = small
        showNew(small)
        for controller in old { controller?.window?.closeWithItsSheets() }
        main = nil
    }

    /// Shows the window for a new state. It comes up behind a draft that is being written, whose
    /// keyboard it mustn't take.
    private func showNew(_ controller: NSWindowController) {
        guard let draft = KeyboardHolder().window,
            composers.windows.contains(where: { $0.window === draft })
        else { return show(controller) }
        controller.window?.order(.below, relativeTo: draft.windowNumber)
    }

    /// Opens a new message from the Mailbox that the main window shows, or did as it was closed.
    func newMessage() { composers.newMessage(in: shownMailbox) }

    var canCompose: Bool { composers.canCompose(in: shownMailbox) }

    private var shownMailbox: Uuid? { main?.listController.list.view?.mailboxId }

    /// Brings back the window for the session's state, which can be closed while a draft is open.
    func showCurrent() {
        if let current = main ?? small { show(current) }
    }

    /// Brings it back as the app is opened again, such as by a click in the Dock, if it was closed.
    /// One in the Dock stays there, or it would take the keyboard from a draft.
    func reopen() {
        guard let window = (main ?? small)?.window, !window.isVisible, !window.isMiniaturized
        else { return }
        showCurrent()
    }

    /// Quits from a button. AppKit would end the app at once if code asked it to again while it
    /// waits for an answer about a draft.
    func quit() {
        if !leaving.isQuitting { terminate() }
    }

    // MARK: - Signing out

    private func askToSignOut(unsent: Int?) async -> Bool {
        guard let window = main?.window else { return false }
        return SignOutAlert.agreed(await ask(SignOutAlert.make(unsent: unsent), window))
    }

    private func askToLoseFiles(_ count: Int, to reason: FilesAlert.Reason) async -> Bool {
        guard let window = main?.window else { return true }
        return FilesAlert.agreed(await ask(FilesAlert.make(count: count, to: reason), window))
    }

    private func signOutFailed(_ error: any Error) async {
        guard let window = main?.window else { return }
        let alert = NSAlert()
        alert.messageText = "Posthouse couldn’t sign out"
        if case EngineError.Offline = error {
            alert.informativeText =
                "The server can’t be reached. Try again once this Mac is online."
        } else {
            alert.informativeText = "Something went wrong. Try again."
        }
        _ = await ask(alert, window)
    }
}
