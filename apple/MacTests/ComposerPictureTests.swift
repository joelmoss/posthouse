import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

/// Long lines above the text, each scrolled to its end, at the smallest and in a wider window. No
/// line is cut through, and the address it is from is all there.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aLongDraftLooksRight(appearance: NSAppearance.Name) {
    _ = NSApplication.shared
    let many = (1...30).map { "Person \($0) <person\($0)@a-long-domain.example.org>" }
        .joined(separator: "\n")
    let content = DraftContent(
        to: many, cc: "short@example.org", bcc: "日本語 <nihongo@example.org>\n" + many,
        subject: String(repeating: "A subject that goes on, 件名も長い, ", count: 9), text: "Hello")
    let from = "a.rather.long.name.for.somebody@a-rather-long-domain-name.example.org"
    let all = NSView(frame: NSRect(x: 0, y: 0, width: 1100, height: 460))
    all.appearance = NSAppearance(named: appearance)
    all.wantsLayer = true
    all.effectiveAppearance.performAsCurrentDrawingAppearance {
        all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    for (x, width) in [(0, 380), (390, 710)] {
        let composer = ComposerViewController(
            content: content, from: from, font: .systemFont(ofSize: 13))
        composer.announce = { _ in }
        composer.view.frame = NSRect(x: x, y: 0, width: width, height: 460)
        for view in composer.fields.map(\.textView) + [composer.textView] {
            view.isContinuousSpellCheckingEnabled = false
        }
        composer.show(.saved)
        all.addSubview(composer.view)
        for _ in 0..<3 { composer.view.layoutSubtreeIfNeeded() }
        for view in composer.fields.map(\.textView) { view.scrollToEndOfDocument(nil) }
    }

    expectLooksRight(all, in: appearance, testName: "aLongDraftLooksRight")
}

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

/// Two composers whose drafts are in Trash, where they can be read but not edited: one with all
/// that was typed, and one at its smallest whose latest text is too large to save.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aDraftInTrashLooksRight(appearance: NSAppearance.Name) {
    _ = NSApplication.shared
    let content = DraftContent(
        to: "Ada Lovelace <ada@example.org>", cc: "", bcc: "", subject: "Lunch on Thursday?",
        text: "Hello Ada,\n\nShall we say one o’clock?\n\nJoel")
    let all = NSView(frame: NSRect(x: 0, y: 0, width: 1021, height: 380))
    all.appearance = NSAppearance(named: appearance)
    all.wantsLayer = true
    all.effectiveAppearance.performAsCurrentDrawingAppearance {
        all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    for (x, width, status) in [(0, 640, DraftStatus.inTrash), (641, 380, .tooLarge)] {
        let composer = ComposerViewController(
            content: content, from: "joel@example.com", font: .systemFont(ofSize: 13))
        composer.announce = { _ in }
        composer.view.frame = NSRect(x: x, y: 0, width: width, height: 380)
        for view in composer.fields.map(\.textView) + [composer.textView] {
            view.isContinuousSpellCheckingEnabled = false
        }
        composer.show(status, isInTrash: true)
        composer.isEditable = false
        all.addSubview(composer.view)
        for _ in 0..<3 { composer.view.layoutSubtreeIfNeeded() }
    }

    expectLooksRight(all, in: appearance, testName: "aDraftInTrashLooksRight")
}
