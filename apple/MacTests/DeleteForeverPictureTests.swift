import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

/// The question at its longest: several Messages, of a Thread with others that stay.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func theDeleteForeverQuestionLooksRight(appearance: NSAppearance.Name) throws {
    _ = NSApplication.shared
    let alert = DeleteForeverAlert.make([aMessage(), aMessage(), aMessage()], othersStay: true)
    // The app's own, which a test doesn't have.
    alert.icon = NSImage(systemSymbolName: "envelope", accessibilityDescription: nil)
    // Return's button is in the accent colour, which is the person's own.
    alert.buttons[0].keyEquivalent = ""
    alert.layout()
    let view = try #require(alert.window.contentView)
    alert.window.contentView = NSView()

    expectLooksRight(
        backdrop(view, view.frame.size, appearance), in: appearance,
        testName: "theDeleteForeverQuestionLooksRight")
}
