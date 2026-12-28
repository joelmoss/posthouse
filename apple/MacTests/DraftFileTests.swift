import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing
import UniformTypeIdentifiers

// Files attached to a draft, as its window has them. None is ever shown.

/// A draft's window, what it opened and what VoiceOver was told.
@MainActor
private final class Bench {
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let session: Session
    let keeper: DraftKeeper
    let controller: ComposerWindowController
    let folder: URL
    let uploading = ManualPause()
    var opened: [URL] = []
    var said: [String] = []

    var composer: ComposerViewController { controller.composer }
    var table: AttachmentsTable { composer.attachments.table }
    var names: [String] { composer.attachments.files.map(\.name) }
    /// What the line at the foot says.
    var line: String { composer.statusLine.stringValue }

    init() throws {
        _ = NSApplication.shared
        (session, engine, events) = try aSignedInSession()
        folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        keeper = DraftKeeper(
            session: session, mailboxID: engine.mailbox.id, id: UUID(),
            opened: DraftKeeper.nothing,
            pauses: .init(keep: {}, save: { _ in try await Task.sleep(for: .seconds(600)) }))
        controller = ComposerWindowController(
            keeper: keeper, content: DraftKeeper.nothing, address: "joel@example.com")
        controller.uploadPause = { [uploading] in try await uploading.wait() }
        controller.openCopy = { [weak self] in
            self?.opened.append($0)
            return true
        }
        controller.announce = { [weak self] in self?.said.append($0) }
        composer.announce = { [weak self] in self?.said.append($0) }
    }

    deinit { try? FileManager.default.removeItem(at: folder) }

    func write(_ name: String, _ holds: String = "holds") throws -> URL {
        let url = folder.appending(path: name)
        try Data(holds.utf8).write(to: url)
        return url
    }

    func press(_ key: String) throws {
        let event = try #require(
            NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
                windowNumber: controller.window?.windowNumber ?? 0, context: nil, characters: key,
                charactersIgnoringModifiers: key, isARepeat: false, keyCode: 0))
        table.keyDown(with: event)
    }
}

/// A pasteboard of the test's own.
@MainActor
private func aPasteboard(_ objects: [any NSPasteboardWriting]) -> NSPasteboard {
    let pasteboard = NSPasteboard.withUniqueName()
    pasteboard.clearContents()
    pasteboard.writeObjects(objects)
    return pasteboard
}

private func aPicture() -> NSImage {
    NSImage(size: NSSize(width: 4, height: 4), flipped: false) { rect in
        NSColor.red.setFill()
        rect.fill()
        return true
    }
}

@MainActor
@Test func chosenFilesAreAttachedInOrder() async throws {
    let bench = try Bench()
    let files = [try bench.write("b.txt"), try bench.write("a.pdf")]
    bench.controller.chooseFiles = { _ in files }

    bench.controller.attachFiles(nil)

    try await until { bench.names == ["b.txt", "a.pdf"] }
    #expect(!bench.composer.attachments.isHidden)
    #expect(bench.keeper.files.map(\.contentType) == ["text/plain", "application/pdf"])
    try await until { bench.said == ["2 files added"] }
}

/// What a browser copies with a picture is its text too, and a spreadsheet gives a picture of the
/// cells. Text is what the person means then.
@MainActor
@Test func aPastedPictureIsAttachedButNotOneThatComesWithText() throws {
    let picture = try #require(Attachable(aPasteboard([aPicture()])))
    let png = try #require(picture.picture)
    #expect(NSBitmapImageRep(data: png)?.pixelsWide != nil)
    #expect(png.prefix(4) == Data([0x89, 0x50, 0x4E, 0x47]))

    let both = NSPasteboardItem()
    both.setString("Hello", forType: .string)
    both.setData(png, forType: .png)
    #expect(Attachable(aPasteboard([both])) == nil)
    #expect(Attachable(aPasteboard(["Hello" as NSString])) == nil)
    let link = try #require(URL(string: "https://example.org")) as NSURL
    #expect(Attachable(aPasteboard([link])) == nil)

    // One copied from a web page, with no words of its own.
    for (kind, holds) in [
        (NSPasteboard.PasteboardType.html, "<img src=\"https://example.org/a.png\">"),
        (.URL, "https://example.org/a.png"), (.string, "\u{FFFC}\n"),
    ] {
        let item = NSPasteboardItem()
        item.setString(holds, forType: kind)
        item.setData(png, forType: .png)
        #expect(Attachable(aPasteboard([item]))?.picture == png)
    }

    // A file comes with its name as text, and is still a file.
    let file = URL(filePath: "/tmp/a.txt") as NSURL
    let files = try #require(Attachable(aPasteboard([file])))
    #expect(files.urls == [file as URL])
    #expect(files.picture == nil)
}

@MainActor
@Test func pastedPicturesAreNamedApart() async throws {
    let bench = try Bench()
    let picture = try #require(Attachable(aPasteboard([aPicture()])))
    for _ in 0..<2 { bench.controller.attach(picture) }
    // The very same picture, under a name of its own, is another.
    try await until { bench.names == ["Pasted Image.png", "Pasted Image 2.png"] }
    #expect(bench.keeper.files[0].contentType == "image/png")
}

@MainActor
@Test func pasteInAnyFieldAttachesAFile() async throws {
    let bench = try Bench()
    let url = try bench.write("a.txt")
    NSPasteboard.general.clearContents()
    NSPasteboard.general.writeObjects([url as NSURL])
    defer { NSPasteboard.general.clearContents() }

    for view in [bench.composer.to.textView, bench.composer.textView] {
        #expect(view.readablePasteboardTypes.contains(.fileURL))
    }
    bench.composer.to.textView.paste(nil)

    try await until { bench.names == ["a.txt"] }
    #expect(bench.composer.to.textView.string.isEmpty, "and not its name")
}

@MainActor
@Test func whatCantBeAttachedIsSaidInPlainWords() async throws {
    let bench = try Bench()
    let files = FileManager.default
    let photos = bench.folder.appending(path: "Photos")
    try files.createDirectory(at: photos, withIntermediateDirectories: true)
    let notes = bench.folder.appending(path: "Notes.rtfd")
    try files.createDirectory(at: notes, withIntermediateDirectories: true)
    let original = try bench.write("original.txt")
    let alias = bench.folder.appending(path: "alias")
    let bookmark = try original.bookmarkData(options: .suitableForBookmarkFile)
    try URL.writeBookmarkData(bookmark, to: alias)
    let missing = bench.folder.appending(path: "gone.txt")

    await bench.controller.attach([alias]).value
    #expect(bench.names == ["original.txt"], "what it is of goes, under its own name")

    // As the sandbox has it, for one in a folder that the person didn't choose.
    try files.setAttributes(
        [.posixPermissions: 0], ofItemAtPath: original.path(percentEncoded: false))
    await bench.controller.attach([alias]).value
    #expect(bench.line == "“alias” wasn’t added. It’s an alias. Add the original instead.")

    try files.removeItem(at: original)
    for (url, line) in [
        (photos, "“Photos” wasn’t added. To send a folder, compress it in Finder and add that."),
        (notes, "“Notes.rtfd” wasn’t added. Compress it in Finder first, and add that."),
        (alias, "“alias” wasn’t added. It’s an alias, and its original can’t be found."),
        (missing, "“gone.txt” wasn’t added. Posthouse can’t open it."),
    ] {
        await bench.controller.attach([url]).value
        #expect(bench.line == line)
        #expect(bench.said.last == line)
    }
    #expect(bench.names == ["original.txt"])
}

@MainActor
@Test func theSameFileTwiceIsSaidAndAnEmptyOneIsAdded() async throws {
    let bench = try Bench()
    let url = try bench.write("a.txt")
    await bench.controller.attach([url, url]).value
    #expect(bench.names == ["a.txt"])
    #expect(bench.line == "“a.txt” is attached already.")

    // It has changed since, so it is another.
    _ = try bench.write("a.txt", "holds more")
    await bench.controller.attach([url, try bench.write("empty", "")]).value
    #expect(bench.names == ["a.txt", "a.txt", "empty"])
    #expect(NotAttached.size(bench.keeper.files[2].size) == "Empty")
}

/// Those that fit are added, and those that don't are named, with what there is still room for.
@MainActor
@Test func filesThatDontFitAreNamedWithTheRoomLeft() async throws {
    let bench = try Bench()
    bench.engine.room = 3_249_000
    let refusal = EngineError.FileRefused(refusal: .tooLarge(room: 5_000_000))
    bench.engine.attachErrors = ["b.mov": refusal, "c.mov": refusal, "d.mov": refusal]
    let urls = try ["a.txt", "b.mov", "c.mov", "d.mov"].map { try bench.write($0) }

    await bench.controller.attach(urls).value

    #expect(bench.names == ["a.txt"])
    #expect(
        bench.line == "“b.mov”, “c.mov”, and 1 other weren’t added. A message can be up to 25 MB, "
            + "and this one has room for 3.2 MB more.")
    // It goes once something is typed.
    typeIn("Hello", into: bench.composer.textView)
    #expect(!bench.line.contains("b.mov"))
}

@MainActor
@Test func deleteTakesAFileOutAndUndoPutsItBack() async throws {
    let bench = try Bench()
    await bench.controller.attach([try bench.write("a.txt"), try bench.write("b.txt")]).value
    let undo = bench.composer.textView.undo
    undo.removeAllActions()
    let window = try #require(bench.controller.window)
    window.makeFirstResponder(bench.table)
    #expect(bench.table.selectedRowIndexes == [0], "so that a key has something to be for")

    try bench.press("\u{7f}")

    #expect(bench.names == ["b.txt"])
    #expect(bench.table.selectedRowIndexes == [0], "the next one")
    #expect(bench.said.last == "a.txt removed")
    #expect(bench.table.undoManager === undo)
    #expect(undo.undoActionName == "Remove Attachment")
    undo.undo()
    #expect(bench.names == ["a.txt", "b.txt"])
    #expect(bench.said.last == "a.txt added")
    undo.redo()
    #expect(bench.names == ["b.txt"])

    try bench.press("\u{7f}")
    #expect(bench.composer.attachments.isHidden)
    #expect(window.firstResponder === bench.composer.textView, "nothing is left there")
    undo.undo()
    #expect(bench.names == ["b.txt"])
    await bench.keeper.finish()
    #expect(bench.engine.files[bench.keeper.id]?.map(\.name) == ["b.txt"])
}

@MainActor
@Test func addingAFileCanBeUndone() async throws {
    let bench = try Bench()
    await bench.controller.attach([try bench.write("a.txt")]).value
    let undo = bench.composer.textView.undo
    #expect(undo.undoActionName == "Add Attachment")
    undo.undo()
    #expect(bench.names.isEmpty)
    undo.redo()
    #expect(bench.names == ["a.txt"])
}

/// A copy, so that what the draft has can't be changed. It is locked, so its app says so before
/// anything is changed in it, and in quarantine.
@MainActor
@Test func returnOpensALockedCopyUnderItsName() async throws {
    let bench = try Bench()
    await bench.controller.attach([try bench.write("a.txt")]).value
    bench.controller.window?.makeFirstResponder(bench.table)

    try bench.press("\r")
    try await until { bench.opened.count == 1 }
    try bench.press("\r")
    try await until { bench.opened.count == 2 }

    var copy = bench.opened[0]
    #expect(bench.opened[1] == copy, "one copy, however often")
    try FileManager.default.removeItem(at: copy)
    try bench.press("\r")
    try await until { bench.opened.count == 3 }
    copy = bench.opened[2]
    #expect(copy.lastPathComponent == "a.txt")
    #expect(try Data(contentsOf: copy) == Data("holds".utf8))
    #expect(!FileManager.default.isWritableFile(atPath: copy.path(percentEncoded: false)))
    let values = try copy.resourceValues(forKeys: [.quarantinePropertiesKey])
    #expect(values.quarantineProperties != nil)
    OpenedCopies.clear()
    #expect(!FileManager.default.fileExists(atPath: copy.path(percentEncoded: false)))
}

@Test func aCopyHasANameThatAnyDiskTakes() {
    #expect(OpenedCopies.fileName("Report.pdf") == "Report.pdf")
    #expect(OpenedCopies.fileName(".hidden") == "_.hidden")
    #expect(OpenedCopies.fileName("a/b.txt") == "a:b.txt")
    let long = OpenedCopies.fileName(String(repeating: "日本", count: 90) + ".pdf")
    #expect(long.utf8.count <= 255 && long.hasPrefix("日本") && long.hasSuffix(".pdf"))
}

@MainActor
@Test func sendingWaitsForAFileAndStopsIfItCantBeAdded() async throws {
    for fits in [true, false] {
        let bench = try Bench()
        typeIn("ada@example.org", into: bench.composer.to.textView)
        typeIn("Lunch", into: bench.composer.subject.textView)
        let copying = ManualPause()
        bench.engine.onAttach = { try? await copying.wait() }
        if !fits {
            bench.engine.attachErrors["a.txt"] =
                .FileRefused(refusal: .tooLarge(room: 2_000_000))
        }
        bench.controller.attach([try bench.write("a.txt")])
        try await until { copying.count == 1 }

        let sending = try #require(bench.controller.send())
        try await Task.sleep(for: .milliseconds(50))
        #expect(bench.engine.sent.isEmpty)
        copying.end()

        #expect(await sending.value == fits)
        #expect(bench.engine.sentFiles == (fits ? [["a.txt"]] : []))
        if !fits {
            #expect(bench.line.hasPrefix("“a.txt” wasn’t added."))
            #expect(bench.composer.isEditable)
            bench.controller.close()
        }
    }
}

/// Closing, quitting and signing out would leave the person thinking that the draft has it.
@MainActor
@Test func aFileRefusedAsItsWindowGoesKeepsTheWindow() async throws {
    for leave in ["close", "quit", "sign out"] {
        let office = try Office()
        let window = try office.begin()
        let copying = ManualPause()
        office.engine.onAttach = { try? await copying.wait() }
        office.engine.attachErrors["a.txt"] = .FileRefused(refusal: .diskFull)
        let file = FileManager.default.temporaryDirectory.appending(path: "\(UUID())/a.txt")
        try FileManager.default.createDirectory(
            at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data("holds".utf8).write(to: file)
        window.attach([file])
        try await until { copying.count == 1 }

        let leaving = Task {
            switch leave {
            case "close": return await window.finishAndClose()
            case "quit": return await office.leaving.quit()
            default:
                await office.leaving.signOut()
                return office.session.engine == nil
            }
        }
        try await Task.sleep(for: .milliseconds(50))
        copying.end()

        #expect(await !leaving.value, "\(leave)")
        #expect(office.composers.windows.contains { $0 === window })
        #expect(window.composer.statusLine.stringValue.hasPrefix("“a.txt” wasn’t added."))
        #expect(window.composer.isEditable)
        // They have been told, so the next time it goes.
        #expect(await window.finishAndClose())
    }
}

/// The first takes longer to add its file, so the second's is refused as that is waited for.
@MainActor
@Test func aFileRefusedInAnotherWindowAsTheAppGoesKeepsThemAll() async throws {
    for signsOut in [false, true] {
        let office = try Office()
        let (first, second) = (try office.begin(), try office.begin())
        let (slow, quick) = (ManualPause(), ManualPause())
        office.engine.attachErrors["b.txt"] = .FileRefused(refusal: .diskFull)
        let folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        for (window, name, copying) in [(first, "a.txt", slow), (second, "b.txt", quick)] {
            let file = folder.appending(path: name)
            try Data("holds".utf8).write(to: file)
            office.engine.onAttach = { try? await copying.wait() }
            window.attach([file])
            try await until { copying.count == 1 }
        }
        office.shown = []

        let leaving = Task {
            guard signsOut else { return await office.leaving.quit() }
            await office.leaving.signOut()
            return office.session.engine == nil
        }
        try await until { !first.composer.isEditable && !second.composer.isEditable }
        quick.end()
        let line = second.composer.statusLine
        try await until { line.stringValue.hasPrefix("“b.txt” wasn’t added.") }
        slow.end()

        #expect(await !leaving.value, "signs out: \(signsOut)")
        #expect(office.shown.last === second)
        #expect(office.composers.windows.count == 2)
        #expect(first.composer.isEditable && second.composer.isEditable)
        #expect(first.composer.attachments.files.map(\.name) == ["a.txt"])
        // They have been told, so the next time it goes.
        #expect(await office.leaving.quit())
    }
}

/// Files that another app has promised, which it writes on a thread of its own.
@MainActor
private final class Promise: PromisedFiles {
    private(set) var fileNames: [String] = []
    private(set) var folder: URL?
    private let names: [String]
    private let written: Int

    init(_ names: [String], written: Int) { (self.names, self.written) = (names, written) }

    func receivePromisedFiles(
        atDestination folder: URL, options: [AnyHashable: Any], operationQueue: OperationQueue,
        reader: @escaping (URL, (any Error)?) -> Void
    ) {
        (fileNames, self.folder) = (names, folder)
        nonisolated(unsafe) let reader = reader
        for name in names.prefix(written) {
            operationQueue.addOperation {
                let url = folder.appending(path: name)
                let failure: (any Error)?
                do {
                    try Data("\(name) in \(folder.lastPathComponent)".utf8).write(to: url)
                    failure = nil
                } catch { failure = error }
                reader(url, failure)
            }
        }
        operationQueue.waitUntilAllOperationsAreFinished()
    }
}

/// They are asked for before `attach` returns, since AppKit takes that only during the drop.
@MainActor
@Test func promisedFilesAreAskedForAtOnceAndAllAttached() async throws {
    let bench = try Bench()
    let promises = [Promise(["a.txt", "b.txt"], written: 2), Promise(["c.txt"], written: 1)]
    bench.controller.attach(promises)
    #expect(promises.allSatisfy { !$0.fileNames.isEmpty })
    #expect(promises[0].folder == promises[1].folder, "as AppKit demands of one drag")

    try await until { bench.names.count == 3 }
    #expect(bench.names.sorted() == ["a.txt", "b.txt", "c.txt"])
    #expect(!bench.line.contains("couldn’t"))
}

/// AppKit names them apart, but an app that writes them itself may not.
@MainActor
@Test func aPromisedFileThatReplacesAnotherIsSaid() async throws {
    let bench = try Bench()
    bench.controller.attach([Promise(["a.txt"], written: 1), Promise(["a.txt"], written: 1)])

    let said = "Something you dropped couldn’t be added. Try again."
    try await until { bench.line == said }
    #expect(bench.names == ["a.txt"])
}

@MainActor
@Test func aPromiseThatIsNeverKeptIsSaidAndHoldsUpClosingNoLonger() async throws {
    let bench = try Bench()
    let limit = ManualPause()
    bench.controller.promisePause = { try await limit.wait() }
    bench.controller.attach([Promise(["a.txt", "b.txt"], written: 1)])
    try await until { limit.count == 1 }
    let closing = Task { await bench.controller.finishAndClose() }
    try await Task.sleep(for: .milliseconds(50))
    limit.end()

    #expect(await !closing.value)
    #expect(bench.names == ["a.txt"])
    #expect(bench.line == "Something you dropped couldn’t be added. Try again.")
    #expect(await bench.controller.finishAndClose())
}

/// AppKit throws if a promise is asked for outside a drop.
@MainActor
@Test func aPromiseIsTakenWhenDroppedAndNotWhenPasted() {
    final class Writer: NSObject, NSFilePromiseProviderDelegate {
        func filePromiseProvider(
            _ provider: NSFilePromiseProvider, fileNameForType fileType: String
        ) -> String { "a.txt" }
        func filePromiseProvider(
            _ provider: NSFilePromiseProvider, writePromiseTo url: URL
        ) async throws {}
    }
    let writer = Writer()
    let pasteboard = aPasteboard([
        NSFilePromiseProvider(fileType: UTType.plainText.identifier, delegate: writer)
    ])
    #expect(Attachable(pasteboard) == nil)
    #expect(Attachable(pasteboard, isDropped: true)?.promises.count == 1)
}

/// As a photo taken with an iPhone does.
@MainActor
@Test func aPictureFromAServiceIsAttached() async throws {
    let bench = try Bench()
    let text = bench.composer.textView
    typeIn("Hello", into: text)
    #expect(text.readSelection(from: aPasteboard([aPicture()])))
    try await until { bench.names == ["Pasted Image.png"] }
    #expect(text.string == "Hello")
    #expect(text.readSelection(from: aPasteboard([" there" as NSString])))
    #expect(text.string == "Hello there")
}

@Test func aNoticeShowsBothEndsOfALongName() {
    let long = "A report that nobody could ever want to read to the end of, 2026.pages"
    let said = NotAttached.unreadable.text(of: [long])
    let shown = "“A report that nobod…e end of, 2026.pages”"
    #expect(said == "\(shown) wasn’t added. Posthouse can’t open it.")
}

/// Only for an upload that goes on for a while, and only while it does.
@MainActor
@Test func aLongUploadShowsHowFarItHasGot() async throws {
    let bench = try Bench()
    bench.engine.savesReachServer = false
    await bench.controller.attach([try bench.write("a.txt")]).value
    await bench.keeper.finish()
    let message = try #require(bench.engine.draftStates[bench.keeper.id]).messageId
    let upload = { (held: UInt64) in
        bench.engine.uploading = [
            DraftUpload(
                mailboxId: bench.engine.mailbox.id, messageId: message, held: held,
                total: 24_000_000)
        ]
        bench.events.yield(.uploadsChanged)
    }
    upload(1_000_000)
    try await until { bench.uploading.count == 1 }
    #expect(bench.composer.progress.isHidden)
    #expect(bench.line == "Saving…")

    bench.uploading.end()
    try await until { !bench.composer.progress.isHidden }
    #expect(bench.line == "Saving… 1 MB of 24 MB")
    upload(12_340_000)
    try await until { bench.line == "Saving… 12.3 MB of 24 MB" }
    #expect(bench.composer.progress.doubleValue == 12_340_000)

    bench.events.yield(.status(.offline(retryAt: .now)))
    try await until { bench.composer.progress.isHidden }
    #expect(bench.line == "Kept on this Mac until you’re back online")
    bench.events.yield(.status(.syncing))
    bench.engine.uploading = []
    bench.events.yield(.uploadsChanged)
    try await until { bench.line == "Saving…" }
}

/// What AppKit hands over as something is dragged.
@MainActor
private final class Drag: NSObject, @preconcurrency NSDraggingInfo {
    let draggingPasteboard: NSPasteboard
    init(_ pasteboard: NSPasteboard) { draggingPasteboard = pasteboard }
    var draggingDestinationWindow: NSWindow? { nil }
    var draggingSourceOperationMask: NSDragOperation { .every }
    var draggingLocation: NSPoint { .zero }
    var draggedImageLocation: NSPoint { .zero }
    var draggedImage: NSImage? { nil }
    var draggingSource: Any? { nil }
    var draggingSequenceNumber: Int { 1 }
    func slideDraggedImage(to screenPoint: NSPoint) {}
    var draggingFormation = NSDraggingFormation.default
    var animatesToDestination = false
    var numberOfValidItemsForDrop = 1
    func enumerateDraggingItems(
        options: NSDraggingItemEnumerationOptions, for view: NSView?, classes: [AnyClass],
        searchOptions: [NSPasteboard.ReadingOptionKey: Any],
        using block: (NSDraggingItem, Int, UnsafeMutablePointer<ObjCBool>) -> Void
    ) {}
    var springLoadingHighlight: NSSpringLoadingHighlight { .none }
    func resetSpringLoading() {}
}

/// On the text as anywhere else, and never as the file's name in it.
@MainActor
@Test func aFileDroppedAnywhereIsAttached() async throws {
    let bench = try Bench()
    let drop = bench.composer.dropView
    let places: [NSView] = [
        drop, bench.composer.textView, bench.composer.to.textView,
        bench.composer.subject.textView,
    ]
    #expect(drop.registeredDraggedTypes.contains(.fileURL))
    for (index, view) in places.enumerated() {
        let url = try bench.write("\(index).txt")
        let drag = Drag(aPasteboard([url as NSURL]))
        #expect(view.draggingEntered(drag) == .copy)
        #expect(drop.isHighlighted)
        #expect(view.prepareForDragOperation(drag) && view.performDragOperation(drag))
        view.concludeDragOperation(drag)
        #expect(!drop.isHighlighted)
        try await until { bench.names.count == index + 1 }
    }
    #expect(bench.keeper.content() == DraftKeeper.nothing)

    let words = Drag(aPasteboard(["Hello" as NSString]))
    #expect(drop.draggingEntered(words) == [])
    #expect(!drop.isHighlighted)
    bench.controller.hold()
    let late = Drag(aPasteboard([try bench.write("late.txt") as NSURL]))
    #expect(bench.composer.textView.draggingEntered(late) == [])
    #expect(!drop.performDragOperation(late))
    bench.controller.release()
}

@MainActor
@Test func nothingIsAttachedWhileItCantBeEdited() async throws {
    let bench = try Bench()
    let url = try bench.write("a.txt")
    #expect(bench.composer.dropView.takesFiles())
    bench.controller.hold()
    #expect(!bench.composer.dropView.takesFiles())
    let item = NSMenuItem(
        title: "", action: #selector(ComposerWindowController.attachFiles(_:)), keyEquivalent: "")
    #expect(!bench.controller.validateMenuItem(item))
    bench.controller.attach(try #require(Attachable(aPasteboard([url as NSURL]))))
    await bench.keeper.addAll()
    #expect(bench.names.isEmpty)
    bench.controller.release()
    #expect(bench.controller.validateMenuItem(item))

    // Those it has can still be opened, and not taken out.
    await bench.controller.attach([url]).value
    bench.controller.hold()
    bench.controller.window?.makeFirstResponder(bench.table)
    try bench.press("\u{7f}")
    #expect(bench.names == ["a.txt"])
    bench.controller.release()
}

/// Tab goes from the text's end round to the files and on, but only if there are any.
@MainActor
@Test func theFilesAreReachedByKeyboard() async throws {
    let bench = try Bench()
    let window = try #require(bench.controller.window)
    window.makeFirstResponder(bench.composer.textView)
    window.selectKeyView(following: bench.composer.textView)
    #expect(window.firstResponder === bench.composer.to.textView)

    await bench.controller.attach([try bench.write("a.txt")]).value
    window.makeFirstResponder(bench.composer.textView)
    window.selectKeyView(following: bench.composer.textView)
    #expect(window.firstResponder === bench.table)
    #expect(bench.table.accessibilityLabel() == "Attachments")
    let cell = try #require(bench.table.view(atColumn: 0, row: 0, makeIfNecessary: true))
    #expect(cell.accessibilityLabel() == "a.txt, 5 bytes")
}

@MainActor
@Test func oneTooLargeToSendPutsTheKeyboardOnItsFiles() async throws {
    let bench = try Bench()
    await bench.controller.attach([try bench.write("a.txt")]).value
    bench.composer.show(.tooLarge)
    #expect(bench.line == "Too large to send. Remove a file or make it shorter.")
    #expect(bench.controller.window?.firstResponder === bench.table)
}

@MainActor
@Test func aDraftOpensWithItsFiles() throws {
    let file = AttachedFile(id: UUID(), name: "a.pdf", contentType: "application/pdf", size: 3)
    let bench = try Bench()
    let id = UUID()
    bench.engine.draftStates[id] = DraftState(
        messageId: UUID(), place: .server, isListed: true, inTrash: false)
    let keeper = DraftKeeper(
        session: bench.session, mailboxID: bench.engine.mailbox.id, id: id,
        opened: DraftKeeper.nothing, files: [file])
    let controller = ComposerWindowController(
        keeper: keeper, content: DraftKeeper.nothing, address: nil)
    #expect(controller.composer.attachments.files == [file])
}
