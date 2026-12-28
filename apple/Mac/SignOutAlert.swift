import AppKit
import PosthouseShared

/// The question asked before signing out, which says what would be lost.
@MainActor
enum SignOutAlert {
    /// `unsent` is how many changes haven't reached the server, or nil if nobody can tell. Unless
    /// there are none, Return cancels.
    static func make(unsent: Int?) -> NSAlert {
        let alert = NSAlert()
        if unsent == 0 {
            alert.messageText = "Sign out of Posthouse on this Mac?"
            alert.informativeText =
                "The mail Posthouse keeps on this Mac is deleted. Your mail stays on the server, "
                + "and signing in again downloads it."
            alert.addButton(withTitle: "Sign Out").tag = signOut
            alert.addButton(withTitle: "Cancel")
            return alert
        }
        let loss: String
        switch unsent {
        case let unsent?:
            let changes = unsent == 1 ? "A change" : "\(unsent) changes"
            let they = unsent == 1 ? "it" : "them"
            let havent = unsent == 1 ? "hasn’t" : "haven’t"
            alert.messageText = "\(changes) you made \(havent) reached the server"
            loss = "Signing out loses \(they) for good. To keep \(they), cancel"
        case nil:
            alert.messageText = "Changes you made may not have reached the server"
            loss =
                "Posthouse couldn’t check. Signing out loses any that haven’t, for good. To keep "
                + "them, cancel"
        }
        alert.alertStyle = .warning
        alert.informativeText =
            "\(loss), and sign out once this Mac is online and up to date.\n\n"
            + "The mail Posthouse keeps on this Mac is deleted too. "
            + "Your mail stays on the server, and signing in again downloads it."
        // Return's button, so pressing it by habit loses nothing.
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        let button = alert.addButton(withTitle: "Sign Out Anyway")
        button.hasDestructiveAction = true
        button.tag = signOut
        return alert
    }

    /// Whether the answer was to sign out, whichever place its button had.
    static func agreed(_ response: NSApplication.ModalResponse) -> Bool {
        response.rawValue == signOut
    }

    /// A button's tag is what the alert answers with.
    private static let signOut = 1
}

/// The question asked before quitting or signing out, while files of received mail are on their way
/// to where the person saved them.
@MainActor
enum FilesAlert {
    enum Reason { case quit, signOut }

    static func make(count: Int, to reason: Reason) -> NSAlert {
        let alert = NSAlert()
        let isOne = count == 1
        alert.messageText =
            isOne ? "A file is still being saved" : "\(count) files are still being saved"
        let leave = reason == .quit ? "quit" : "sign out"
        alert.informativeText = "If you \(leave) now, \(isOne ? "it" : "they") won’t be saved."
        alert.alertStyle = .warning
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        let title = reason == .quit ? "Quit Anyway" : "Sign Out Anyway"
        let button = alert.addButton(withTitle: title)
        button.hasDestructiveAction = true
        button.tag = agree
        return alert
    }

    static func agreed(_ response: NSApplication.ModalResponse) -> Bool {
        response.rawValue == agree
    }

    private static let agree = 1
}
