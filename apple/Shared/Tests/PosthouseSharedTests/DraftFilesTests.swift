import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

// The files of a draft, as its window's keeper has them.

@MainActor
private final class Writing {
    let session: Session
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let save = ManualPause()
    let keeper: DraftKeeper
    var text = ""
    /// How many bytes each pause before a save was told of.
    let told: Told

    init() throws {
        (session, engine, events) = try aSignedInSession()
        let told = Told()
        keeper = DraftKeeper(
            session: session, mailboxID: engine.mailbox.id, id: UUID(), opened: DraftKeeper.nothing,
            pauses: .init(
                keep: {},
                save: { [save] size in
                    await told.add(size)
                    try await save.wait()
                }))
        self.told = told
        keeper.content = { [weak self] in
            DraftContent(to: "", cc: "", bcc: "", subject: "", text: self?.text ?? "")
        }
    }

    @discardableResult
    func attach(_ name: String, _ size: Int = 10) async throws -> AttachedFile {
        try await keeper.attach(
            .bytes(bytes: Data(count: size)), name: name, contentType: "text/plain")
    }

    func type(_ text: String) {
        self.text = text
        keeper.changed()
    }
}

private actor Told {
    private(set) var sizes: [UInt64] = []
    func add(_ size: UInt64) { sizes.append(size) }
}

@MainActor
@Test func aDraftWithOnlyAFileIsSavedAndIsntEmpty() async throws {
    let writing = try Writing()
    try await writing.attach("a.txt")
    #expect(writing.keeper.status == .edited)
    #expect(writing.keeper.files.map(\.name) == ["a.txt"])

    await writing.keeper.finishToLeave()

    #expect(writing.engine.draftCalls == ["attach a.txt", "save"])
    #expect(writing.keeper.status == .saved)
    #expect(writing.keeper.loss == .nothing)
}

@MainActor
@Test func aFileTakenOutCanBePutBackWhereItWas() async throws {
    let writing = try Writing()
    let first = try await writing.attach("a.txt")
    try await writing.attach("b.txt")
    await writing.keeper.finish()

    let removing = writing.keeper.remove(first)
    #expect(writing.keeper.files.map(\.name) == ["b.txt"], "at once")
    #expect(writing.keeper.status == .edited)
    await removing?.value
    #expect(writing.engine.files[writing.keeper.id]?.map(\.name) == ["b.txt"])
    await writing.keeper.restore(first, at: 0)?.value

    #expect(writing.keeper.files.map(\.name) == ["a.txt", "b.txt"])
    #expect(writing.engine.files[writing.keeper.id]?.map(\.name) == ["a.txt", "b.txt"])
    await writing.keeper.finish()
    #expect(writing.keeper.status == .saved)
}

/// One that couldn't be put back, as when the store has let go of it, doesn't show as if it were.
@MainActor
@Test func aFileThatCantBePutBackIsntShown() async throws {
    let writing = try Writing()
    let file = try await writing.attach("a.txt")
    await writing.keeper.remove(file)?.value
    await writing.keeper.forgetRemovedFiles()

    await writing.keeper.restore(file, at: 0)?.value

    #expect(writing.keeper.files.isEmpty)
}

/// Copying in a large file takes a while. What is typed meanwhile is kept, and the window neither
/// closes nor sends without the file.
@MainActor
@Test func typingGoesOnWhileAFileIsCopiedAndLeavingWaitsForIt() async throws {
    let writing = try Writing()
    let copying = ManualPause()
    writing.engine.onAttach = { try? await copying.wait() }
    writing.keeper.add { _ = try? await writing.attach("large.mov") }
    await waitUntil { copying.count == 1 }

    writing.type("Hello")
    await waitUntil { writing.engine.draftCalls == ["write Hello"] }
    let sending = Task { await writing.keeper.send() }
    try await Task.sleep(for: .milliseconds(50))
    #expect(writing.engine.sent.isEmpty)
    copying.end()

    #expect(await sending.value == .sent)
    #expect(writing.engine.sentFiles == [["large.mov"]])
}

@MainActor
@Test func aRefusedFileChangesNothing() async throws {
    let writing = try Writing()
    writing.engine.room = 5
    await #expect(throws: EngineError.FileRefused(refusal: .tooLarge(room: 5))) {
        try await writing.attach("a.txt")
    }
    #expect(writing.keeper.files.isEmpty)
    #expect(writing.keeper.status == .new)
}

/// Text can fill what the files left. That is said as it is kept, not only as it is saved.
@MainActor
@Test func aDraftThatGrowsTooLargeSaysSoAtOnce() async throws {
    let writing = try Writing()
    try await writing.attach("a.txt")
    writing.engine.isTooLarge = true
    writing.type("A great deal")

    await waitUntil { writing.keeper.status == .tooLarge }

    #expect(!writing.engine.draftCalls.contains("save"))
    writing.engine.isTooLarge = false
    writing.type("Less")
    await waitUntil { writing.keeper.status == .edited }
}

@MainActor
@Test func aLargerDraftWaitsLongerToBeSaved() async throws {
    #expect(DraftKeeper.Pauses.beforeSaving(2000) == .seconds(4))
    #expect(DraftKeeper.Pauses.beforeSaving(1_000_000) == .seconds(8))
    #expect(DraftKeeper.Pauses.beforeSaving(26_214_400) == .seconds(108))

    let writing = try Writing()
    writing.engine.length = 5_000_000
    try await writing.attach("a.txt")
    writing.type("Hello")
    await waitUntil { writing.save.count == 1 }
    #expect(await writing.told.sizes.last == 5_000_000)
}

@MainActor
@Test func itSaysHowFarItsOwnUploadHasGot() async throws {
    let writing = try Writing()
    try await writing.attach("a.txt")
    await writing.keeper.finish()
    let message = try #require(writing.engine.draftStates[writing.keeper.id]).messageId
    let own = DraftUpload(
        mailboxId: writing.engine.mailbox.id, messageId: message, held: 1, total: 4)
    let other = DraftUpload(
        mailboxId: writing.engine.mailbox.id, messageId: UUID(), held: 2, total: 4)
    writing.engine.uploading = [other, own]
    writing.events.yield(.uploadsChanged)
    await waitUntil { writing.keeper.upload == own }

    writing.engine.uploading = [other]
    writing.events.yield(.uploadsChanged)
    await waitUntil { writing.keeper.upload == nil }
}

/// Emptied of its text and of its files, it goes as if it had never been begun.
@MainActor
@Test func aNewDraftWhoseFileIsTakenOutAgainGoesAsItsWindowCloses() async throws {
    let writing = try Writing()
    let file = try await writing.attach("a.txt")
    await writing.keeper.finish()
    await writing.keeper.remove(file)?.value

    await writing.keeper.finishToLeave()

    #expect(writing.engine.draftCalls.last == "delete emptied")
}
