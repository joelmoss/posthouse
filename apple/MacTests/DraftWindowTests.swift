import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// What a person writing a draft sees and types into, once the rest of the app wants something too.

/// Hands events to the windows for a while, as the app's own loop does.
@MainActor
private func pump(until isDone: () -> Bool) async throws {
    let deadline = ContinuousClock.now + .seconds(10)
    while !isDone(), ContinuousClock.now < deadline {
        while let event = NSApp.nextEvent(
            matching: .any, until: .distantPast, inMode: .default, dequeue: true)
        {
            NSApp.sendEvent(event)
        }
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(isDone())
}

/// Presses a key, which goes to whichever window has the keyboard by then.
@MainActor
private func press(_ characters: String, code: UInt16) throws {
    let event = try key(characters, code: code)
    guard let window = NSApp.keyWindow else { return }
    if !window.performKeyEquivalent(with: event) { window.sendEvent(event) }
}

/// A real app in front, with a Thread selected in Inbox, and a draft being written over it.
@MainActor
private func aDraftOverTheMail() async throws -> (Office, NSWindow, ComposerWindowController) {
    let office = try Office(isReal: true)
    NSApp.setActivationPolicy(.regular)
    NSApp.finishLaunching()
    NSApp.activate(ignoringOtherApps: true)
    let message = aMessage(labels: [office.engine.inboxLabel.id])
    office.engine.threadMessages[message.threadId] = [message]
    office.engine.inboxRows = [
        Row(
            threadId: message.threadId, sortedAt: .now, receivedAt: .now, subject: "Hello",
            snippet: "", people: [], messageCount: 1, unread: true, starred: false)
    ]
    let main = try #require(office.windows.main)
    let window = try #require(main.window)
    main.listController.list.show(office.engine.inbox)
    main.listController.tableView.selectRowIndexes([0], byExtendingSelection: false)
    window.makeFirstResponder(main.listController.tableView)

    let controller = try office.begin()
    let draft = try #require(controller.window)
    draft.makeFirstResponder(controller.composer.subject.textView)
    try await pump { NSApp.keyWindow === draft }
    return (office, window, controller)
}

@MainActor
private func expectTyping(
    _ controller: ComposerWindowController, _ office: Office,
    sourceLocation: SourceLocation = #_sourceLocation
) throws {
    let subject = controller.composer.subject.textView
    #expect(NSApp.keyWindow === controller.window, sourceLocation: sourceLocation)
    #expect(controller.window?.firstResponder === subject, sourceLocation: sourceLocation)
    let before = subject.string
    try press("e", code: 14)
    try press("#", code: 20)
    #expect(subject.string == before + "e#", sourceLocation: sourceLocation)
}

/// The next letters would archive and delete the Thread selected behind the draft.
@MainActor
@Test(.enabled(if: windowsMayShow))
func theKeyboardComesBackToADraftAfterAQuestion() async throws {
    let (office, main, controller) = try await aDraftOverTheMail()

    let signingOut = Work { await office.leaving.signOut() }
    try await pump { main.attachedSheet?.isKeyWindow == true }
    try press("\u{1b}", code: 53)
    // At once, as somebody who types on does.
    try press("e", code: 14)
    try press("#", code: 20)
    try await pump { signingOut.isDone }
    try expectTyping(controller, office)

    // A failure is told on the main window too.
    office.engine.signOutError = .Offline
    let failing = Work { await office.leaving.signOut() }
    try await pump { main.attachedSheet?.isKeyWindow == true }
    office.answer(office.questions[0], true)
    try await pump { office.engine.signOutCalls == 1 && main.attachedSheet?.isKeyWindow == true }
    office.answer(office.questions[0], false)
    try await pump { failing.isDone }
    try expectTyping(controller, office)

    #expect(office.engine.labelChanges.isEmpty)
    #expect(office.engine.flagChanges.isEmpty)
    controller.window?.closeWithItsSheets()
    main.closeWithItsSheets()
}

/// Quitting asks about a draft behind the one being written.
@MainActor
@Test(.enabled(if: windowsMayShow))
func theKeyboardComesBackAfterAQuitIsCalledOff() async throws {
    let (office, main, controller) = try await aDraftOverTheMail()
    let other = try office.beginUnkept()
    controller.window?.makeKeyAndOrderFront(nil)
    let quitting = Work { await office.leaving.quit() }
    try await pump { other.window?.attachedSheet?.isKeyWindow == true }
    try press("\u{1b}", code: 53)
    try await pump { quitting.isDone }

    try expectTyping(controller, office)
    for window in [other.window, controller.window, main] { window?.closeWithItsSheets() }
}

@MainActor
@Test(.enabled(if: windowsMayShow))
func signInComesUpWithoutTheKeyboardOfADraft() async throws {
    let (office, _, controller) = try await aDraftOverTheMail()
    office.endSignIn()
    try await pump { office.windows.small != nil && office.windows.main == nil }
    for _ in 0..<20 { try await Task.sleep(for: .milliseconds(10)) }

    let signIn = try #require(office.windows.small?.window)
    #expect(signIn.isVisible)
    #expect(NSApp.keyWindow === controller.window)
    #expect(NSApp.orderedWindows.first { $0.isVisible } === controller.window)
    controller.window?.closeWithItsSheets()
    signIn.close()
}

// MARK: - Leaving

@MainActor
@Test func signingOutWaitsForTheLastSavesBeforeItCountsWhatIsUnsent() async throws {
    let office = try Office()
    let engine = office.engine
    engine.countsDrafts = true
    engine.savesReachServer = false
    engine.onFinishSaves = {
        for id in engine.draftStates.keys { engine.draftStates[id]?.place = .server }
    }
    let controller = try office.begin()
    typeIn("Hello", into: controller.composer.textView)

    let signingOut = Work { await office.leaving.signOut() }
    try await office.answer(false)
    _ = try await signingOut.end()
    #expect(office.asked == ["Sign out of Posthouse on this Mac?"])
}

/// Where the text had got before it was erased.
enum Erased: CaseIterable { case unkept, kept, saved }

@MainActor
@Test(arguments: Erased.allCases)
func aDraftErasedBeforeItsWindowClosesIsTakenOut(erased: Erased) async throws {
    let office = try Office()
    let engine = office.engine
    if erased == .kept { engine.saveError = .Bug(reason: "busy") }
    let controller = try office.begin()
    let view = controller.composer.textView
    typeIn("oops", into: view)
    if erased != .unkept { await controller.keeper.finish() }
    engine.saveError = nil
    let saves = engine.draftCalls.filter { $0 == "save" }.count
    let message = try engine.draftStates[controller.keeper.id].map { state in
        let drafts = try #require(Office.labels.first { $0.role == .drafts })
        var message = aMessage(labels: [drafts.id])
        message.id = state.messageId
        engine.threadMessages[message.threadId] = [message]
        return message
    }
    view.selectAll(nil)
    view.delete(nil)

    let closing = Work { await controller.finishAndClose() }

    #expect(try await closing.end())
    #expect(office.asked.isEmpty)
    #expect(engine.draftStates[controller.keeper.id] == nil)
    #expect(engine.draftCalls.filter { $0 == "save" }.count == saves, "no empty draft is saved")
    let trash = try #require(Office.labels.first { $0.role == .trash })
    let isInTrash = try message.map {
        try #require(engine.threadMessages[$0.threadId]?.first).labels.contains(trash.id)
    }
    #expect(isInTrash == [.unkept: nil, .kept: false, .saved: true][erased])
}

@MainActor
@Test func aDraftFromDraftsStaysThoughItIsEmptied() async throws {
    let office = try Office()
    let id = UUID()
    let content = DraftContent(to: "", cc: "", bcc: "", subject: "", text: "Hello")
    office.engine.openable[[office.engine.mailbox.id, id]] = .success(
        OpenDraft(id: id, content: content))
    office.composers.open(draft: id, in: office.engine.mailbox.id)
    try await until { office.composers.windows.count == 1 }
    let controller = office.composers.windows[0]
    controller.composer.textView.selectAll(nil)
    controller.composer.textView.delete(nil)

    let closing = Work { await controller.finishAndClose() }
    #expect(try await closing.end())
    #expect(office.engine.draftCalls == ["write ", "save"])
}

/// All of it laid out took ten seconds, and each letter at the end more than one.
@MainActor
@Test func aVeryLongDraftOpensAndTakesTextAtOnce() async throws {
    let text = String(repeating: "The quick brown fox jumps over it. 日本語も。\n", count: 80_000)
    let office = try Office()
    let id = UUID()
    let content = DraftContent(to: "", cc: "", bcc: "", subject: "", text: text)
    office.engine.openable[[office.engine.mailbox.id, id]] = .success(
        OpenDraft(id: id, content: content))
    let begun = ContinuousClock.now
    office.composers.open(draft: id, in: office.engine.mailbox.id)
    try await until { office.composers.windows.count == 1 }
    let controller = office.composers.windows[0]
    controller.window?.layoutIfNeeded()
    let view = controller.composer.textView
    view.setSelectedRange(NSRange(location: (view.string as NSString).length, length: 0))
    typeIn("z", into: view)
    await controller.keeper.finish()

    #expect(ContinuousClock.now - begun < .seconds(3))
    #expect(office.engine.drafts[id]?.text == text + "z")
}

// MARK: - The lines above the text

/// Wherever it is scrolled to, and in any script.
@MainActor
@Test(arguments: ["Ada <ada@example.org>", "日本語 <nihongo@example.org>", "עברית 👩‍👩‍👧 <a@example.org>"])
func noLineAboveTheTextIsCutThrough(person: String) throws {
    let people = Array(repeating: person, count: 12).joined(separator: "\n")
    let composer = ComposerViewController(
        content: DraftContent(to: people, cc: "", bcc: "", subject: people, text: ""))
    let window = NSWindow(contentViewController: composer)
    window.setContentSize(NSSize(width: 380, height: 420))
    composer.view.layoutSubtreeIfNeeded()
    for field in composer.fields {
        let line = field.line
        for y in stride(from: 0, through: field.textView.frame.height, by: 7) {
            field.textView.scroll(NSPoint(x: 0, y: y))
            let shown = field.contentView.bounds
            #expect(shown.minY.truncatingRemainder(dividingBy: line) == 0)
            #expect(shown.height.truncatingRemainder(dividingBy: line) == 0)
        }
        let layout = try #require(field.textView.layoutManager)
        layout.enumerateLineFragments(
            forGlyphRange: NSRange(location: 0, length: layout.numberOfGlyphs)
        ) { rect, _, _, _, _ in #expect(rect.height == line) }
    }
}
