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
        overlayScrollers(in: composer.view)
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
        overlayScrollers(in: composer.view)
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

/// The lines between the text of a reply and its quote, at the smallest and in a wider window with
/// larger text. The message quoted was empty: a web view draws only on the screen.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aReplyLooksRight(appearance: NSAppearance.Name) async throws {
    _ = NSApplication.shared
    let (session, engine, _) = try aSignedInSession()
    let all = NSView(frame: NSRect(x: 0, y: 0, width: 1021, height: 420))
    all.appearance = NSAppearance(named: appearance)
    all.wantsLayer = true
    all.effectiveAppearance.performAsCurrentDrawingAppearance {
        all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    var kept: [ComposerViewController] = []
    for (x, width, points) in [(0, 380, 13), (381, 640, 17)] as [(CGFloat, CGFloat, CGFloat)] {
        var draft = aReply(html: "", hasRemoteContent: true)
        draft.content.text = points == 13 ? "" : "Hello Ada,\n\nOne o’clock suits me.\n\nJoel"
        let webView = try #require(session.makeQuoteWebView(for: draft.id, in: engine.mailbox.id))
        let composer = ComposerViewController(
            content: draft.content, quote: (try #require(draft.quote), webView),
            from: "joel@example.com", font: .systemFont(ofSize: points))
        composer.announce = { _ in }
        overlayScrollers(in: composer.view)
        composer.view.frame = NSRect(x: x, y: 0, width: width, height: 420)
        for view in composer.fields.map(\.textView) + [composer.textView] {
            view.isContinuousSpellCheckingEnabled = false
        }
        composer.show(points == 13 ? .new : .saved)
        all.addSubview(composer.view)
        try await until { webView.contentHeight != nil }
        for _ in 0..<3 { composer.view.layoutSubtreeIfNeeded() }
        kept.append(composer)
    }

    expectLooksRight(all, in: appearance, testName: "aReplyLooksRight")
}

/// One forwarded at the smallest, with a file that there is no room for, and one in larger text.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aForwardLooksRight(appearance: NSAppearance.Name) async throws {
    _ = NSApplication.shared
    let (session, engine, _) = try aSignedInSession()
    let all = NSView(frame: NSRect(x: 0, y: 0, width: 1021, height: 520))
    all.appearance = NSAppearance(named: appearance)
    all.wantsLayer = true
    all.effectiveAppearance.performAsCurrentDrawingAppearance {
        all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    var kept: [ComposerViewController] = []
    for (x, width, points) in [(0, 380, 13), (381, 640, 17)] as [(CGFloat, CGFloat, CGFloat)] {
        let isSmall = points == 13
        let film = "Film of the whole site, final cut.mov"
        let leftOut = [LeftOutFile(name: film, size: 19_200_000, why: .tooLarge)]
        var draft = aForward(leftOut: isSmall ? leftOut : [], html: "")
        if !isSmall {
            draft.content.to = "cat@example.org"
            draft.content.text = "What do you think?\n\nJoel"
        }
        let webView = try #require(session.makeQuoteWebView(for: draft.id, in: engine.mailbox.id))
        let composer = ComposerViewController(
            content: draft.content, quote: (try #require(draft.quote), webView),
            leftOut: draft.leftOut, from: "joel@example.com", font: .systemFont(ofSize: points))
        composer.announce = { _ in }
        overlayScrollers(in: composer.view)
        composer.view.frame = NSRect(x: x, y: 0, width: width, height: 520)
        for view in composer.fields.map(\.textView) + [composer.textView] {
            view.isContinuousSpellCheckingEnabled = false
        }
        composer.show(files: draft.files)
        composer.show(isSmall ? .new : .saved)
        all.addSubview(composer.view)
        try await until { webView.contentHeight != nil }
        for _ in 0..<3 { composer.view.layoutSubtreeIfNeeded() }
        kept.append(composer)
    }

    expectLooksRight(all, in: appearance, testName: "aForwardLooksRight")
}

/// The small window while a forward's files come.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aForwardOnItsWayLooksRight(appearance: NSAppearance.Name) throws {
    _ = NSApplication.shared
    let small = OpeningDraftWindowController(
        title: "Forward", says: "Getting the original message…", draftID: UUID())
    small.show(
        BeginningDownload(id: UUID(), received: 3_100_000, total: 12_400_000, isWaiting: false))
    let view = try #require(small.window?.contentView)
    view.appearance = NSAppearance(named: appearance)
    view.wantsLayer = true
    view.effectiveAppearance.performAsCurrentDrawingAppearance {
        view.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    view.layoutSubtreeIfNeeded()
    expectLooksRight(view, in: appearance, testName: "aForwardOnItsWayLooksRight")
}

/// Files below the text: one and a long name at the smallest, too many to show with one selected as
/// something is dragged in, and a large one on its way in larger text.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aDraftWithFilesLooksRight(appearance: NSAppearance.Name) {
    _ = NSApplication.shared
    let content = DraftContent(
        to: "Ada Lovelace <ada@example.org>", cc: "", bcc: "", subject: "Lunch on Thursday?",
        text: "Hello Ada,\n\nHere is what I promised.\n\nJoel")
    func file(_ name: String, _ size: UInt64) -> AttachedFile {
        AttachedFile(id: UUID(), name: name, contentType: "application/octet-stream", size: size)
    }
    let long = "A report whose name goes on for far longer than anybody would want, final 2.txt"
    let many = (1...9).map { file("Notes \($0).txt", UInt64($0) * 340_000) }
    let states: [(CGFloat, CGFloat, [AttachedFile])] = [
        (380, 13, [file("Menu.txt", 182_000), file(long, 1_240_000)]),
        (460, 13, many),
        (520, 17, [file("Holiday film.mov", 17_800_000), file("空のファイル.txt", 0)]),
    ]
    let all = NSView(frame: NSRect(x: 0, y: 0, width: 1362, height: 380))
    all.appearance = NSAppearance(named: appearance)
    all.wantsLayer = true
    all.effectiveAppearance.performAsCurrentDrawingAppearance {
        all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    var x: CGFloat = 0
    for (index, (width, points, files)) in states.enumerated() {
        let composer = ComposerViewController(
            content: content, from: "joel@example.com", font: .systemFont(ofSize: points))
        composer.announce = { _ in }
        overlayScrollers(in: composer.view)
        composer.view.frame = NSRect(x: x, y: 0, width: width, height: 380)
        x += width + 1
        for view in composer.fields.map(\.textView) + [composer.textView] {
            view.isContinuousSpellCheckingEnabled = false
        }
        composer.show(index == 2 ? .saving : .saved)
        all.addSubview(composer.view)
        composer.show(files: files)
        switch index {
        case 0:
            composer.explain(NotAttached.tooLarge(room: 3_249_000).text(of: ["Holiday film.mov"]))
        case 1:
            composer.attachments.table.selectRowIndexes([7], byExtendingSelection: false)
        default:
            composer.show(
                DraftUpload(
                    mailboxId: UUID(), messageId: UUID(), held: 9_400_000, total: 24_500_000))
        }
        for _ in 0..<3 { composer.view.layoutSubtreeIfNeeded() }
        composer.dropView.isHighlighted = index == 1
    }

    expectLooksRight(all, in: appearance, testName: "aDraftWithFilesLooksRight")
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
        overlayScrollers(in: composer.view)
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

/// What a draft that can't be sent says, at the smallest and in a wider window with larger text.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aDraftThatCantBeSentLooksRight(appearance: NSAppearance.Name) {
    _ = NSApplication.shared
    let content = DraftContent(
        to: "Ada Lovelace <ada@example.org>", cc: "a name that nobody has finished typing yet",
        bcc: "", subject: "Lunch on Thursday?", text: "Hello Ada,\n\nShall we say one o’clock?")
    let bad = SendRefusal.badRecipient(field: .cc, text: content.cc)
    let states: [(CGFloat, CGFloat, CGFloat, SendRefusal)] = [
        (0, 380, 13, bad), (381, 380, 13, .tooLarge), (762, 640, 17, .nobodyNamed),
    ]
    let all = NSView(frame: NSRect(x: 0, y: 0, width: 1402, height: 380))
    all.appearance = NSAppearance(named: appearance)
    all.wantsLayer = true
    all.effectiveAppearance.performAsCurrentDrawingAppearance {
        all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    for (x, width, points, refusal) in states {
        var content = content
        if refusal == .nobodyNamed { (content.to, content.cc) = ("", "") }
        let composer = ComposerViewController(
            content: content, from: "joel@example.com", font: .systemFont(ofSize: points))
        composer.announce = { _ in }
        overlayScrollers(in: composer.view)
        composer.view.frame = NSRect(x: x, y: 0, width: width, height: 380)
        for view in composer.fields.map(\.textView) + [composer.textView] {
            view.isContinuousSpellCheckingEnabled = false
        }
        composer.show(.saved)
        all.addSubview(composer.view)
        composer.show(refusal)
        for _ in 0..<3 { composer.view.layoutSubtreeIfNeeded() }
    }

    expectLooksRight(all, in: appearance, testName: "aDraftThatCantBeSentLooksRight")
}

/// The window's title and its Send button, at the smallest. AppKit draws the button's colour only
/// on the screen, so in light its symbol is white on white here. In a real window it is on blue, or
/// on grey behind another.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aDraftsWindowLooksRight(appearance: NSAppearance.Name) throws {
    _ = NSApplication.shared
    let (session, engine, _) = try aSignedInSession()
    let content = DraftContent(
        to: "ada@example.org", cc: "", bcc: "", subject: "Lunch on Thursday, or on Friday?",
        text: "Hello Ada,\n\nShall we say one o’clock?")
    let keeper = DraftKeeper(
        session: session, mailboxID: engine.mailbox.id, id: UUID(), opened: content)
    let controller = ComposerWindowController(
        keeper: keeper, content: content, address: "joel@example.com")
    defer { controller.close() }
    let window = try #require(controller.window)
    window.appearance = NSAppearance(named: appearance)
    window.setFrame(NSRect(x: 0, y: 0, width: 380, height: 380), display: false)
    controller.composer.textView.isContinuousSpellCheckingEnabled = false
    controller.composer.subject.textView.isContinuousSpellCheckingEnabled = false
    window.layoutIfNeeded()
    let frame = try #require(window.contentView?.superview)

    expectLooksRight(frame, in: appearance, testName: "aDraftsWindowLooksRight")
}

/// The notice over messages that weren't sent, at the list's smallest: one with another change, the
/// two that say most, with long subjects, and more than there are lines for. Then those past the
/// daily limit: one that can go later with a long subject and one that can go by now, one that never
/// can, and the first two again in a wide list. Last, those from a Domain in review and from one
/// that was refused, with a long subject on each in turn.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aMessageThatWasntSentLooksRight(appearance: NSAppearance.Name) async throws {
    func star(_ position: Int64) -> DroppedAction {
        DroppedAction(
            position: position, add: [.starred], remove: [], addLabels: [], removeLabels: [],
            labelChange: nil, messageCount: 1, subject: "Lunch", savesDraft: false,
            reason: .tooOld)
    }
    let long = String(repeating: "A subject that goes on ", count: 9)
    let lunch = "Lunch on Thursday?"
    let ready = UnsentReason.dailyLimit(retryAt: Date(timeIntervalSince1970: 0))
    // Midnight UTC on 30 December 2099, so that it is always still to come.
    let later = UnsentReason.dailyLimit(retryAt: Date(timeIntervalSince1970: 4_102_272_000))
    let lists = [
        [star(1), unsent(2, lunch, .domainNotReady)],
        [unsent(1, long, .sendingNotAllowed), unsent(2, long, .alreadySent)],
        [star(1), star(2)] + (3...5).map { unsent($0, lunch, .draftInTrash) },
        [unsent(1, lunch, ready), unsent(2, long, later)],
        [unsent(1, lunch, .dailyLimit(retryAt: nil))],
        [unsent(1, lunch, ready), unsent(2, long, later)],
        [unsent(1, lunch, .domainRefused), unsent(2, long, .domainInReview)],
        [unsent(1, lunch, .domainInReview), unsent(2, long, .domainRefused)],
    ]
    try await expectNoticesLookRight(
        lists, widths: [280, 280, 280, 280, 280, 600, 280, 280], in: appearance,
        testName: "aMessageThatWasntSentLooksRight")
}

/// The notice over messages to addresses that don't exist, at the list's smallest: to one, two of
/// those, to many, two to several that are very long, with long subjects, and one of those over
/// others that are each to be found somewhere else.
@MainActor
@Test(
    .disabled(
        if: ProcessInfo.processInfo.environment["CI"] == "true" && macOS != snapshotMacOS,
        "the snapshots were recorded on macOS \(snapshotMacOS)"),
    arguments: [NSAppearance.Name.aqua, .darkAqua])
func aMessageToAddressesThatDontExistLooksRight(appearance: NSAppearance.Name) async throws {
    let lunch = "Lunch on Thursday?"
    let one = UnsentReason.suppressedAddresses(addresses: ["ann@example.org"])
    let names = ["ann", "bob", "cat"] + (4...20).map { "person\($0)" }
    let many = UnsentReason.suppressedAddresses(addresses: names.map { "\($0)@example.org" })
    let longName = String(repeating: "somebody", count: 30) + "@example.org"
    let long = UnsentReason.suppressedAddresses(addresses: Array(repeating: longName, count: 5))
    let longSubject = String(repeating: "A subject that goes on ", count: 9)
    let lists = [
        [unsent(1, lunch, one)],
        [unsent(1, lunch, one), unsent(2, "Dinner", one)],
        [unsent(1, lunch, many)],
        [unsent(1, longSubject, long), unsent(2, longSubject, long)],
        [
            unsent(1, lunch, .tooOld), unsent(2, lunch, .draftInTrash), unsent(3, lunch, .tooLarge),
            unsent(4, longSubject, long),
        ],
    ]
    try await expectNoticesLookRight(
        lists, in: appearance, testName: "aMessageToAddressesThatDontExistLooksRight")
}

private func unsent(_ position: Int64, _ subject: String, _ why: UnsentReason) -> DroppedAction {
    let content = DraftContent(to: "", cc: "", bcc: "", subject: "", text: "")
    let draft = StrandedDraft(mailboxId: UUID(), draft: OpenDraft(id: UUID(), content: content))
    return DroppedAction(
        position: position, add: [], remove: [], addLabels: [], removeLabels: [],
        labelChange: nil, messageCount: 1, subject: subject, savesDraft: false,
        reason: .tooOld, unsent: Unsent(why: why, draft: draft))
}

/// Checks the picture of a list with each of these over it, side by side, each at the list's
/// smallest unless `widths` says how wide.
@MainActor
private func expectNoticesLookRight(
    _ lists: [[DroppedAction]], widths: [CGFloat]? = nil, in appearance: NSAppearance.Name,
    testName: String
) async throws {
    _ = NSApplication.shared
    // What the toolbar leaves of the smallest window.
    let height: CGFloat = 428
    let widths = widths ?? lists.map { _ in 280 }
    let width = widths.reduce(0) { $0 + $1 + 10 } - 10
    let all = NSView(frame: NSRect(x: 0, y: 0, width: width, height: height))
    all.appearance = NSAppearance(named: appearance)
    all.wantsLayer = true
    all.effectiveAppearance.performAsCurrentDrawingAppearance {
        all.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    }
    var controllers: [ThreadListViewController] = []
    var x: CGFloat = 0
    for (dropped, width) in zip(lists, widths) {
        let (session, engine, events) = try aSignedInSession()
        engine.dropped = dropped
        let controller = ThreadListViewController(session: session)
        controllers.append(controller)
        controller.view.frame = NSRect(x: x, y: 0, width: width, height: height)
        x += width + 10
        all.addSubview(controller.view)
        events.yield(.actionsDropped)
        try await until {
            all.layoutSubtreeIfNeeded()
            return session.droppedActions.count == dropped.count
                && controller.scrollView.frame.height < 320
        }
    }
    // Some of the list always shows.
    #expect(controllers.allSatisfy { $0.scrollView.frame.height > 60 })

    expectLooksRight(all, in: appearance, testName: testName)
}

/// Whether scrollers take room of their own goes by the mouse that the guest finds, which it may do
/// between one test and the next.
@MainActor
private func overlayScrollers(in view: NSView) {
    (view as? NSScrollView)?.scrollerStyle = .overlay
    view.subviews.forEach(overlayScrollers)
}
