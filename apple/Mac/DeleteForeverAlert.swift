import AppKit
import PosthouseShared

/// Asks before mail is deleted for good.
@MainActor
enum DeleteForeverAlert {
    /// What the command that asks is called, for a Thread's Messages in Trash or for one of them.
    static func title(oneMessage: Bool = false) -> String {
        oneMessage ? "Delete Message Forever…" : "Delete Forever…"
    }

    /// `othersStay` is whether the Thread has mail out of Trash, which this isn't for. Return
    /// cancels, so pressing it by habit deletes nothing.
    static func make(_ messages: [Message], othersStay: Bool) -> NSAlert {
        let alert = NSAlert()
        alert.alertStyle = .warning
        let what: String
        if messages.count == 1 {
            let subject = messages[0].subject
            alert.messageText = "Delete this message forever?"
            what = subject.isEmpty ? "It goes" : "“\(shortened(subject))” goes"
        } else {
            alert.messageText = "Delete \(messages.count) messages forever?"
            what = "They go"
        }
        alert.informativeText =
            "\(what) from this Mac now, and from your other devices as they sync. You can’t undo "
            + "this."
            + (othersStay ? "\n\nThe rest of the thread isn’t in Trash, and stays." : "")
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        let button = alert.addButton(withTitle: "Delete Forever")
        button.hasDestructiveAction = true
        button.tag = delete
        return alert
    }

    static func agreed(_ response: NSApplication.ModalResponse) -> Bool {
        response.rawValue == delete
    }

    /// Why some or all of those asked about are still there, or nil if none is.
    static func kept(deleted: Int, of asked: Int) -> (message: String, because: String)? {
        let kept = asked - deleted
        guard kept > 0 else { return nil }
        if deleted == 0 {
            let it = asked == 1 ? "The message has" : "The messages have"
            return ("Nothing was deleted", "\(it) left Trash or changed since you were asked.")
        }
        let has = kept == 1 ? "has" : "have"
        return (
            "Not every message was deleted",
            "\(kept) of the \(asked) \(has) left Trash or changed since you were asked."
        )
    }

    /// A sender can write a subject of any length, which would push the buttons off the screen.
    private static func shortened(_ subject: String) -> String {
        subject.count > 100 ? "\(subject.prefix(99))…" : subject
    }

    /// A button's tag is what the alert answers with.
    private static let delete = 1
}
