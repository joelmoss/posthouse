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
    /// What has been typed, or nil part-way through a word.
    var text: String? = ""

    init() throws {
        (session, engine, events) = try aSignedInSession()
        keeper = DraftKeeper(
            session: session, mailboxID: engine.mailbox.id, id: UUID(),
            pauses: .init(
                keep: { [keep] in try await keep.wait() },
                save: { [save] in try await save.wait() }))
        keeper.content = { [weak self] in
            self?.text.map { DraftContent(to: "", cc: "", bcc: "", subject: "", text: $0) }
        }
    }

    func type(_ text: String?) {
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

@MainActor
@Test func aWordPartWayThroughAnInputMethodIsNotKeptUntilItIsDone() async throws {
    let writing = try Writing()
    writing.type(nil)
    await waitUntil { writing.keep.count == 1 }
    writing.keep.end()
    // It waits again of its own accord.
    await waitUntil { writing.keep.count == 1 }
    #expect(writing.engine.draftCalls.isEmpty)

    writing.text = "日本"
    writing.keep.end()

    await waitUntil { writing.engine.draftCalls == ["write 日本"] }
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
    #expect(!writing.keeper.mayLoseText)
    writing.events.yield(.status(.idle))
    await waitUntil { writing.keeper.status == .saving }

    let id = writing.keeper.id
    writing.engine.draftStates[id]?.onServer = true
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
    #expect(!writing.keeper.mayLoseText)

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
    #expect(writing.keeper.mayLoseText)

    writing.engine.writeError = nil
    await waitUntil { writing.save.count == 1 }
    writing.save.end()

    await waitUntil { writing.keeper.status == .saved }
    #expect(!writing.keeper.mayLoseText)
}

/// Whoever signs in next may be someone else.
@MainActor
@Test func aDraftIsNeverGivenToTheNextSignIn() async throws {
    let writing = try Writing()
    writing.type("Hello")
    await waitUntil { writing.save.count == 1 }

    writing.events.yield(.signedOut(.deviceRevoked(lost: 1)))
    await waitUntil { writing.keeper.status == .ended }
    #expect(writing.keeper.mayLoseText)
    await writing.keeper.finish()

    #expect(writing.engine.draftCalls.isEmpty)
    #expect(writing.keeper.status == .ended)
}
