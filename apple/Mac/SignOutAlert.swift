import AppKit
import PosthouseShared

/// The question asked before signing out, which says what would be lost.
@MainActor
enum SignOutAlert {
    /// `unsent` is how many changes haven't reached the server. With any, Return cancels.
    static func make(unsent: Int) -> NSAlert {
        let alert = NSAlert()
        guard unsent > 0 else {
            alert.messageText = "Sign out of Posthouse on this Mac?"
            alert.informativeText =
                "The mail Posthouse keeps on this Mac is deleted. Your mail stays on the server, "
                + "and signing in again downloads it."
            alert.addButton(withTitle: "Sign Out").tag = signOut
            alert.addButton(withTitle: "Cancel")
            return alert
        }
        let changes = unsent == 1 ? "A change" : "\(unsent) changes"
        let they = unsent == 1 ? "it" : "them"
        let havent = unsent == 1 ? "hasn’t" : "haven’t"
        alert.alertStyle = .warning
        alert.messageText = "\(changes) you made \(havent) reached the server"
        alert.informativeText =
            "Signing out loses \(they) for good. To keep \(they), cancel, and sign out once this "
            + "Mac is online and up to date.\n\nThe mail Posthouse keeps on this Mac is deleted too. "
            + "Your mail stays on the server, and signing in again downloads it."
        // Return's button, so pressing it by habit loses nothing.
        alert.addButton(withTitle: "Cancel").keyEquivalent = "\r"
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
