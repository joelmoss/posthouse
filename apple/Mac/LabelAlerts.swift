import AppKit
import PosthouseShared

/// Asks for a Label's name. It says what is wrong with one as it is typed, and can be agreed to only
/// once nothing is.
@MainActor
final class LabelNameAlert: NSObject, NSTextFieldDelegate {
    let alert = NSAlert()
    let field = NSTextField()
    /// Why the name typed won't do.
    let note = NSTextField(wrappingLabelWithString: "")
    /// Says a line through VoiceOver, as the keyboard stays in the field.
    var announce: (String) -> Void = { VoiceOver.say($0, quietly: true) }
    private let refusal: (String) -> LabelRefusal?
    private static let width: CGFloat = 260

    var name: String { field.stringValue }

    /// For a new Label, nested under the one of this name if there is one. `address` is that of the
    /// Mailbox it is for, if there are others.
    static func toMake(
        under parent: String?, in address: String? = nil,
        refusal: @escaping (String) -> LabelRefusal?
    ) -> LabelNameAlert {
        LabelNameAlert(
            title: address.map { "New Label in \($0)" } ?? "New Label",
            explanation: "A slash nests it under another label, as in Work/Clients.",
            button: "Create", name: parent.map { "\($0)/" } ?? "", refusal: refusal)
    }

    /// To rename one, along with `nested` more under it.
    static func toRename(
        _ name: String, nested: Int, refusal: @escaping (String) -> LabelRefusal?
    ) -> LabelNameAlert {
        let explanation =
            if nested == 0 {
                "A slash nests it under another label, as in Work/Clients."
            } else {
                "The labels nested under it move with it."
            }
        return LabelNameAlert(
            title: "Rename “\(name)”", explanation: explanation, button: "Rename", name: name,
            refusal: refusal)
    }

    private init(
        title: String, explanation: String, button: String, name: String,
        refusal: @escaping (String) -> LabelRefusal?
    ) {
        self.refusal = refusal
        super.init()
        alert.messageText = title
        alert.informativeText = explanation
        alert.addButton(withTitle: button)
        alert.addButton(withTitle: "Cancel")

        field.stringValue = name
        field.placeholderString = "Name"
        field.setAccessibilityLabel("Label name")
        field.usesSingleLineMode = true
        field.cell?.isScrollable = true
        field.delegate = self
        field.frame = NSRect(x: 0, y: 38, width: Self.width, height: 24)
        note.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        note.textColor = .systemRed
        note.maximumNumberOfLines = 2
        note.lineBreakMode = .byWordWrapping
        note.cell?.truncatesLastVisibleLine = true
        note.frame = NSRect(x: 0, y: 0, width: Self.width, height: 32)
        let view = NSView(frame: NSRect(x: 0, y: 0, width: Self.width, height: 62))
        view.addSubview(field)
        view.addSubview(note)
        alert.accessoryView = view
        alert.window.initialFirstResponder = field
        check()
    }

    /// Puts the keyboard at the end of the name, once the alert shows, or it would replace what the
    /// Label is to be nested under.
    func didShow() {
        // An alert that a test only notes never takes the field into its window.
        guard field.window === alert.window else { return }
        alert.window.makeFirstResponder(field)
        field.currentEditor()?.selectedRange = NSRange(
            location: (name as NSString).length, length: 0)
    }

    func controlTextDidChange(_ notification: Notification) {
        let before = note.stringValue
        check()
        if !note.stringValue.isEmpty, note.stringValue != before { announce(note.stringValue) }
    }

    /// A name that ends in a slash waits for what comes after it.
    private func check() {
        let unfinished = name.trimmingCharacters(in: .whitespacesAndNewlines).hasSuffix("/")
        let refusal = unfinished ? .empty : refusal(name)
        note.stringValue = refusal?.explanation ?? ""
        note.toolTip = note.stringValue
        alert.buttons[0].isEnabled = refusal == nil
    }
}

/// Asks before a Label is deleted.
@MainActor
enum LabelDeletionAlert {
    /// Return cancels, so pressing it by habit deletes nothing.
    static func make(_ name: String, nested: Int) -> NSAlert {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Delete the label “\(name)”?"
        alert.informativeText =
            "It comes off every message that has it, on all your devices. No mail is deleted: a "
            + "message with no other label goes to the Inbox."
            + (nested == 0 ? "" : "\n\nThe labels nested under it stay.")
        alert.cancelByDefault(alert.addButton(withTitle: "Cancel"))
        let button = alert.addButton(withTitle: "Delete Label")
        button.hasDestructiveAction = true
        button.tag = delete
        return alert
    }

    static func agreed(_ response: NSApplication.ModalResponse) -> Bool {
        response.rawValue == delete
    }

    /// A button's tag is what the alert answers with.
    private static let delete = 1
}
