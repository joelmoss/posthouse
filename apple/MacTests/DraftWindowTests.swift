import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// What a person writing a draft sees and types into, once the rest of the app wants something too.

/// Hands events to the windows for a while, as the app's own loop does.
@MainActor
func pump(
    sourceLocation: SourceLocation = #_sourceLocation, until isDone: () -> Bool
) async throws {
    let deadline = ContinuousClock.now + .seconds(10)
    while !isDone(), ContinuousClock.now < deadline {
        while let event = NSApp.nextEvent(
            matching: .any, until: .distantPast, inMode: .default, dequeue: true)
        {
            NSApp.sendEvent(event)
        }
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(isDone(), sourceLocation: sourceLocation)
}

/// Presses a key, which goes to whichever window has the keyboard by then.
@MainActor
private func press(_ characters: String, code: UInt16) throws {
    let event = try key(characters, code: code)
    guard let window = NSApp.keyWindow else { return }
    if !window.performKeyEquivalent(with: event) { window.sendEvent(event) }
}

/// What a person is asked that can't be undone.
enum Loss: CaseIterable { case mail, label }

/// With full keyboard access, a button of the question can have the keyboard, and Space presses it.
/// The key that led to it may still be down.
@MainActor
@Test(.enabled(if: windowsMayShow), arguments: Loss.allCases)
func aHeldSpaceNeverAgreesToALoss(_ loss: Loss) async throws {
    let office = try Office(isReal: true)
    try #require(NSApp.isFullKeyboardAccessEnabled, "bin/test-mac-vm turns it on")
    NSApp.setActivationPolicy(.regular)
    NSApp.finishLaunching()
    NSApp.activate(ignoringOtherApps: true)
    let own = aLabel("Work")
    office.engine.moreLabels.append(own)
    let trash = office.engine.moreLabels.first { $0.role == .trash }!
    let message = aMessage(labels: [trash.id, own.id])
    office.engine.threadMessages[message.threadId] = [message]
    let main = try #require(office.windows.main)
    let window = try #require(main.window)
    defer {
        window.closeWithItsSheets()
        // One still to come would be a key press in whichever test is next.
        NSApp.discardEvents(matching: [.keyDown, .keyUp], before: nil)
    }
    let label = loss == .mail ? trash : own
    let view = MailView(mailboxId: office.engine.mailbox.id, labelId: label.id)
    office.engine.viewRows[view] = [
        Row(
            threadId: message.threadId, sortedAt: .now, receivedAt: .now, subject: "Hello",
            snippet: "", people: [], messageCount: 1, unread: true, starred: false)
    ]
    office.events.yield(.viewsChanged([view]))
    try await pump { main.sidebarController.outlineView.numberOfRows > 4 }
    main.listController.list.show(view)
    main.listController.tableView.selectRowIndexes([0], byExtendingSelection: false)
    window.makeKeyAndOrderFront(nil)
    window.makeFirstResponder(main.listController.tableView)
    try await pump { NSApp.keyWindow === window }

    func ask() { loss == .mail ? main.deleteForever(nil) : main.deleteLabel(nil) }
    func isKept() -> Bool {
        office.engine.deletions.isEmpty && office.engine.labelEdits.isEmpty
    }
    func post(_ type: NSEvent.EventType, _ characters: String, code: UInt16, held: Bool = false)
        throws
    {
        let event = NSEvent.keyEvent(
            with: type, location: .zero, modifierFlags: [],
            timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: NSApp.keyWindow?.windowNumber ?? 0, context: nil,
            characters: characters, charactersIgnoringModifiers: characters, isARepeat: held,
            keyCode: code)
        NSApp.postEvent(try #require(event), atStart: false)
    }
    /// Hands over what was posted, and gives it time to be acted on.
    func settle() async throws {
        var rounds = 0
        try await pump {
            rounds += 1
            return rounds > 40
        }
    }
    var hadKeyboard: [Bool] = []
    for tabs in 0..<3 {
        ask()
        try await pump { window.attachedSheet?.isKeyWindow == true }
        let sheet = try #require(window.attachedSheet)
        let agree = try #require(
            parts(of: sheet, NSButton.self).first { $0.title.hasPrefix("Delete") })
        for _ in 0..<tabs {
            try post(.keyDown, "\t", code: 48)
            try post(.keyUp, "\t", code: 48)
        }
        try await settle()
        hadKeyboard.append(sheet.firstResponder === agree)
        for _ in 0..<20 { try post(.keyDown, " ", code: 49, held: true) }
        try await settle()
        #expect(isKept(), "after \(tabs) tabs")
        try post(.keyUp, " ", code: 49)
        try await settle()
        #expect(isKept(), "after \(tabs) tabs, and letting go")
        if window.attachedSheet != nil { try press("\u{1b}", code: 53) }
        try await pump { window.attachedSheet == nil }
    }
    // It never starts there.
    #expect(hadKeyboard == [false, true, false])

    // Pressed afresh there, Space agrees, so the keys above did reach it.
    ask()
    try await pump { window.attachedSheet?.isKeyWindow == true }
    let sheet = try #require(window.attachedSheet)
    let agree = parts(of: sheet, NSButton.self).first { $0.title.hasPrefix("Delete") }
    sheet.makeFirstResponder(agree)
    try post(.keyDown, " ", code: 49)
    try post(.keyUp, " ", code: 49)
    try await pump { !isKept() }
}

/// Space may be what pressed Send, and still be down as the question comes up with the keyboard on
/// the button that sends.
@MainActor
@Test(.enabled(if: windowsMayShow))
func aHeldSpaceNeverSendsWithoutASubject() async throws {
    let office = try Office(isReal: true)
    try #require(NSApp.isFullKeyboardAccessEnabled, "bin/test-mac-vm turns it on")
    NSApp.setActivationPolicy(.regular)
    NSApp.finishLaunching()
    NSApp.activate(ignoringOtherApps: true)
    let controller = try office.begin()
    controller.announce = { _ in }
    typeIn("ada@example.org", into: controller.composer.to.textView)
    let window = try #require(controller.window)
    defer {
        NSApp.discardEvents(matching: [.keyDown, .keyUp], before: nil)
        window.closeWithItsSheets()
        office.windows.main?.window?.closeWithItsSheets()
    }
    try await pump { NSApp.keyWindow === window }
    let sending = Work { await controller.send()?.value }
    try await pump { window.attachedSheet?.isKeyWindow == true }
    let sheet = try #require(window.attachedSheet)
    let agree = try #require(
        parts(of: sheet, NSButton.self).first { $0.title == "Send Without Subject" })
    sheet.makeFirstResponder(agree)
    func post(_ type: NSEvent.EventType, held: Bool = false) throws {
        let event = NSEvent.keyEvent(
            with: type, location: .zero, modifierFlags: [],
            timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: sheet.windowNumber,
            context: nil, characters: " ", charactersIgnoringModifiers: " ", isARepeat: held,
            keyCode: 49)
        NSApp.postEvent(try #require(event), atStart: false)
    }

    for _ in 0..<20 { try post(.keyDown, held: true) }
    try post(.keyUp)
    var rounds = 0
    try await pump {
        rounds += 1
        return rounds > 40
    }
    #expect(window.attachedSheet === sheet)
    #expect(office.engine.sent.isEmpty)

    // Pressed afresh, it agrees.
    try post(.keyDown)
    try post(.keyUp)
    try await pump { !office.engine.sent.isEmpty }
    #expect(try await sending.end() == true)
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

/// The delete of an emptied draft is no save, so the engine doesn't wait for it as it does for
/// those.
@MainActor
@Test func signingOutWaitsForEveryOtherChangeToo() async throws {
    let office = try Office()
    office.leaving.patience = .seconds(3)
    office.engine.unsent = .success(1)
    let signingOut = Work { await office.leaving.signOut() }
    try await Task.sleep(for: .milliseconds(200))
    #expect(office.asked.isEmpty)
    office.engine.unsent = .success(0)
    try await office.answer(false)
    _ = try await signingOut.end()
    #expect(office.asked == ["Sign out of Posthouse on this Mac?"])

    // Not while it can't get there, nor for ever.
    office.engine.unsent = .success(1)
    office.events.yield(.status(.offline(retryAt: .now)))
    try await until { office.session.status != .syncing }
    office.leaving.patience = .seconds(60)
    let offline = Work { await office.leaving.signOut() }
    try await office.answer(false)
    _ = try await offline.end()
    office.events.yield(.status(.idle))
    try await until { office.session.status == .idle }
    office.leaving.patience = .milliseconds(100)
    let waiting = Work { await office.leaving.signOut() }
    try await office.answer(false)
    _ = try await waiting.end()
    #expect(office.asked.dropFirst() == Array(
        repeating: "A change you made hasn’t reached the server", count: 2)[...])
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
    let calls = engine.draftCalls.count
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
    let since = Array(engine.draftCalls.dropFirst(calls))
    let expected: [Erased: [String]] = [
        .unkept: [], .kept: ["delete emptied"], .saved: ["delete emptied"],
    ]
    #expect(since == expected[erased])
    // For good, and not to Trash.
    if let message { #expect(engine.threadMessages[message.threadId] == []) }
    #expect(engine.labelChanges.isEmpty)
}

/// The window closes with its empty text not yet kept, kept, or saved, which makes it a draft of
/// its own. The engine sees to it when this Mac hasn't heard of the other Device's save.
@MainActor
@Test(arguments: ["not kept", "kept", "saved"])
func whatAnotherDeviceMadeOfAnEmptiedDraftStays(emptyIs: String) async throws {
    let office = try Office()
    let engine = office.engine
    let controller = try office.begin()
    let (view, keeper) = (controller.composer.textView, controller.keeper)
    typeIn("oops", into: view)
    await keeper.finish()
    let drafts = try #require(Office.labels.first { $0.role == .drafts })
    var message = aMessage(raw: "from there", labels: [drafts.id])
    message.id = try #require(engine.draftStates[keeper.id]).messageId
    engine.threadMessages[message.threadId] = [message]
    engine.draftStates[keeper.id]?.place = .replaced
    office.events.yield(.viewsChanged([engine.inbox]))
    try await until { keeper.status == .replaced }
    view.selectAll(nil)
    view.delete(nil)
    var copy = aMessage(raw: "empty", labels: [drafts.id])
    copy.id = UUID()
    if emptyIs == "kept" {
        engine.saveError = .Bug(reason: "busy")
        await keeper.finish()
        engine.saveError = nil
    } else if emptyIs == "saved" {
        await keeper.finish()
        engine.threadMessages[copy.threadId] = [copy]
        engine.draftStates[keeper.id]?.messageId = copy.id
    }

    let closing = Work { await controller.finishAndClose() }

    #expect(try await closing.end())
    #expect(engine.threadMessages[message.threadId] == [message])
    #expect(engine.draftStates[keeper.id] == nil)
    #expect(engine.threadMessages[copy.threadId] == (emptyIs == "saved" ? [] : nil))
}

/// The server says that it kept a save as another Message while the delete waits for a change
/// before it. What the draft was before that is another Device's.
@MainActor
@Test(arguments: [true, false])
func aDraftIsDeletedAsWhatItHasBecome(isEmptied: Bool) async throws {
    let office = try Office()
    let engine = office.engine
    let controller = try office.begin()
    let (view, keeper) = (controller.composer.textView, controller.keeper)
    typeIn("oops", into: view)
    await keeper.finish()
    let drafts = try #require(Office.labels.first { $0.role == .drafts })
    let trash = try #require(Office.labels.first { $0.role == .trash })
    var (theirs, ours) = (aMessage(labels: [drafts.id]), aMessage(labels: [drafts.id]))
    theirs.id = try #require(engine.draftStates[keeper.id]).messageId
    ours.id = UUID()
    engine.threadMessages[theirs.threadId] = [theirs]
    let gate = ManualPause()
    engine.onFlag = { try? await gate.wait() }
    office.session.actions.mark(
        .starred, set: true, mailboxID: engine.mailbox.id, threadID: theirs.threadId, undo: nil)
    try await until { gate.count == 1 }
    if isEmptied {
        view.selectAll(nil)
        view.delete(nil)
        Task { await controller.finishAndClose() }
        for _ in 0..<50 { await Task.yield() }
    } else {
        controller.trashThread(nil)
        try await until { office.composers.windows.isEmpty }
    }
    for _ in 0..<20 { await Task.yield() }

    engine.threadMessages[ours.threadId] = [ours]
    engine.draftStates[keeper.id]?.messageId = ours.id
    gate.end()
    let call = isEmptied ? "delete emptied" : "trash"
    try await until { engine.draftCalls.contains(call) }
    await office.session.actions.finish()

    #expect(engine.threadMessages[theirs.threadId]?[0].labels == [drafts.id])
    let left = engine.threadMessages[ours.threadId]?.map(\.labels)
    #expect(left == (isEmptied ? [] : [[drafts.id, trash.id]]))
    try await until { office.composers.windows.isEmpty }
}

/// The window's text is no longer what Drafts has, so there is nothing of it to delete until
/// something is typed.
@MainActor
@Test func aDraftReplacedElsewhereCantBeDeletedUntilItIsTypedInto() async throws {
    let office = try Office()
    let engine = office.engine
    let controller = try office.begin()
    let (view, keeper) = (controller.composer.textView, controller.keeper)
    let item = NSMenuItem(
        title: "", action: #selector(ComposerWindowController.trashThread(_:)), keyEquivalent: "")
    typeIn("Hello", into: view)
    await keeper.finish()
    #expect(controller.validateMenuItem(item))
    let drafts = try #require(Office.labels.first { $0.role == .drafts })
    let trash = try #require(Office.labels.first { $0.role == .trash })
    var (theirs, ours) = (aMessage(labels: [drafts.id]), aMessage(labels: [drafts.id]))
    theirs.id = try #require(engine.draftStates[keeper.id]).messageId
    ours.id = UUID()
    engine.threadMessages = [theirs.threadId: [theirs], ours.threadId: [ours]]
    engine.draftStates[keeper.id]?.place = .replaced
    office.events.yield(.viewsChanged([engine.inbox]))
    try await until { keeper.status == .replaced }

    #expect(!controller.validateMenuItem(item))
    #expect(item.title == "Delete Draft")
    controller.trashThread(nil)
    for _ in 0..<20 { await Task.yield() }
    #expect(office.composers.windows.count == 1 && !engine.draftCalls.contains("trash"))

    // Nor if the store says that the server has this one's text too, and the line is still true.
    engine.draftStates[keeper.id]?.place = .server
    engine.draftStates[keeper.id]?.isReplaced = true
    office.events.yield(.viewsChanged([engine.inbox]))
    for _ in 0..<50 { await Task.yield() }
    #expect(!controller.validateMenuItem(item))
    #expect(controller.composer.statusLine.stringValue == DraftStatus.replaced.text)

    // Too large to save, so nothing sets it apart from the other's.
    engine.saveError = .DraftTooLarge
    typeIn("!", into: view)
    await keeper.finish()
    #expect(keeper.status == .tooLarge && !controller.validateMenuItem(item))

    engine.saveError = nil
    typeIn("!", into: view)
    #expect(controller.validateMenuItem(item))
    // The server keeps it as another.
    let (id, copy) = (keeper.id, ours.id)
    engine.onSave = { engine.draftStates[id]?.messageId = copy }
    controller.trashThread(nil)
    try await until { office.composers.windows.isEmpty }
    await office.session.actions.finish()
    #expect(office.asked.isEmpty)
    #expect(engine.threadMessages[theirs.threadId] == [theirs])
    #expect(engine.threadMessages[ours.threadId]?[0].labels == [drafts.id, trash.id])
}

@MainActor
@Test func aReplacedDraftClosesWithoutAWord() async throws {
    let office = try Office()
    let controller = try office.begin()
    typeIn("Hello", into: controller.composer.textView)
    await controller.keeper.finish()
    office.engine.draftStates[controller.keeper.id]?.place = .replaced
    office.events.yield(.viewsChanged([office.engine.inbox]))
    try await until { controller.keeper.status == .replaced }

    let closing = Work { await controller.finishAndClose() }

    #expect(try await closing.end())
    #expect(office.asked.isEmpty && !office.engine.draftCalls.contains("trash"))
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

// MARK: - In Trash

/// A draft that Drafts shows, saved, with its Message, which a test moves to Trash and back.
@MainActor
private func aSavedDraft() async throws -> (Office, ComposerWindowController, (Bool) -> Void) {
    let office = try Office()
    let controller = try office.begin()
    typeIn("Hello", into: controller.composer.textView)
    await controller.keeper.finish()
    let drafts = try #require(Office.labels.first { $0.role == .drafts })
    let trash = try #require(Office.labels.first { $0.role == .trash })
    var message = aMessage(labels: [drafts.id])
    message.id = try #require(office.engine.draftStates[controller.keeper.id]).messageId
    let move = { (toTrash: Bool) in
        message.labels = toTrash ? [drafts.id, trash.id] : [drafts.id]
        office.engine.threadMessages[message.threadId] = [message]
        office.events.yield(.viewsChanged([office.engine.inbox]))
    }
    return (office, controller, move)
}

@MainActor
@Test func aDraftInTrashCanBeReadAndCopiedAndIsWrittenOnOnceItIsOut() async throws {
    let (_, controller, move) = try await aSavedDraft()
    let composer = controller.composer
    let view = composer.textView
    view.setSelectedRange(NSRange(location: 1, length: 3))
    var said: [String] = []
    composer.announce = { said.append($0) }

    move(true)
    try await until { !view.isEditable }
    #expect(composer.fields.allSatisfy { !$0.textView.isEditable })
    let why = "This draft is in Trash, with all you typed. Move it out of Trash to edit it."
    #expect(composer.statusLine.stringValue == why)
    #expect(said == [why])
    #expect(view.string == "Hello" && view.selectedRange() == NSRange(location: 1, length: 3))
    let pasteboard = NSPasteboard.withUniqueName()
    defer { pasteboard.releaseGlobally() }
    #expect(view.isSelectable)
    #expect(view.writeSelection(to: pasteboard, types: view.writablePasteboardTypes))
    #expect(pasteboard.string(forType: .string) == "ell")

    move(false)
    try await until { view.isEditable }
    #expect(view.selectedRange() == NSRange(location: 1, length: 3))
    #expect(composer.statusLine.stringValue == DraftStatus.saved.text)
    #expect(said.count == 1)
    typeIn("i", into: view)
    #expect(view.string == "Hio")
}

/// Another Mac deletes it before what was typed last is kept. The word goes as it shows.
@MainActor
@Test func whatWasTypedAsADraftWentToTrashGoesWithIt() async throws {
    let (office, controller, move) = try await aSavedDraft()
    let view = controller.composer.textView
    typeIn(", you ", into: view)
    composeWord("にほ", in: view)

    move(true)
    try await until { controller.keeper.status == .inTrash }

    #expect(!view.isEditable && !view.hasMarkedText())
    #expect(view.string == "Hello, you にほ")
    #expect(office.engine.drafts[controller.keeper.id]?.text == "Hello, you にほ")
    #expect(office.engine.draftStates[controller.keeper.id]?.place == .server)
}

/// What is wrong with it still shows, with why it takes no text.
@MainActor
@Test(arguments: [DraftStatus.tooLarge, .failed])
func aDraftInTrashStillSaysWhatIsWrong(status: DraftStatus) async throws {
    let (office, controller, move) = try await aSavedDraft()
    if status == .failed {
        office.engine.writeError = .Bug(reason: "the disk is full")
    } else {
        office.engine.saveError = .DraftTooLarge
    }
    typeIn("!", into: controller.composer.textView)

    move(true)
    try await until { controller.keeper.status == status }

    let line = controller.composer.statusLine
    #expect(!controller.composer.isEditable)
    #expect(line.stringValue == status.text + " This draft is in Trash, so it can’t be edited.")
    let item = NSMenuItem(
        title: "", action: #selector(ComposerWindowController.trashThread(_:)), keyEquivalent: "")
    #expect(!controller.validateMenuItem(item))
    move(false)
    try await until { controller.composer.isEditable }
    #expect(line.stringValue == status.text)
}

// MARK: - As a draft opens

/// Nothing in the app has it once it has failed, but the person has yet to read it.
@MainActor
@Test(.enabled(if: windowsMayShow), arguments: [true, false])
func theWindowThatSaysWhyADraftWontOpenStays(isUpFirst: Bool) async throws {
    let office = try Office(isReal: true)
    let (mailbox, id) = (office.engine.mailbox.id, UUID())
    office.engine.openable[[mailbox, id]] = .failure(.DraftNotPlain)
    let download = ManualPause()
    office.engine.onOpenDraft = { try? await download.wait() }
    let mine = { NSApp.windows.filter { $0.title == "Draft" && $0.isVisible } }
    var shows = 0
    let show = office.composers.showOpening
    office.composers.showOpening = {
        shows += 1
        show($0)
    }
    office.composers.open(draft: id, in: mailbox)
    try await pump { download.count == 1 }
    if isUpFirst { try await pump { shows == 1 } }
    let before = shows
    download.end()
    try await pump { shows == before + 1 }
    let settled = ContinuousClock.now + .milliseconds(300)
    try await pump { ContinuousClock.now > settled }

    #expect(mine().count == 1)
    mine().first?.performClose(nil)
    #expect(mine().isEmpty)
    office.windows.main?.close()
}

@MainActor
@Test(.enabled(if: windowsMayShow))
func aLongDraftOpensAtItsStart() async throws {
    let office = try Office(isReal: true)
    let (mailbox, id) = (office.engine.mailbox.id, UUID())
    let text = String(repeating: "The quick brown fox jumps over it.\n", count: 2_000)
    let content = DraftContent(
        to: "ada@example.org", cc: "", bcc: "", subject: "Long", text: text)
    office.engine.openable[[mailbox, id]] = .success(OpenDraft(id: id, content: content))
    office.composers.open(draft: id, in: mailbox)
    try await until { office.composers.windows.count == 1 }
    let controller = office.composers.windows[0]
    let view = controller.composer.textView
    let window = try #require(controller.window)
    for width in [640, 400, 900] {
        window.setContentSize(NSSize(width: width, height: 520))
        try await pump { true }
        try await Task.sleep(for: .milliseconds(100))
        #expect(window.firstResponder === view)
        #expect(view.selectedRange() == NSRange(location: 0, length: 0))
        #expect((view.enclosingScrollView?.contentView.bounds.minY ?? 1) <= 0)
    }
    window.close()
    office.windows.main?.close()
}

// MARK: - What the system writes by itself

/// AppKit's grey guesses go into the text as a half-composed word does, with nothing to tell them
/// by, so none may be made. Writing Tools show what they would write beside the text.
@MainActor
@Test func nothingIsWrittenIntoADraftThatThePersonHasntTaken() throws {
    let composer = try Office().begin().composer
    for view in composer.fields.map(\.textView) + [composer.textView] {
        #expect(view.inlinePredictionType == .no)
        #expect(view.mathExpressionCompletionType == .no)
        #expect(view.allowedWritingToolsResultOptions == .plainText)
    }
    for field in [composer.to, composer.cc, composer.bcc] {
        #expect(field.textView.writingToolsBehavior == .none)
    }
    #expect(composer.subject.textView.writingToolsBehavior == .limited)
    #expect(composer.textView.writingToolsBehavior == .limited)
}

// MARK: - The lines above the text

/// Until the person comes to a line, which goes on from its end. AppKit scrolls to the caret only
/// in a window that shows.
@MainActor
@Test(.enabled(if: windowsMayShow))
func aLongLineOpensAtItsStart() async throws {
    let office = try Office(isReal: true)
    let people = (1...20).map { "Person \($0) <person\($0)@example.org>" }.joined(separator: "\n")
    let id = UUID()
    let content = DraftContent(
        to: people, cc: people, bcc: people, subject: String(repeating: "long ", count: 200),
        text: "Hello")
    office.engine.openable[[office.engine.mailbox.id, id]] = .success(
        OpenDraft(id: id, content: content))
    office.composers.open(draft: id, in: office.engine.mailbox.id)
    try await until { office.composers.windows.count == 1 }
    let composer = office.composers.windows[0].composer
    let window = try #require(office.composers.windows[0].window)
    for width in [640, 380, 900] {
        window.setContentSize(NSSize(width: width, height: 520))
        try await Task.sleep(for: .milliseconds(200))
        for field in composer.fields { #expect(field.contentView.bounds.minY == 0) }
    }

    window.makeFirstResponder(composer.to.textView)
    typeIn("!", into: composer.to.textView)
    #expect(composer.to.textView.string == people + "!")
    #expect(composer.to.contentView.bounds.minY > 0)

    // A click lands on what it was aimed at, since nothing moves under it.
    NSApp.setActivationPolicy(.regular)
    NSApp.finishLaunching()
    NSApp.activate(ignoringOtherApps: true)
    window.makeKeyAndOrderFront(nil)
    try await pump { NSApp.keyWindow === window }
    let cc = composer.cc.textView
    let aim = cc.convert(NSPoint(x: 30, y: 12), to: nil)
    for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
        let click = try #require(
            NSEvent.mouseEvent(
                with: type, location: aim, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        NSApp.postEvent(click, atStart: false)
    }
    let down = NSApp.nextEvent(
        matching: .leftMouseDown, until: .now + 5, inMode: .default, dequeue: true)
    window.sendEvent(try #require(down))
    #expect(window.firstResponder === cc)
    #expect(composer.cc.contentView.bounds.minY == 0)
    #expect(cc.selectedRange().location < 20)
    window.closeWithItsSheets()
    office.windows.main?.close()
}

/// Wherever it is scrolled to, and in any script.
@MainActor
@Test(arguments: [
    "Ada <ada@example.org>", "日本語 <nihongo@example.org>", "עברית 👩‍👩‍👧 <a@example.org>",
])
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
