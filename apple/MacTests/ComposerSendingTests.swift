import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// Sending from a draft's window, which is never shown.

/// A new message's window, and what came of sending it.
@MainActor
private final class Outbox {
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let composers: Composers
    var shown: [ComposerWindowController] = []
    var asked: [NSAlert] = []
    var answer = NSApplication.ModalResponse.cancel
    var said: [String] = []
    let controller: ComposerWindowController

    var composer: ComposerViewController { controller.composer }
    var isOpen: Bool { !composers.windows.isEmpty }

    init(
        to: String = "ada@example.org", subject: String = "Lunch", text: String = "At one?"
    ) throws {
        _ = NSApplication.shared
        (session, engine, events) = try aSignedInSession()
        engine.moreLabels = [aLabel("Drafts", .drafts), aLabel("Trash", .trash)]
        composers = Composers(session: session)
        let never: @Sendable () async throws -> Void = { try await Task.sleep(for: .seconds(600)) }
        composers.pauses = .init(keep: never, save: { _ in try await never() })
        var shown: [ComposerWindowController] = []
        composers.show = { shown.append($0) }
        composers.newMessage(in: nil)
        controller = try #require(shown.first)
        composers.show = { [weak self] in self?.shown.append($0) }
        controller.ask = { [weak self] alert, _ in
            self?.asked.append(alert)
            return self?.answer ?? .cancel
        }
        controller.announce = { [weak self] in self?.said.append($0) }
        controller.composer.announce = { [weak self] in self?.said.append($0) }
        controller.currentEvent = { nil }
        typeIn(to, into: controller.composer.to.textView)
        typeIn(subject, into: controller.composer.subject.textView)
        typeIn(text, into: controller.composer.textView)
    }

    /// Presses Send, and returns whether it was sent.
    func send() async -> Bool { await controller.send()?.value ?? false }

    func item() throws -> NSToolbarItem {
        try #require(controller.window?.toolbar?.items.first { $0.itemIdentifier == .send })
    }
}

@MainActor
@Test func sendingClosesTheWindowAndSaysSo() async throws {
    let outbox = try Outbox()
    #expect(await outbox.send())

    #expect(outbox.engine.sent.map(\.subject) == ["Lunch"])
    #expect(outbox.engine.sent.map(\.text) == ["At one?"])
    #expect(!outbox.isOpen)
    #expect(outbox.asked.isEmpty)
    #expect(outbox.said == ["Sending message"])
}

@MainActor
@Test func sendingWorksOfflineAndSaysWhenItGoes() async throws {
    let outbox = try Outbox()
    outbox.events.yield(.status(.offline(retryAt: .now + 60)))
    try await until { outbox.session.status != .idle }
    #expect(await outbox.send())
    #expect(!outbox.isOpen)
    #expect(outbox.said == ["It will be sent once you’re back online"])
}

@MainActor
@Test func theToolbarAndTheMenuSend() throws {
    let outbox = try Outbox()
    let item = try outbox.item()
    #expect(item.label == "Send")
    #expect(item.action == #selector(ComposerWindowController.sendDraft(_:)))
    #expect(outbox.controller.validateToolbarItem(item))

    // As the Message menu's.
    let send = NSMenuItem(title: "Send", action: item.action, keyEquivalent: "d")
    #expect(outbox.controller.validateMenuItem(send))
}

/// The key goes on asking while it is held, and a second click comes before the first is done.
@MainActor
@Test func aHeldKeyOrADoubleClickSendsOnce() async throws {
    let outbox = try Outbox()
    let slow = ManualPause()
    outbox.engine.onSend = { try? await slow.wait() }
    func press(repeats: Bool) throws {
        let event = try #require(
            NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [.command, .shift], timestamp: 0,
                windowNumber: 0, context: nil, characters: "d", charactersIgnoringModifiers: "d",
                isARepeat: repeats, keyCode: 2))
        outbox.controller.currentEvent = { event }
        outbox.controller.sendDraft(nil)
    }
    // Held since before the window opened.
    try press(repeats: true)
    for _ in 0..<20 { await Task.yield() }
    #expect(slow.count == 0)

    try press(repeats: false)
    try press(repeats: false)
    try press(repeats: true)
    outbox.controller.currentEvent = { nil }
    outbox.controller.sendDraft(nil)
    #expect(!outbox.controller.validateToolbarItem(try outbox.item()))
    // Nothing typed now could be in what goes.
    #expect(!outbox.composer.isEditable)
    try await until { slow.count == 1 }
    slow.end()
    try await until { !outbox.isOpen }

    #expect(outbox.engine.sent.count == 1)
}

/// Closing it as it goes is no second thing to do, nor a reason to ask.
@MainActor
@Test func closingOrQuittingWhileItIsSentWaitsForThat() async throws {
    let outbox = try Outbox()
    let slow = ManualPause()
    outbox.engine.onSend = { try? await slow.wait() }
    let sending = try #require(outbox.controller.send())
    try await until { slow.count == 1 }
    let closing = Task { await outbox.controller.finishAndClose() }
    let quitting = Task { await outbox.controller.agreesToLoss() }
    slow.end()

    #expect(await sending.value)
    #expect(await closing.value)
    #expect(await quitting.value)
    #expect(outbox.engine.sent.count == 1)
    #expect(outbox.engine.draftCalls.filter { $0 == "save" }.isEmpty)
    #expect(outbox.asked.isEmpty)
}

@MainActor
@Test func halfAWordIsNeverSent() async throws {
    let outbox = try Outbox(text: "前")
    composeWord("にほ", in: outbox.composer.textView)

    #expect(outbox.controller.send() == nil)

    #expect(outbox.composer.textView.hasMarkedText(), "it can still be chosen")
    #expect(outbox.composer.statusLine.stringValue == "Finish the word you’re typing, then send.")
    #expect(outbox.said == ["Finish the word you’re typing, then send."])
    typeIn("日本", into: outbox.composer.textView)
    #expect(!outbox.composer.statusLine.stringValue.contains("Finish"))
    #expect(await outbox.send())
    #expect(outbox.engine.sent.map(\.text) == ["前日本"])
}

@MainActor
@Test func whoeverItCantGoToIsSaidAtThatField() async throws {
    let outbox = try Outbox(to: "")
    let composer = outbox.composer
    let window = try #require(outbox.controller.window)
    window.makeFirstResponder(composer.textView)

    #expect(await !outbox.send())
    #expect(outbox.isOpen)
    #expect(!composer.to.problem.isHidden)
    #expect(composer.to.problem.label.stringValue == "Add someone to send this to.")
    #expect(window.firstResponder === composer.to.textView)
    #expect(composer.isEditable)
    #expect(outbox.said == ["Add someone to send this to."])

    // Typing there takes the line away. A name begun in another field counts.
    typeIn("ada@example.org", into: composer.to.textView)
    #expect(composer.to.problem.isHidden)
    typeIn("bob@example.org, gra", into: composer.cc.textView)
    #expect(await !outbox.send())
    #expect(composer.to.problem.isHidden)
    #expect(composer.cc.problem.label.stringValue == "“gra” isn’t a whole email address.")
    #expect(window.firstResponder === composer.cc.textView)
    let typed = composer.cc.textView.string as NSString
    #expect(typed.substring(with: composer.cc.textView.selectedRange()) == "gra")
    #expect(outbox.engine.sent.isEmpty)

    typeIn("grace@example.org", into: composer.cc.textView)
    #expect(await outbox.send())
    #expect(outbox.engine.sent.map(\.cc) == ["bob@example.org, grace@example.org"])
}

/// The same letters can be part of somebody named before, who is right as they are.
@MainActor
@Test(arguments: [
    ("ada@example.org, ada", "ada", 17), ("ada, ada@example.org", "ada", 0),
    ("ada@example.org\nada ; bob@example.org", "ada", 16),
    ("\"ada\" <ada@example.org>, \"ada\"", "ada", 25),
    ("ada+b@example.org, 件名, (ada+b", "(ada+b", 23),
    // Nobody is there as it says, so the end, where the next letter does no harm.
    ("ada@example.org,\u{b}bob\u{b}b", "bob b", nil),
])
func theAddressAtFaultIsSelected(typed: String, person: String, at start: Int?) throws {
    let to = try Outbox(to: "").composer.to
    typeIn(typed, into: to.textView)
    let whole = to.textView.string as NSString
    to.select(person: person)
    let selected = to.textView.selectedRange()
    guard let start else {
        #expect(selected == NSRange(location: whole.length, length: 0))
        return
    }
    #expect(selected.location == start)
    let text = whole.substring(with: selected).trimmingCharacters(in: ["\""])
    #expect(text == person)
}

/// Anything can be pasted there. VoiceOver reads the line, and the text below needs the room.
@MainActor
@Test func aProblemQuotesOnlyTheStartOfALongName() async throws {
    let long = String(repeating: "a paragraph with no commas ", count: 200)
        .trimmingCharacters(in: .whitespaces)
    let outbox = try Outbox(to: long)
    #expect(await !outbox.send())
    let said = try #require(outbox.said.first)
    #expect(said.hasPrefix("“a paragraph with no commas "))
    #expect(said.hasSuffix("…” isn’t a whole email address."))
    #expect(said.count < 100)
    #expect(outbox.composer.to.problem.label.stringValue == said)
    #expect(outbox.composer.to.textView.selectedRange().length == (long as NSString).length)
}

/// Naming someone in Cc or Bcc is enough.
@MainActor
@Test func whatIsWrongWithAllThePeopleGoesOnceAnyChange() async throws {
    let outbox = try Outbox(to: "")
    let composer = outbox.composer
    for field in [composer.cc, composer.bcc] {
        #expect(await !outbox.send())
        #expect(!composer.to.problem.isHidden)
        typeIn("a", into: composer.subject.textView)
        #expect(!composer.to.problem.isHidden)
        typeIn("b", into: field.textView)
        #expect(composer.to.problem.isHidden)
        field.textView.selectAll(nil)
        field.textView.insertText("", replacementRange: field.textView.selectedRange())
    }

    // What is wrong with To alone stays until that changes.
    typeIn("gra", into: composer.to.textView)
    #expect(await !outbox.send())
    typeIn("b", into: composer.cc.textView)
    #expect(composer.to.problem.label.stringValue == "“gra” isn’t a whole email address.")
}

/// Why it wasn't sent matters less than that the text isn't safe, or can no longer be changed.
@MainActor
@Test func aNewWarningTakesThePlaceOfWhyItWasntSent() async throws {
    let outbox = try Outbox()
    outbox.engine.sendError = .SendRefused(refusal: .tooLarge)
    #expect(await !outbox.send())
    #expect(outbox.composer.statusLine.stringValue == "Too large to send. Make it shorter.")

    outbox.engine.isStoreClosed = true
    outbox.events.yield(.signedOut(.deviceRevoked(lost: nil)))
    try await until { !outbox.composer.isEditable }

    #expect(outbox.composer.statusLine.stringValue == DraftStatus.ended.text)
    #expect(outbox.said.last == DraftStatus.ended.text)
}

@MainActor
@Test func sendingWhatCantBeKeptSaysToCopyIt() async throws {
    let outbox = try Outbox()
    outbox.engine.writeError = .Bug(reason: "the disk is full")
    #expect(await !outbox.send())
    #expect(outbox.composer.statusLine.stringValue == DraftStatus.failed.text)
    #expect(outbox.said == [DraftStatus.failed.text])
    // The second try gets an answer too.
    #expect(await !outbox.send())
    #expect(outbox.composer.statusLine.stringValue == DraftStatus.failed.text)
    #expect(outbox.said == [DraftStatus.failed.text, DraftStatus.failed.text])
    #expect(outbox.isOpen)
}

/// Nothing else has the toolbar looked at again until the next event.
@MainActor
@Test func sendComesBackOnceClosingIsCalledOff() async throws {
    let outbox = try Outbox()
    let item = try outbox.item()
    item.isEnabled = true
    outbox.engine.writeError = .Bug(reason: "the disk is full")

    #expect(await !outbox.controller.finishAndClose())

    #expect(outbox.asked.count == 1)
    #expect(item.isEnabled)
    #expect(outbox.controller.validateToolbarItem(item))
}

@MainActor
@Test func whatTheEngineRefusesIsSaidInTheWindow() async throws {
    let outbox = try Outbox()
    outbox.engine.sendError = .SendRefused(refusal: .tooManyRecipients(count: 1204))
    #expect(await !outbox.send())
    #expect(
        outbox.composer.to.problem.label.stringValue
            == "This is to \(1204.formatted()) people. The most is 1,000.")

    outbox.engine.sendError = .SendRefused(refusal: .tooLarge)
    #expect(await !outbox.send())
    #expect(outbox.composer.to.problem.isHidden)
    #expect(outbox.composer.statusLine.stringValue == "Too large to send. Make it shorter.")
    #expect(outbox.controller.window?.firstResponder === outbox.composer.textView)

    outbox.engine.sendError = .Bug(reason: "the disk is full")
    #expect(await !outbox.send())
    #expect(outbox.composer.statusLine.stringValue.hasPrefix("Posthouse couldn’t send this."))
    #expect(outbox.composer.isEditable)
    #expect(outbox.isOpen)

    outbox.engine.sendError = nil
    #expect(await outbox.send())
}

/// The window can be open since before anyone could tell. Saying no keeps it open, and asks again
/// the next time.
@MainActor
@Test func aMessageThatWentAlreadyIsAskedAboutBeforeItGoesTwice() async throws {
    let outbox = try Outbox()
    outbox.engine.wasSentAlready = true
    for asked in 1...2 {
        #expect(await !outbox.send())
        #expect(outbox.asked.count == asked)
        #expect(outbox.asked.last?.messageText == "Send this message a second time?")
        #expect(outbox.engine.sent.isEmpty)
        #expect(outbox.isOpen)
        #expect(outbox.composer.isEditable)
    }

    outbox.answer = .init(rawValue: ComposerWindowController.agreed)
    #expect(await outbox.send())
    #expect(outbox.engine.sent.map(\.text) == ["At one?"])
    #expect(!outbox.isOpen)
}

@MainActor
@Test func aMessageWithNoSubjectIsAskedAboutOnce() async throws {
    let outbox = try Outbox(subject: "  ")
    #expect(await !outbox.send())
    #expect(outbox.asked.map(\.messageText) == ["Send this message without a subject?"])
    #expect(outbox.controller.window?.firstResponder === outbox.composer.subject.textView)
    #expect(outbox.engine.sent.isEmpty)

    outbox.answer = .init(rawValue: ComposerWindowController.agreed)
    outbox.engine.sendError = .SendRefused(refusal: .tooLarge)
    #expect(await !outbox.send())
    outbox.engine.sendError = nil
    #expect(await outbox.send())
    #expect(outbox.asked.count == 2, "not again, once it has been agreed to")
}

@MainActor
@Test func aDraftInTrashCantBeSent() async throws {
    let outbox = try Outbox()
    await outbox.controller.keeper.finish()
    outbox.engine.draftStates[outbox.controller.keeper.id]?.inTrash = true
    outbox.events.yield(.viewsChanged([outbox.engine.inbox]))
    try await until { outbox.controller.keeper.isInTrash }
    #expect(!outbox.controller.validateToolbarItem(try outbox.item()))
    #expect(outbox.controller.send() == nil)
}

// MARK: - A message that wasn't sent

/// Its window is long closed. The line over the list opens it again, with what it says by then.
@MainActor
@Test func aMessageThatWasntSentOpensFromTheLineThatSaysSo() async throws {
    let outbox = try Outbox()
    let main = MainWindowController(session: outbox.session, composers: outbox.composers)
    defer { main.close() }
    let id = outbox.controller.keeper.id
    #expect(await outbox.send())
    var content = DraftContent(
        to: "ada@example.org", cc: "", bcc: "", subject: "Lunch", text: "One")
    func dropped() -> DroppedAction {
        let draft = OpenDraft(id: id, content: content)
        return DroppedAction(
            position: 7, add: [], remove: [], addLabels: [], removeLabels: [], labelChange: nil,
            messageCount: 1, subject: "Lunch", savesDraft: false, reason: .tooOld,
            unsent: Unsent(
                why: .draftChanged,
                draft: StrandedDraft(mailboxId: outbox.engine.mailbox.id, draft: draft)))
    }
    outbox.engine.dropped = [dropped()]
    outbox.events.yield(.actionsDropped)
    try await until { outbox.session.droppedActions.count == 1 }
    // Written in since.
    content.text = "Two"
    outbox.engine.dropped = [dropped()]

    main.listController.onOpenUnsent(7)

    let window = try #require(outbox.shown.last)
    #expect(window.composer.textView.string == "Two")
    #expect(window.keeper.id == id)
    // Once more brings the same window forward.
    main.listController.onOpenUnsent(7)
    #expect(outbox.composers.windows.count == 1)
    // Sent again, there is nothing left to tell of.
    window.announce = { _ in }
    try await outbox.engine.writeDraft(
        mailboxId: outbox.engine.mailbox.id, id: id, content: content)
    #expect(await window.send()?.value == true)
    #expect(outbox.session.droppedActions.isEmpty)
}

/// A change to send a message that was given up, which is all the app is told.
private func notSent(_ position: Int64, _ why: UnsentReason = .tooOld) -> DroppedAction {
    DroppedAction(
        position: position, add: [], remove: [], addLabels: [], removeLabels: [], labelChange: nil,
        messageCount: 1, subject: "Lunch", savesDraft: false, reason: .tooOld,
        unsent: Unsent(why: why, draft: nil))
}

/// The app's windows, and what the person is shown of messages that weren't sent.
@MainActor
private final class Told {
    let office: Office
    var attracted = 0
    var badge: String?
    var mains: Int { office.shown.count { $0 is MainWindowController } }

    init() throws {
        office = try Office()
        office.windows.attract = { [weak self] in self?.attracted += 1 }
        office.windows.badge = { [weak self] in self?.badge = $0 }
    }

    func drop(_ dropped: [DroppedAction]) {
        office.engine.dropped = dropped
        office.events.yield(.actionsDropped)
    }
}

/// The main window was closed while another draft was written, so nothing else would say so.
@MainActor
@Test func aMessageThatWasntSentBringsBackTheMainWindow() async throws {
    let told = try Told()
    #expect(told.mains == 1)
    told.drop([notSent(3)])
    try await until { told.attracted == 1 }
    #expect(told.mains == 2)
    // Once for each.
    told.office.events.yield(.actionsDropped)
    told.office.events.yield(.viewsChanged([told.office.engine.inbox]))
    for _ in 0..<50 { await Task.yield() }
    #expect((told.mains, told.attracted) == (2, 1))
    told.office.windows.main?.close()
}

/// The window may be in the Dock, where it stays, and nothing bounces while the app is in front.
@MainActor
@Test func theDockSaysHowManyMessagesWerentSentUntilTheyAreRead() async throws {
    let told = try Told()
    let star = DroppedAction(
        position: 1, add: [.starred], remove: [], addLabels: [], removeLabels: [],
        labelChange: nil, messageCount: 1, subject: "Lunch", savesDraft: false, reason: .tooOld)
    told.drop([star, notSent(2)])
    try await until { told.badge == "1" }
    told.drop([star, notSent(2), notSent(3)])
    try await until { told.badge == "2" }
    // One is sent again.
    told.drop([star, notSent(3)])
    try await until { told.badge == "1" }
    told.office.session.dismissDroppedActions()
    try await until { told.badge == nil }
    told.office.windows.main?.close()
}

/// Each store counts from one again.
@MainActor
@Test func aMessageThatWasntSentIsToldOfAfterSigningInAgain() async throws {
    let told = try Told()
    told.drop([notSent(5)])
    try await until { told.attracted == 1 }
    told.office.endSignIn()
    try await until { told.office.windows.small != nil }
    #expect(told.badge == nil)
    try await told.office.signInAgain()
    try await until { told.office.windows.main != nil }
    let mains = told.mains

    told.drop([notSent(1)])
    try await until { told.attracted == 2 }
    #expect(told.mains == mains + 1)
    #expect(told.badge == "1")
    told.office.windows.main?.close()
}

/// The main window was closed as the message was written. Without the app, it would wait until
/// Posthouse is next opened, and nobody would hear that it was refused.
@MainActor
@Test func sendingFromTheLastWindowDoesntQuitTheApp() async throws {
    let told = try Told()
    let (office, engine) = (told.office, told.office.engine)
    #expect(office.windows.quitsWithLastWindow)
    let controller = try office.begin()
    controller.announce = { _ in }
    typeIn("ada@example.org", into: controller.composer.to.textView)
    typeIn("Lunch", into: controller.composer.subject.textView)
    let drafts = try #require(engine.moreLabels.first { $0.role == .drafts })
    let view = MailView(mailboxId: engine.mailbox.id, labelId: drafts.id)
    engine.onSend = {
        engine.viewRows[view] = [
            Row(
                threadId: UUID(), sortedAt: .now, receivedAt: .now, subject: "Lunch", snippet: "",
                people: [], messageCount: 1, unread: false, starred: false, isSending: true)
        ]
    }
    // AppKit asks as the window has closed.
    var quits: [Bool] = []
    let closing = NotificationCenter.default.addObserver(
        forName: NSWindow.willCloseNotification, object: controller.window, queue: nil
    ) { _ in
        MainActor.assumeIsolated { quits.append(office.windows.quitsWithLastWindow) }
    }
    defer { NotificationCenter.default.removeObserver(closing) }

    #expect(await controller.send()?.value == true)
    #expect(quits == [false])
    #expect(told.mains == 1, "nobody asked for it back")

    // Refused, it is told of there and then, and the app stays until that has been read.
    engine.viewRows[view] = []
    told.drop([notSent(1, .sendingNotAllowed)])
    try await until { told.mains == 2 }
    #expect(told.badge == "1")
    #expect(!office.windows.quitsWithLastWindow)
    office.session.dismissDroppedActions()
    #expect(office.windows.quitsWithLastWindow)
    office.windows.main?.close()
}

/// A message that waits is read in the reader, and Return or a double-click doesn't write in it.
@MainActor
@Test func aMessageThatWaitsToBeSentIsReadNotWritten() async throws {
    let outbox = try Outbox()
    let drafts = outbox.engine.moreLabels[0]
    var message = aMessage(labels: [drafts.id], flags: [.read])
    message.isSending = true
    outbox.engine.threadMessages[message.threadId] = [message]
    let view = MailView(mailboxId: outbox.engine.mailbox.id, labelId: drafts.id)
    outbox.engine.viewRows[view] = [
        Row(
            threadId: message.threadId, sortedAt: .now, receivedAt: .now, subject: "Lunch",
            snippet: "At one?", people: [], messageCount: 1, unread: false, starred: false,
            isSending: true)
    ]
    let main = MainWindowController(session: outbox.session, composers: outbox.composers)
    defer { main.close() }
    main.listController.list.show(view)
    main.listController.list.select(index: 0)
    #expect(!main.listController.editSelectedDraft())

    main.readerController.reader.open(
        mailboxID: outbox.engine.mailbox.id, threadID: message.threadId, view: view, role: .drafts)
    let shown = try #require(main.readerController.messageViews.first)
    #expect(shown.editButton.isHidden)
    #expect(shown.junkButton.isHidden)
    #expect(!shown.moveButton.isHidden)
    #expect(!shown.sendingBar.isHidden)
    #expect(shown.sendingBar.label.stringValue == "Waiting to send")
    #expect(shown.header.accessibilityLabel()?.contains("Waiting to send") == true)

    var failures: [String] = []
    main.present = { alert, _, _ in failures.append(alert.messageText) }
    outbox.engine.tooLate = [message.id]
    main.trashThread(nil)
    try await until { failures == ["That message may be on its way"] }
}
