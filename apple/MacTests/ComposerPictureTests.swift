import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

/// Three composers side by side: a new one, one saved, and one at its smallest with far too many
/// recipients, larger text and a warning.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aComposerLooksRight(appearance: NSAppearance.Name) {
    _ = NSApplication.shared
    let many = (1...20).map { "person\($0)@example.org" }.joined(separator: ", ")
    let states: [(DraftContent, DraftStatus, CGFloat)] = [
        (DraftContent(to: "", cc: "", bcc: "", subject: "", text: ""), .new, 13),
        (
            DraftContent(
                to: "Ada Lovelace <ada@example.org>, grace@example.org", cc: "",
                bcc: "eve@example.org", subject: "Lunch on Thursday?",
                text: "Hello both,\n\nShall we say one o’clock? 日本語も。\n\nJoel"), .saved, 13
        ),
        (
            DraftContent(
                to: many, cc: many, bcc: "",
                subject: "A subject that is far too long to fit on one line of a small window",
                text: "Hello"), .tooLarge, 17
        ),
    ]
    let all = NSView(frame: NSRect(x: 0, y: 0, width: 1140, height: 400))
    all.appearance = NSAppearance(named: appearance)
    all.wantsLayer = true
    all.effectiveAppearance.performAsCurrentDrawingAppearance {
        all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    for (index, (content, status, points)) in states.enumerated() {
        let composer = ComposerViewController(
            content: content, font: .systemFont(ofSize: points))
        composer.announce = { _ in }
        composer.view.frame = NSRect(x: index * 380, y: 0, width: 379, height: 400)
        // A misspelling's underline comes when the checker gets to it.
        for view in composer.fields.map(\.textView) + [composer.textView] {
            view.isContinuousSpellCheckingEnabled = false
        }
        composer.show(status)
        all.addSubview(composer.view)
        for _ in 0..<3 { composer.view.layoutSubtreeIfNeeded() }
    }

    expectLooksRight(all, in: appearance, testName: "aComposerLooksRight")
}
