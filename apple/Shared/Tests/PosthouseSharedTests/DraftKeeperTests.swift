import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

/// A draft being typed, whose pauses last until a test ends them.
@MainActor
private final class Writing {
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let (keep, save) = (ManualPause(), ManualPause())
    let keeper: DraftKeeper
    /// What has been typed.
    var text = ""

    init() throws {
        (session, engine, events) = try aSignedInSession()
        keeper = DraftKeeper(
            session: session, mailboxID: engine.mailbox.id, id: UUID(), opened: DraftKeeper.nothing,
            pauses: .init(
                keep: { [keep] in try await keep.wait() },
                save: { [save] _ in try await save.wait() }))
        keeper.content = { [weak self] in
            DraftContent(to: "", cc: "", bcc: "", subject: "", text: self?.text ?? "")
        }
    }

    func type(_ text: String) {
        self.text = text
        keeper.changed()
    }
}

@MainActor
@Test func aDraftIsKeptAfterAMomentAndSavedAfterAPause() async throws {
    let writing = try Writing()
    #expect(writing.keeper.status == .new)

    writing.type("H")
    #expect(writing.keeper.status == .edited)
    await waitUntil { writing.keep.count == 1 && writing.save.count == 1 }
    writing.type("Hello")
    // The first wait goes on, so that someone who never pauses is still kept.
    await waitUntil { writing.save.count == 1 }
    #expect(writing.keep.count == 1)
    writing.keep.end()
    await waitUntil { writing.engine.draftCalls == ["write Hello"] }
    #expect(writing.keeper.status == .edited)

    await waitUntil { writing.save.count == 1 }
    writing.save.end()
    await waitUntil { writing.keeper.status == .saved }
    #expect(writing.engine.draftCalls == ["write Hello", "save"])
}

@MainActor
@Test func finishingKeepsAndSavesAtOnceAndOnlyWhatChanged() async throws {
    let writing = try Writing()
    await writing.keeper.finish()
    #expect(writing.engine.draftCalls.isEmpty)

    writing.type("Hello")
    await writing.keeper.finish()
    await writing.keeper.finish()

    #expect(writing.engine.draftCalls == ["write Hello", "save"])
}

/// As while a window closes, whose text can still be changed until AppKit hears otherwise.
@MainActor
@Test func finishingGoesOnUntilAllThatWasTypedMeanwhileIsKept() async throws {
    let writing = try Writing()
    let slow = ManualPause()
    writing.engine.onWrite = { try? await slow.wait() }
    writing.type("one")
    let finishing = Task { await writing.keeper.finish() }
    await waitUntil { slow.count == 1 }
    writing.type("one, two")
    #expect(writing.keeper.loss == .text)
    slow.end()
    await waitUntil { slow.count == 1 }
    slow.end()
    await finishing.value

    #expect(writing.engine.draftCalls.last == "save")
    #expect(writing.engine.drafts[writing.keeper.id]?.text == "one, two")
    #expect(writing.keeper.loss == .nothing)
}

@MainActor
@Test func typingWhileAWriteIsOnItsWayIsKeptAfterIt() async throws {
    let writing = try Writing()
    let slow = ManualPause()
    writing.engine.onWrite = { try? await slow.wait() }
    writing.type("one")
    let first = Task { await writing.keeper.finish() }
    await waitUntil { slow.count == 1 }

    writing.type("two")
    let second = Task { await writing.keeper.finish() }
    for _ in 0..<20 { await Task.yield() }
    #expect(slow.count == 1)
    slow.end()
    await waitUntil { slow.count == 1 }
    slow.end()
    await first.value
    await second.value

    #expect(writing.engine.drafts[writing.keeper.id]?.text == "two")
    #expect(writing.engine.draftCalls.last == "save")
}

@MainActor
@Test func theStatusSaysWhyADraftWaits() async throws {
    let writing = try Writing()
    writing.engine.savesReachServer = false
    writing.type("Hello")
    await writing.keeper.finish()
    #expect(writing.keeper.status == .saving)

    writing.events.yield(.status(.offline(retryAt: .now)))
    await waitUntil { writing.keeper.status == .offline }
    #expect(writing.keeper.loss == .nothing)
    // Only drafts can't be saved, so it doesn't say that the Mac is offline.
    writing.events.yield(.status(.draftsWaiting(retryAt: .now)))
    await waitUntil { writing.keeper.status == .waiting }
    writing.events.yield(.status(.idle))
    await waitUntil { writing.keeper.status == .saving }

    let id = writing.keeper.id
    writing.engine.draftStates[id]?.place = .server
    writing.events.yield(.viewsChanged([writing.engine.inbox]))
    await waitUntil { writing.keeper.status == .saved }
    writing.engine.draftStates[id]?.inTrash = true
    writing.events.yield(.viewsChanged([writing.engine.inbox]))
    await waitUntil { writing.keeper.status == .inTrash }
}

@MainActor
@Test func aDraftTooLargeIsKeptHereAndSaysSo() async throws {
    let writing = try Writing()
    writing.engine.saveError = .DraftTooLarge
    writing.type("Hello")
    await writing.keeper.finish()
    #expect(writing.keeper.status == .tooLarge)
    // It is kept, and nobody could open it again.
    #expect(writing.keeper.loss == .wayBack)
    writing.engine.draftStates[writing.keeper.id]?.isListed = true
    writing.events.yield(.viewsChanged([writing.engine.inbox]))
    await waitUntil { writing.keeper.loss == .nothing }

    writing.engine.saveError = nil
    writing.type("Hi")
    await writing.keeper.finish()
    #expect(writing.keeper.status == .saved)
}

@MainActor
@Test func aDraftThatCouldntBeKeptIsTriedAgain() async throws {
    let writing = try Writing()
    writing.engine.writeError = .Bug(reason: "the disk is full")
    writing.type("Hello")
    await writing.keeper.finish()
    #expect(writing.keeper.status == .failed)
    #expect(writing.keeper.loss == .text)

    writing.engine.writeError = nil
    await waitUntil { writing.save.count == 1 }
    writing.save.end()

    await waitUntil { writing.keeper.status == .saved }
    #expect(writing.keeper.loss == .nothing)
}

/// Whoever signs in next may be someone else.
@MainActor
@Test func aDraftIsNeverGivenToTheNextSignIn() async throws {
    let writing = try Writing()
    writing.type("Hello")
    await waitUntil { writing.save.count == 1 }

    writing.events.yield(.signedOut(.deviceRevoked(lost: 1)))
    await waitUntil { writing.keeper.status == .ended }
    #expect(writing.keeper.loss == .text)
    await writing.keeper.finish()

    #expect(writing.engine.draftCalls.isEmpty)
    #expect(writing.keeper.status == .ended)
}

/// As after the server rejected its last save, or in a window opened on one that is too large.
@MainActor
@Test func aDraftKeptHereAloneSaysSoAndSavingTriesAgain() async throws {
    let writing = try Writing()
    writing.type("Hello")
    await writing.keeper.finish()
    let id = writing.keeper.id
    writing.engine.draftStates[id]?.place = .here
    writing.events.yield(.viewsChanged([writing.engine.inbox]))
    await waitUntil { writing.keeper.status == .here }
    #expect(writing.keeper.status.isWarning)

    await writing.keeper.finish()

    #expect(writing.keeper.status == .saved)
    #expect(writing.engine.draftCalls == ["write Hello", "save", "save"])
}

@MainActor
@Test func aDraftOpenedAgainThatIsTooLargeSaysSo() async throws {
    let (session, engine, events) = try aSignedInSession()
    defer { events.finish() }
    let (id, save) = (UUID(), ManualPause())
    let opened = DraftContent(to: "", cc: "", bcc: "", subject: "", text: "Hello")
    engine.draftStates[id] = DraftState(
        messageId: UUID(), place: .here, isListed: true, inTrash: false)
    engine.saveError = .DraftTooLarge
    let keeper = DraftKeeper(
        session: session, mailboxID: engine.mailbox.id, id: id, opened: opened,
        pauses: .init(keep: {}, save: { _ in try await save.wait() }))
    #expect(keeper.status == .edited)

    await waitUntil { save.count == 1 }
    save.end()

    await waitUntil { keeper.status == .tooLarge }
    #expect(engine.draftCalls == ["save"], "nothing typed, so nothing to keep")
}

@MainActor
@Test func aDraftInTrashWhoseSaveHasntGoneIsLostWithTheSignIn() async throws {
    let writing = try Writing()
    writing.engine.savesReachServer = false
    writing.type("Hello")
    await writing.keeper.finish()
    writing.engine.draftStates[writing.keeper.id]?.inTrash = true
    writing.events.yield(.viewsChanged([writing.engine.inbox]))
    await waitUntil { writing.keeper.status == .inTrash }

    writing.events.yield(.signedOut(.deviceRevoked(lost: 1)))
    await waitUntil { writing.keeper.status == .ended }
    #expect(writing.keeper.loss == .text)
}

@MainActor
@Test func aStoreThatCantSayLeavesTheDraftAsItWas() async throws {
    let writing = try Writing()
    writing.engine.savesReachServer = false
    writing.type("Hello")
    await writing.keeper.finish()
    #expect(writing.keeper.status == .saving)
    writing.engine.failDraftStates = true

    writing.events.yield(.status(.offline(retryAt: .now)))
    await waitUntil { writing.keeper.status == .offline }
    writing.events.yield(.signedOut(.deviceRevoked(lost: 1)))
    await waitUntil { writing.keeper.status == .ended }
    #expect(writing.keeper.loss == .text)
}

@MainActor
@Test func aSignInThatEndsWithTheDraftOnTheServerLosesNothing() async throws {
    let writing = try Writing()
    writing.type("Hello")
    await writing.keeper.finish()

    writing.events.yield(.signedOut(.deviceRevoked(lost: 0)))
    await waitUntil { writing.keeper.status == .ended }

    #expect(writing.keeper.loss == .nothing)
}

/// The text is on this Mac, but not yet on its way, and the store may go with the sign-in.
@MainActor
@Test func aSignInThatEndsDuringASaveLosesTheText() async throws {
    let writing = try Writing()
    let slow = ManualPause()
    writing.engine.onSave = { try? await slow.wait() }
    writing.type("Hello")
    let finishing = Task { await writing.keeper.finish() }
    await waitUntil { slow.count == 1 }

    writing.events.yield(.signedOut(.deviceRevoked(lost: 1)))
    await waitUntil { writing.keeper.status == .ended }

    #expect(writing.keeper.loss == .text)
    slow.end()
    await finishing.value
    #expect(writing.keeper.loss == .text)
}

/// The server had the text before. What was typed since was kept, and then the store couldn't say.
@MainActor
@Test func whatTheStoreSaidOfTheTextBeforeIsNotSaidOfThis() async throws {
    let writing = try Writing()
    writing.type("Hello")
    await writing.keeper.finish()
    #expect(writing.keeper.loss == .nothing)
    writing.engine.failDraftStates = true
    writing.engine.savesReachServer = false

    writing.type("Hello again")
    await writing.keeper.finish()
    #expect(writing.keeper.loss == .text)
    writing.engine.failDraftStates = false
    await writing.keeper.finish()
    #expect(writing.keeper.loss == .nothing)
}

@MainActor
@Test func aDraftReplacedElsewhereSaysSo() async throws {
    let writing = try Writing()
    writing.type("Hello")
    await writing.keeper.finish()
    writing.engine.draftStates[writing.keeper.id]?.place = .replaced
    writing.events.yield(.viewsChanged([writing.engine.inbox]))
    await waitUntil { writing.keeper.status == .replaced }
    #expect(writing.keeper.loss == .nothing)
    #expect(!writing.keeper.status.isWarning)
}

/// Undoing a change that couldn't be kept leaves nothing to warn of.
@MainActor
@Test func theWarningGoesOnceTheTextIsBackToWhatIsKept() async throws {
    let writing = try Writing()
    writing.type("Hello")
    await writing.keeper.finish()
    writing.engine.writeError = .Bug(reason: "the disk is full")
    writing.type("Hello!")
    await writing.keeper.finish()
    #expect(writing.keeper.status == .failed)

    writing.type("Hello")
    #expect(writing.keeper.status != .failed)
    await writing.keeper.finish()
    #expect(writing.keeper.status == .saved)
    // Nor is the next change warned of before it has been tried.
    writing.type("Hello again")
    #expect(writing.keeper.status == .edited)
}

/// The store closes a while before the session hears that the sign-in is over.
@MainActor
@Test func aStoreThatHasGoneWithTheSignInLosesTheText() async throws {
    let writing = try Writing()
    writing.engine.savesReachServer = false
    writing.type("Hello")
    await writing.keeper.finish()
    #expect(writing.keeper.loss == .nothing)

    writing.engine.isStoreClosed = true
    #expect(writing.keeper.loss == .text)
    await writing.keeper.finish()
    #expect(writing.keeper.status == .ended)
}

/// Two Mailboxes can each have a draft with one ID, and nothing done to the one is done to the
/// other.
@MainActor
@Test func aDraftIsWrittenSavedAndDeletedInItsOwnMailbox() async throws {
    let (session, engine, events) = try aSignedInSession()
    defer { events.finish() }
    let other = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "sales@example.com", version: 1)
    let (drafts, trash) = (aLabel("Drafts", .drafts), aLabel("Trash", .trash))
    engine.moreLabels = [drafts, trash]
    let (theirDrafts, theirTrash) = (aLabel("Drafts", .drafts), aLabel("Trash", .trash))
    engine.moreMailboxes = [(other, [theirDrafts, theirTrash])]
    let id = UUID()
    func write(_ text: String, in mailboxID: Uuid) async -> DraftKeeper {
        let keeper = DraftKeeper(
            session: session, mailboxID: mailboxID, id: id, opened: DraftKeeper.nothing)
        keeper.content = { DraftContent(to: "", cc: "", bcc: "", subject: "", text: text) }
        await keeper.finish()
        return keeper
    }
    let ours = await write("ours", in: engine.mailbox.id)
    let theirs = await write("theirs", in: other.id)
    #expect(ours.status == .saved && theirs.status == .saved)
    var (first, second) = (aMessage(labels: [drafts.id]), aMessage(labels: [theirDrafts.id]))
    first.id = try #require(try engine.draftState(mailboxId: engine.mailbox.id, id: id)).messageId
    second.id = try #require(try engine.draftState(mailboxId: other.id, id: id)).messageId
    engine.threadMessages[first.threadId] = [first]
    engine.moreThreads[[other.id, second.threadId]] = [second]
    let opened = try await engine.openDraft(mailboxId: other.id, messageId: second.id)
    #expect(opened.id == id && opened.content.text == "theirs")

    session.actions.trash(draft: id, mailboxID: other.id, undo: nil)
    await session.actions.finish()

    #expect(
        engine.moreThreads[[other.id, second.threadId]]?[0].labels
            == [theirDrafts.id, theirTrash.id])
    #expect(engine.threadMessages[first.threadId] == [first])
    try await engine.discardDraft(mailboxId: other.id, id: id)
    #expect(try engine.draftState(mailboxId: engine.mailbox.id, id: id)?.place == .server)
    #expect(try engine.draftOf(mailboxId: other.id, messageId: second.id) == nil)
}

/// The fake opens a draft as the store does: what was last typed here, wherever it had got to, and
/// what another Device wrote once that has replaced it.
@MainActor
@Test func aDraftOpensAsItWasLastTyped() async throws {
    let writing = try Writing()
    let (engine, id) = (writing.engine, writing.keeper.id)
    writing.engine.savesReachServer = false
    writing.type("Hello")
    await writing.keeper.finish()
    let (mailbox, message) = (engine.mailbox.id, try #require(engine.draftStates[id]).messageId)
    let theirs = DraftContent(to: "", cc: "", bcc: "", subject: "", text: "Bye")
    engine.openable[[mailbox, message]] = .success(OpenDraft(id: id, content: theirs))

    let again = try await engine.openDraft(mailboxId: mailbox, messageId: message)
    #expect(again.id == id && again.content.text == "Hello")
    #expect(engine.draftStates[id]?.place == .waiting)

    engine.draftStates[id]?.place = .replaced
    let other = try await engine.openDraft(mailboxId: mailbox, messageId: message)
    #expect(other.id != id && other.content == theirs)
    #expect(try engine.draftOf(mailboxId: mailbox, messageId: message) == other.id)

    // The server kept a save of it as another Message, so this one is no longer it.
    engine.draftStates[other.id]?.messageId = UUID()
    #expect(try engine.draftOf(mailboxId: mailbox, messageId: message) == nil)
}

/// What was typed since another Device replaced the draft sets it apart, and is what is deleted.
@MainActor
@Test func deletingADraftSavesWhatWasTypedFirst() async throws {
    let writing = try Writing()
    let (engine, id) = (writing.engine, writing.keeper.id)
    let trash = aLabel("Trash", .trash)
    engine.moreLabels = [trash]
    writing.type("Hello")
    await writing.keeper.finish()
    var message = aMessage()
    message.id = try #require(engine.draftStates[id]).messageId
    engine.threadMessages[message.threadId] = [message]
    let mailbox = engine.mailbox.id
    engine.draftStates[id]?.place = .replaced
    #expect(try await engine.trashDraft(mailboxId: mailbox, id: id).changes.isEmpty)

    let more = DraftContent(to: "", cc: "", bcc: "", subject: "", text: "Hello again")
    try await engine.writeDraft(mailboxId: mailbox, id: id, content: more)
    engine.saveError = .DraftTooLarge
    #expect(try await engine.trashDraft(mailboxId: mailbox, id: id).changes.isEmpty)
    engine.saveError = nil
    #expect(try await engine.trashDraft(mailboxId: mailbox, id: id).changes.count == 1)
    #expect(engine.draftStates[id]?.place == .server)
}

/// Whether its text is here or has yet to be downloaded.
@MainActor
@Test func aDraftInTrashIsNotOpened() async throws {
    let (session, engine, events) = try aSignedInSession()
    defer { events.finish() }
    _ = session
    let (drafts, trash) = (aLabel("Drafts", .drafts), aLabel("Trash", .trash))
    engine.moreLabels = [drafts, trash]
    let message = aMessage(labels: [drafts.id, trash.id])
    engine.threadMessages[message.threadId] = [message]
    let (mailbox, id) = (engine.mailbox.id, UUID())
    let content = DraftContent(to: "", cc: "", bcc: "", subject: "", text: "Hello")
    engine.openable[[mailbox, message.id]] = .success(OpenDraft(id: id, content: content))
    await #expect(throws: EngineError.NotFound) {
        try await engine.openDraft(mailboxId: mailbox, messageId: message.id)
    }

    engine.threadMessages[message.threadId]?[0].labels = [drafts.id]
    #expect(try await engine.openDraft(mailboxId: mailbox, messageId: message.id).id == id)
    engine.threadMessages[message.threadId]?[0].labels = [drafts.id, trash.id]
    await #expect(throws: EngineError.NotFound) {
        try await engine.openDraft(mailboxId: mailbox, messageId: message.id)
    }
}

/// Another Device has deleted it for good, and nobody has gone on writing it here. The engine keeps
/// what it said while its window may be open.
@MainActor
@Test func aSignOutThatFailsDoesntWriteADraftThatHasGoneAgain() async throws {
    let writing = try Writing()
    let (engine, keeper) = (writing.engine, writing.keeper)
    writing.type("Hello")
    await keeper.finish()
    engine.draftStates[keeper.id]?.place = .replaced
    engine.draftStates[keeper.id]?.isListed = false
    engine.signOutError = .Offline
    let calls = engine.draftCalls

    await #expect(throws: EngineError.Offline) { try await writing.session.signOut(warnedOf: nil) }
    writing.events.yield(.viewsChanged([engine.inbox]))
    await waitUntil { keeper.status == .replaced }
    await keeper.finishToLeave()

    #expect(writing.save.count == 0)
    #expect(engine.draftCalls == calls)
    #expect(keeper.loss == .nothing)
}

/// Another Device has replaced it. Only text that can be saved apart from the other's can be
/// deleted.
@MainActor
@Test func deletingAReplacedDraftIsOfferedOnlyIfItWouldDoSomething() async throws {
    let writing = try Writing()
    let (engine, keeper) = (writing.engine, writing.keeper)
    func hear(_ place: DraftPlace) async {
        engine.draftStates[keeper.id]?.place = place
        engine.draftStates[keeper.id]?.isReplaced = true
        writing.events.yield(.viewsChanged([engine.inbox]))
        let status = place == .here ? DraftStatus.here : .replaced
        await waitUntil { keeper.isReplaced && keeper.status == status }
    }
    writing.type("Hello")
    #expect(keeper.canBeDeleted)
    await keeper.finish()
    #expect(keeper.canBeDeleted)
    // Nothing typed since, wherever the text is said to be.
    for place in [DraftPlace.server, .replaced] {
        await hear(place)
        #expect(!keeper.canBeDeleted, "\(place)")
    }

    // Typed into, and then the server rejected the save.
    writing.type("Hello again")
    #expect(keeper.canBeDeleted)
    await keeper.finish()
    await hear(.here)
    #expect(keeper.canBeDeleted)
    await keeper.finishToLeave()
    #expect(keeper.canGoToTrash)

    // The text is too large, or its Mailbox has gone, so no save sets it apart.
    await hear(.replaced)
    for error in [EngineError.DraftTooLarge, .NotFound] {
        engine.saveError = error
        writing.type("Hello, \(error)")
        #expect(keeper.canBeDeleted)
        await keeper.finish()
        #expect(!keeper.canBeDeleted && !keeper.canGoToTrash, "\(error)")
    }
}

// MARK: - Sending

@MainActor
@Test func sendingKeepsWhatWasTypedAndThenKeepsNothingMore() async throws {
    let writing = try Writing()
    // The server has it before the app has heard that it was sent.
    writing.engine.sendsSettleAtOnce = true
    writing.type("Hello")

    #expect(await writing.keeper.send() == .sent)

    #expect(writing.engine.sent.map(\.text) == ["Hello"])
    #expect(writing.keeper.loss == .nothing)
    let calls = writing.engine.draftCalls
    // Whatever comes after, as the window goes: nothing makes a second draft of it.
    writing.events.yield(.viewsChanged([writing.engine.inbox]))
    writing.type("Hello again")
    await writing.keeper.finish()
    await writing.keeper.finishToLeave()
    writing.keep.end()
    writing.save.end()
    for _ in 0..<50 { await Task.yield() }
    #expect(writing.engine.draftCalls == calls)
    #expect(writing.keeper.loss == .nothing)
    #expect(await writing.keeper.send() == .failed, "nor is it sent twice")
    #expect(writing.engine.sent.count == 1)
}

/// VoiceOver says this as the window goes, so it mustn't promise what can't be.
@MainActor
@Test func whatIsSaidOfASentMessageGoesByWhatSyncIsDoing() async throws {
    let writing = try Writing()
    let said: [(SyncStatus, String)] = [
        (.syncing, "Sending message"),
        (.offline(retryAt: .now), "It will be sent once you’re back online"),
        (.failing(reason: "a 500"), "It’s waiting to be sent"),
        (.draftsWaiting(retryAt: .now), "It’s waiting to be sent"),
        (.upgradeRequired, "It will be sent once you update Posthouse"),
        (.idle, "Sending message"),
        (.connecting, "Sending message"),
    ]
    for (status, text) in said {
        writing.events.yield(.status(status))
        await waitUntil { writing.session.status == status }
        #expect(writing.keeper.sentText == text)
    }
}

@MainActor
@Test func aRefusedSendGoesOnAsADraft() async throws {
    let writing = try Writing()
    writing.type("Hello")
    writing.engine.sendError = .SendRefused(refusal: .tooLarge)
    #expect(await writing.keeper.send() == .refused(.tooLarge))

    writing.type("Hello again")
    await writing.keeper.finish()
    #expect(writing.engine.drafts[writing.keeper.id]?.text == "Hello again")
    writing.engine.sendError = nil
    #expect(await writing.keeper.send() == .sent)
    #expect(writing.engine.sent.map(\.text) == ["Hello again"])
}

/// What can't be kept isn't sent: what goes would be older than what the person sees.
@MainActor
@Test func whatCantBeKeptIsntSent() async throws {
    let writing = try Writing()
    writing.type("Hello")
    writing.engine.writeError = .Bug(reason: "the disk is full")
    #expect(await writing.keeper.send() == .failed)
    #expect(writing.engine.sent.isEmpty)
    #expect(writing.keeper.loss == .text)

    writing.engine.writeError = nil
    writing.keeper.isComposing = { true }
    #expect(await writing.keeper.send() == .failed, "part of a word")
    writing.keeper.isComposing = { false }
    writing.engine.isStoreClosed = true
    #expect(await writing.keeper.send() == .failed, "signed out")
    #expect(writing.engine.sent.isEmpty)
}

// MARK: - Replies

/// A reply just begun, whose window shows `content`.
@MainActor
private final class Replying {
    let engine: FakeEngine
    let session: Session
    let keeper: DraftKeeper
    let begun: DraftContent
    var content: DraftContent

    init() async throws {
        (session, engine, _) = try aSignedInSession()
        let message = UUID()
        engine.replies[message] = .success(aReply())
        let draft = try await engine.beginReply(
            mailboxId: engine.mailbox.id, id: UUID(), messageId: message, to: .sender, utcOffset: 0)
        (begun, content) = (draft.content, draft.content)
        keeper = DraftKeeper(
            session: session, mailboxID: engine.mailbox.id, id: draft.id, opened: draft.content,
            isJustBegun: true)
        keeper.content = { [weak self] in self?.content ?? DraftKeeper.nothing }
    }

    func change(_ change: (inout DraftContent) -> Void) {
        change(&content)
        keeper.changed()
    }
}

@MainActor
@Test func aReplyThatNobodyHasTouchedLeavesNothing() async throws {
    let reply = try await Replying()
    #expect(reply.keeper.status == .new && reply.keeper.loss == .nothing)

    await reply.keeper.finishToLeave()

    #expect(reply.engine.draftCalls.isEmpty)
    #expect(reply.keeper.loss == .nothing)
}

/// Who it is to, its subject and its text each count alone.
@MainActor
@Test(arguments: [\DraftContent.to, \.cc, \.bcc, \.subject, \.text])
func anyChangeToAReplyIsKept(part: WritableKeyPath<DraftContent, String> & Sendable) async throws {
    let reply = try await Replying()
    reply.change { $0[keyPath: part] += "x@example.org" }
    #expect(reply.keeper.loss == .text)

    await reply.keeper.finishToLeave()

    #expect(reply.engine.drafts[reply.keeper.id] == reply.content)
    #expect(reply.engine.draftCalls.last == "save")
    #expect(reply.keeper.loss == .nothing)
}

/// Taking out everybody it was to is a change, though it then holds nothing at all.
@MainActor
@Test func aReplyToNobodyIsKept() async throws {
    let reply = try await Replying()
    reply.change { $0 = DraftKeeper.nothing }
    await reply.keeper.finishToLeave()
    #expect(reply.engine.drafts[reply.keeper.id] == DraftKeeper.nothing)
    #expect(reply.engine.draftCalls.last == "save")
}

@MainActor
@Test func aReplyPutBackAsItWasBegunGoes() async throws {
    let reply = try await Replying()
    reply.change { $0.text = "Yes" }
    await reply.keeper.finish()
    #expect(reply.keeper.status == .saved)

    reply.change { $0 = reply.begun }
    await reply.keeper.finishToLeave()

    #expect(reply.engine.draftCalls.last == "delete emptied")
    #expect(reply.engine.draftStates.isEmpty)
    #expect(reply.keeper.loss == .nothing)
}

@MainActor
@Test func aReplyWithOnlyAFileAddedIsKeptWithWhoItIsTo() async throws {
    let reply = try await Replying()
    try await reply.keeper.attach(
        .bytes(bytes: Data([1])), name: "a.txt", contentType: "text/plain")
    await reply.keeper.finishToLeave()
    #expect(reply.engine.draftCalls == ["attach a.txt", "save"])
    #expect(reply.engine.drafts[reply.keeper.id] == reply.begun)
}

@MainActor
@Test func aReplyCanBeSentWithNothingTyped() async throws {
    let reply = try await Replying()
    #expect(await reply.keeper.send() == .sent)
    #expect(reply.engine.sent == [reply.begun])
}

// MARK: - Forwards

/// The files that it began with are no change, until one goes. Put back, they are none again.
@MainActor
@Test func theFilesThatAForwardBeganWithAreNoChange() async throws {
    let (session, engine, _) = try aSignedInSession()
    let message = UUID()
    engine.forwards[message] = .success(aForward())
    func begin() async throws -> DraftKeeper {
        let draft = try await engine.beginForward(
            mailboxId: engine.mailbox.id, id: UUID(), messageId: message, utcOffset: 0)
        return DraftKeeper(
            session: session, mailboxID: engine.mailbox.id, id: draft.id, opened: draft.content,
            files: draft.files, isJustBegun: true)
    }
    let untouched = try await begin()
    #expect(untouched.status == .new && untouched.loss == .nothing)
    await untouched.finishToLeave()
    #expect(engine.draftCalls.isEmpty)

    let changed = try await begin()
    let file = changed.files[0]
    await changed.remove(file)?.value
    await changed.finishToLeave()
    #expect(engine.draftCalls == ["remove Plans.pdf", "save"])

    let putBack = try await begin()
    let first = putBack.files[0]
    await putBack.remove(first)?.value
    await putBack.restore(first, at: 0)?.value
    await putBack.finishToLeave()
    #expect(engine.draftCalls.last == "delete emptied")
    #expect(engine.draftStates[putBack.id] == nil)
}

/// A forward that has only begun, whose changes to its files wait to be made.
@MainActor
private final class Forwarding {
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let session: Session
    let changing = ManualPause()
    let keeper: DraftKeeper

    init() async throws {
        (session, engine, events) = try aSignedInSession()
        let message = UUID()
        engine.forwards[message] = .success(aForward())
        let draft = try await engine.beginForward(
            mailboxId: engine.mailbox.id, id: UUID(), messageId: message, utcOffset: 0)
        keeper = DraftKeeper(
            session: session, mailboxID: engine.mailbox.id, id: draft.id, opened: draft.content,
            files: draft.files, isJustBegun: true)
        engine.onFileChange = { [changing] in try? await changing.wait() }
    }

    var names: [String] { keeper.files.map(\.name) }

    /// Asks the engine afresh where the draft is, as each sync does.
    func refresh() { _ = keeper.canGoToTrash }
}

@MainActor
@Test func aRefreshBringsBackNoFileOnItsWayOut() async throws {
    let forward = try await Forwarding()
    let removing = forward.keeper.remove(forward.keeper.files[0])
    await waitUntil { forward.changing.count == 1 }
    forward.refresh()
    #expect(forward.names == ["Notes.txt"])
    forward.changing.end()
    await removing?.value
    #expect(forward.names == ["Notes.txt"])
    #expect(forward.engine.files[forward.keeper.id]?.map(\.name) == ["Notes.txt"])
}

@MainActor
@Test func aRefreshBringsBackNoFileThatUndoIsToPutBackOrTakeOutAgain() async throws {
    let forward = try await Forwarding()
    let first = forward.keeper.files[0]
    let removing = forward.keeper.remove(first)
    await waitUntil { forward.changing.count == 1 }
    // Undone before it is made, and then done again.
    let restoring = forward.keeper.restore(first, at: 0)
    forward.refresh()
    #expect(forward.names == ["Plans.pdf", "Notes.txt"])
    let again = forward.keeper.remove(first)
    forward.refresh()
    #expect(forward.names == ["Notes.txt"])
    forward.changing.end()
    await removing?.value
    await waitUntil { forward.changing.count == 1 }
    forward.refresh()
    #expect(forward.names == ["Notes.txt"])
    forward.changing.end()
    await restoring?.value
    await waitUntil { forward.changing.count == 1 }
    forward.changing.end()
    await again?.value
    #expect(forward.names == ["Notes.txt"])
    #expect(forward.engine.files[forward.keeper.id]?.map(\.name) == ["Notes.txt"])
}

/// A change that fails undoes itself alone.
@MainActor
@Test func aFileAddedAsAnotherCantBeTakenOutStays() async throws {
    let forward = try await Forwarding()
    forward.engine.changeErrors["Plans.pdf"] = .Bug(reason: "busy")
    let removing = forward.keeper.remove(forward.keeper.files[0])
    await waitUntil { forward.changing.count == 1 }
    try await forward.keeper.attach(
        .bytes(bytes: Data("more".utf8)), name: "more.txt", contentType: "text/plain")
    forward.refresh()
    #expect(forward.names == ["Notes.txt", "more.txt"])
    forward.changing.end()
    await removing?.value
    #expect(forward.names == ["Plans.pdf", "Notes.txt", "more.txt"])
    let held = forward.engine.files[forward.keeper.id]?.map(\.name)
    #expect(held == forward.names)
}
