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
                save: { [save] in try await save.wait() }))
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
        pauses: .init(keep: {}, save: { try await save.wait() }))
    #expect(keeper.status == .edited)

    await waitUntil { save.count == 1 }
    save.end()

    await waitUntil { keeper.status == .tooLarge }
    #expect(engine.draftCalls == ["save"], "nothing typed, so nothing to keep")
}

@MainActor
@Test func aDraftInTrashWhoseSaveHasntGoneIsNotSaved() async throws {
    let writing = try Writing()
    writing.engine.savesReachServer = false
    writing.type("Hello")
    await writing.keeper.finish()
    writing.engine.draftStates[writing.keeper.id]?.inTrash = true
    writing.events.yield(.viewsChanged([writing.engine.inbox]))
    writing.events.yield(.status(.offline(retryAt: .now)))
    await waitUntil { writing.keeper.status == .offline }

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
