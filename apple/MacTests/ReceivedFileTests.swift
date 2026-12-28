import AppKit
import PosthouseShared
import PosthouseTestSupport
import Testing

// The attachments of a Message, as the reader has them. No window is ever shown.

/// The main window on a Message with these files, what it opened, and what VoiceOver was told.
@MainActor
private final class Bench {
    let engine: FakeEngine
    let events: AsyncStream<EngineEvent>.Continuation
    let controller: MainWindowController
    let message: Message
    let folder: URL
    var opened: [URL] = []
    var said: [String] = []

    var reader: ReaderViewController { controller.readerController }
    var window: NSWindow { controller.window! }
    var view: MessageAttachmentsView { reader.messageViews[0].attachments }
    var table: AttachmentsTable { view.list.table }
    var states: [AttachmentState] { view.list.files.map(\.state) }

    /// Each file is its name and what it holds.
    init(_ files: [(String?, String)], here: Set<String> = []) throws {
        _ = NSApplication.shared
        let session: Session
        (session, engine, events) = try aSignedInSession()
        let attachments = files.enumerated().map { index, file in
            Attachment(
                part: "\(index + 2)", filename: file.0, contentType: "text/plain",
                size: Int64(file.1.utf8.count))
        }
        message = aMessage(attachments: attachments)
        engine.threadMessages[message.threadId] = [message]
        engine.attachmentsHeld[message.id] = Dictionary(
            uniqueKeysWithValues: zip(attachments, files).map { ($0.part, Data($1.1.utf8)) })
        engine.partsHere[message.id] = here
        folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        controller = MainWindowController(session: session)
        reader.files.openCopy = { [weak self] in
            self?.opened.append($0)
            return true
        }
        reader.files.announce = { [weak self] in self?.said.append($0) }
        reader.reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    }

    deinit { try? FileManager.default.removeItem(at: folder) }

    func press(_ characters: String, code: UInt16 = 0) throws {
        table.keyDown(with: try key(characters, code: code))
    }

    func cell(_ row: Int) throws -> AttachmentCell {
        window.layoutIfNeeded()
        let cell = table.view(atColumn: 0, row: row, makeIfNecessary: true)
        return try #require(cell as? AttachmentCell)
    }

    func select(_ rows: IndexSet) {
        window.makeFirstResponder(table)
        table.selectRowIndexes(rows, byExtendingSelection: false)
    }

    func names() throws -> [String] {
        try FileManager.default.contentsOfDirectory(
            atPath: folder.path(percentEncoded: false)
        ).sorted()
    }
}

/// Fails unless macOS will treat the file as one that came by mail.
private func expectInQuarantine(
    _ url: URL, sourceLocation: SourceLocation = #_sourceLocation
) throws {
    var url = url
    url.removeAllCachedResourceValues()
    let path = url.path(percentEncoded: false)
    #expect(
        getxattr(path, "com.apple.quarantine", nil, 0, 0, 0) > 0, sourceLocation: sourceLocation)
    let values = try url.resourceValues(forKeys: [.quarantinePropertiesKey])
    let properties = try #require(values.quarantineProperties, sourceLocation: sourceLocation)
    #expect(
        properties[kLSQuarantineTypeKey as String] as? String
            == kLSQuarantineTypeEmailAttachment as String, sourceLocation: sourceLocation)
}

@MainActor
@Test func aMessageShowsItsAttachmentsAndDownloadsNone() throws {
    let bench = try Bench([("Report.pdf", "12345"), (nil, "")], here: ["3"])

    #expect(!bench.view.isHidden)
    #expect(bench.view.list.files.map(\.name) == ["Report.pdf", "Attachment.txt"])
    #expect(bench.states == [.notHere(isOffline: false), .here])
    let spoken = try [bench.cell(0), bench.cell(1)].map { $0.accessibilityLabel() ?? "" }
    #expect(spoken[0].hasPrefix("Report.pdf, PDF"))
    #expect(spoken[0].hasSuffix(", 5 bytes, not downloaded"))
    #expect(spoken[1].hasSuffix(", Empty"))
    let offered = try [bench.cell(0), bench.cell(1)].map {
        $0.accessibilityCustomActions()?.map(\.name)
    }
    #expect(
        offered == [["Open", "Quick Look", "Save", "Download"], ["Open", "Quick Look", "Save"]])
    #expect(bench.engine.downloaded.isEmpty)
}

@MainActor
@Test func aClosedMessageSaysThatItHasAttachments() throws {
    let bench = try Bench([("a.txt", "a")])
    let newer = aMessage(threadID: bench.message.threadId)
    bench.engine.threadMessages[bench.message.threadId]?.append(newer)
    bench.reader.reader.close()
    bench.reader.reader.open(
        mailboxID: bench.engine.mailbox.id, threadID: bench.message.threadId)

    let spoken = bench.reader.messageViews.map { $0.header.accessibilityLabel() ?? "" }
    #expect(spoken[0].hasPrefix("Unread, Has attachments, "))
    #expect(!spoken[1].contains("attachments"))
    #expect(bench.reader.messageViews.map(\.attachments.isHidden) == [true, true])
}

@MainActor
@Test func returnOpensALockedCopyInQuarantine() async throws {
    let bench = try Bench([("../in\u{202E}voice.pdf", "holds")])
    bench.select([0])

    try bench.press("\r", code: 36)
    try await until { bench.opened.count == 1 }

    let copy = bench.opened[0]
    #expect(copy.lastPathComponent == "_invoice.pdf")
    #expect(try Data(contentsOf: copy) == Data("holds".utf8))
    #expect(!FileManager.default.isWritableFile(atPath: copy.path(percentEncoded: false)))
    try expectInQuarantine(copy)
    #expect(bench.states == [.here])

    // The same copy the next time.
    try bench.press("\r", code: 36)
    try await until { bench.opened.count == 2 }
    #expect(bench.opened[1] == copy)
    #expect(bench.engine.downloaded == ["2"])
}

@MainActor
@Test func oneThatNothingOpensSaysSoAndCanBeTriedAgain() async throws {
    let bench = try Bench([("a.zzz", "holds")], here: ["2"])
    let openCopy = bench.reader.files.openCopy
    bench.reader.files.openCopy = { _ in false }
    bench.view.openChosen()
    try await until { bench.states == [.failed(.cantOpen)] }
    #expect(bench.said == ["a.zzz. No app on this Mac could open it."])
    let tall = bench.view.list.tableView(bench.table, heightOfRow: 0)
    #expect(tall > bench.table.rowHeight)

    bench.reader.files.openCopy = openCopy
    try bench.cell(0).button.performClick(nil)
    try await until { bench.opened.count == 1 }
    #expect(bench.states == [.here])
}

@MainActor
@Test func aDownloadShowsHowFarItIsAndCanBeStopped() async throws {
    let bench = try Bench([("a.txt", "holds")])
    let downloading = ManualPause()
    bench.engine.onDownload = { try? await downloading.wait() }
    let cell = try bench.cell(0)
    #expect(cell.button.accessibilityLabel() == "Download")
    cell.button.performClick(nil)
    try await until { downloading.count == 1 }
    bench.engine.downloading = [
        AttachmentDownload(
            mailboxId: bench.engine.mailbox.id, messageId: bench.message.id, part: "2",
            received: 2, total: 5, isWaiting: false)
    ]
    bench.events.yield(.downloadsChanged)
    try await until { bench.states == [.downloading(received: 2, total: 5, isWaiting: false)] }
    #expect(try bench.cell(0) === cell, "the line stays under the pointer")
    #expect(cell.accessibilityLabel()?.hasSuffix("downloading, 40 percent") == true)
    #expect(cell.button.accessibilityLabel() == "Cancel Download")

    // Escape does what the button does.
    bench.select([0])
    try bench.press("\u{1B}", code: 53)
    #expect(bench.engine.cancelled == ["2"])
    bench.engine.downloading = []
    downloading.end()
    try await until { bench.states == [.notHere(isOffline: false)] }
    #expect(bench.said.isEmpty)
}

@MainActor
@Test func offlineOneThatIsHereOpensAndOneThatIsntSaysSo() async throws {
    let bench = try Bench([("a.txt", "here"), ("b.txt", "there")], here: ["2"])
    bench.events.yield(.status(.offline(retryAt: .now)))
    try await until { bench.states == [.here, .notHere(isOffline: true)] }
    bench.engine.downloadError = .Offline
    bench.select([0, 1])

    try bench.press("\r", code: 36)

    try await until { bench.states == [.here, .failed(.offline)] && bench.opened.count == 1 }
    #expect(bench.opened[0].lastPathComponent == "a.txt")
    #expect(bench.said == ["b.txt. You’re offline, and it isn’t on this Mac yet."])
}

@MainActor
@Test func aSavedFileIsTheirsToChangeAndInQuarantine() async throws {
    let bench = try Bench([("a.txt", "holds")])
    let to = bench.folder.appending(path: "mine.txt")
    var suggested: [String] = []
    bench.reader.files.chooseFile = { name, _ in
        suggested.append(name.text)
        return to
    }

    for before in [nil, "old"] as [String?] {
        if let before { try Data(before.utf8).write(to: to) }
        let said = bench.said.count
        bench.view.saveButton.performClick(nil)
        try await until { bench.said.count > said }

        #expect(try Data(contentsOf: to) == Data("holds".utf8))
        #expect(FileManager.default.isWritableFile(atPath: to.path(percentEncoded: false)))
        try expectInQuarantine(to)
    }
    #expect(suggested == ["a.txt", "a.txt"])
    #expect(bench.said == ["a.txt saved", "a.txt saved"])
    #expect(try bench.names() == ["mine.txt"])
}

@MainActor
@Test func savingAllNumbersThoseThatWouldReplaceAFile() async throws {
    let bench = try Bench([("a.txt", "one"), ("a.txt", "two"), ("b", "three")])
    try Data("mine".utf8).write(to: bench.folder.appending(path: "a.txt"))
    bench.reader.files.chooseFolder = { [folder = bench.folder] count, _ in
        #expect(count == 3)
        return folder
    }

    bench.view.saveButton.performClick(nil)
    try await until { !bench.said.isEmpty }

    #expect(bench.said == ["3 files saved"])
    #expect(try bench.names() == ["a 2.txt", "a 3.txt", "a.txt", "b"])
    let holds = try bench.names().map {
        try String(contentsOf: bench.folder.appending(path: $0), encoding: .utf8)
    }
    #expect(holds == ["one", "two", "mine", "three"])
    for name in ["a 2.txt", "a 3.txt", "b"] {
        try expectInQuarantine(bench.folder.appending(path: name))
    }
}

@MainActor
@Test func savingWhereNothingCanBeWrittenSaysSo() async throws {
    let bench = try Bench([("a.txt", "one")])
    let nowhere = bench.folder.appending(path: "gone/a.txt")
    bench.reader.files.chooseFile = { _, _ in nowhere }
    bench.view.saveAll()
    try await until { bench.states == [.failed(.cantSave)] }

    // Trying again saves it there, and asks nothing.
    bench.reader.files.chooseFile = { _, _ in
        Issue.record("it asked again")
        return nil
    }
    try FileManager.default.createDirectory(
        at: nowhere.deletingLastPathComponent(), withIntermediateDirectories: true)
    try bench.cell(0).button.performClick(nil)
    try await until { bench.states == [.here] && bench.said.count == 2 }
    #expect(try String(contentsOf: nowhere, encoding: .utf8) == "one")
}

// MARK: - Dragging out

/// What another app gets of a promise, as AppKit asks for it.
@MainActor
private func write(_ provider: NSFilePromiseProvider, to url: URL) async -> (any Error)? {
    let delegate = provider.delegate
    return await withCheckedContinuation { continuation in
        delegate?.filePromiseProvider(provider, writePromiseTo: url) {
            continuation.resume(returning: $0)
        }
    }
}

@MainActor
@Test func oneDraggedOutIsDownloadedOnceItIsDroppedAndReplacesNothing() async throws {
    let bench = try Bench([("a.txt", "holds")])
    let list = bench.view.list
    let writer = list.tableView(bench.table, pasteboardWriterForRow: 0)
    let provider = try #require(writer as? NSFilePromiseProvider)
    let name = provider.delegate?.filePromiseProvider(provider, fileNameForType: "public.data")
    #expect((name, provider.fileType) == ("a.txt", "public.plain-text"))
    #expect(bench.engine.downloaded.isEmpty)
    let to = bench.folder.appending(path: "a.txt")
    try Data("mine".utf8).write(to: to)

    let error = await write(provider, to: to)

    #expect(error == nil)
    #expect(bench.engine.downloaded == ["2"])
    #expect(try bench.names() == ["a 2.txt", "a.txt"])
    #expect(try String(contentsOf: to, encoding: .utf8) == "mine")
    try expectInQuarantine(bench.folder.appending(path: "a 2.txt"))
}

@MainActor
@Test func oneDroppedThatCantBeHadTellsWhereItWasDropped() async throws {
    let bench = try Bench([("a.txt", "holds")])
    bench.engine.downloadError = .Offline
    let writer = bench.view.list.tableView(bench.table, pasteboardWriterForRow: 0)
    let provider = try #require(writer as? NSFilePromiseProvider)

    let error = await write(provider, to: bench.folder.appending(path: "a.txt"))

    #expect(error as? AttachmentProblem == .offline)
    #expect(bench.states == [.failed(.offline)])
    #expect(try bench.names().isEmpty)
    #expect(PromisedAttachment.underWay == 0)
}

/// Asks for what is promised as AppKit does, for a drop that no test can make.
@MainActor
private struct Dropped: PromisedFiles {
    let provider: NSFilePromiseProvider
    var fileNames: [String] { [] }

    func receivePromisedFiles(
        atDestination destinationDir: URL, options: [AnyHashable: Any],
        operationQueue: OperationQueue, reader: @escaping (URL, (any Error)?) -> Void
    ) {
        let name = provider.delegate?.filePromiseProvider(provider, fileNameForType: "public.data")
        let url = destinationDir.appending(path: name ?? "")
        nonisolated(unsafe) let reader = reader
        provider.delegate?.filePromiseProvider(provider, writePromiseTo: url) { reader(url, $0) }
    }
}

@MainActor
@Test func oneDroppedOnADraftIsAttachedToIt() async throws {
    let bench = try Bench([("a.txt", "holds")])
    let session = try aSignedInSession().0
    let engine = try #require(session.engine as? FakeEngine)
    let keeper = DraftKeeper(
        session: session, mailboxID: engine.mailbox.id, id: UUID(), opened: DraftKeeper.nothing)
    let composer = ComposerWindowController(
        keeper: keeper, content: DraftKeeper.nothing, address: nil)
    composer.announce = { _ in }
    let writer = bench.view.list.tableView(bench.table, pasteboardWriterForRow: 0)
    let provider = try #require(writer as? NSFilePromiseProvider)

    composer.attach([Dropped(provider: provider)])

    try await until { composer.composer.attachments.files.count == 1 }
    let file = composer.composer.attachments.files[0]
    #expect((file.name, file.size) == ("a.txt", 5))
}

// MARK: - The keyboard and the menus

@MainActor
@Test func tabReachesTheAttachmentsAndKeysForMailStillWork() throws {
    let bench = try Bench([("a.txt", "a"), ("b.txt", "b")])
    let reader = bench.reader
    bench.window.makeFirstResponder(reader.documentView)
    for _ in 0..<10 where bench.window.firstResponder !== bench.table {
        bench.window.selectNextKeyView(nil)
    }
    #expect(bench.window.firstResponder === bench.table)
    #expect(bench.table.selectedRowIndexes == [0])
    #expect(bench.table.accessibilityLabel() == "Attachments")
    #expect(reader.messageWithKeyboard?.id == bench.message.id)
    var archived = 0
    reader.documentView.onArchive = { archived += 1 }

    try bench.press("e", code: 14)
    #expect(archived == 1)
    try bench.press("\t", code: 48)
    #expect(bench.window.firstResponder !== bench.table)
}

@MainActor
@Test func spaceLooksAtACopyOnceItIsHereIfTheyAreStillOnIt() async throws {
    let bench = try Bench([("a.txt", "a"), ("b.txt", "b")])
    var shown = 0
    bench.table.showPanel = { shown += 1 }
    let downloading = ManualPause()
    bench.engine.onDownload = { try? await downloading.wait() }
    bench.select([0])
    try bench.press(" ", code: 49)
    try await until { downloading.count == 1 }
    #expect(shown == 0)
    downloading.end()
    try await until { shown == 1 }
    #expect(bench.table.numberOfPreviewItems(in: nil) == 1)
    let item = bench.table.previewPanel(nil, previewItemAt: 0) as? URL
    try expectInQuarantine(try #require(item))

    // Another is chosen before the second has come.
    bench.select([1])
    try bench.press(" ", code: 49)
    try await until { downloading.count == 1 }
    bench.select([0])
    downloading.end()
    try await until { bench.states == [.here, .here] }
    try await Task.sleep(for: .milliseconds(50))
    #expect(shown == 1)
}

@MainActor
@Test func theMenuBarActsOnWhatIsChosen() throws {
    let bench = try Bench([("a.txt", "a"), ("b.txt", "b")])
    let item = { (action: Selector) in NSMenuItem(title: "", action: action, keyEquivalent: "") }
    let can = { bench.controller.validateMenuItem(item($0)) }
    let open = #selector(MainWindowController.openAttachment(_:))
    let save = item(#selector(MainWindowController.saveAttachment(_:)))
    let saveAll = #selector(MainWindowController.saveAllAttachments(_:))
    let look = #selector(MainWindowController.quickLookAttachment(_:))
    // Two, and neither is chosen.
    #expect(!can(open) && can(saveAll) && can(look))
    bench.select([0, 1])
    #expect(can(open))
    #expect(bench.controller.validateMenuItem(save) && save.title == "Save Attachments…")

    bench.reader.reader.close()
    #expect(!can(open) && !can(saveAll) && !can(look))
}

@MainActor
@Test func ofVeryManyTheFirstFewShowUntilTheRestAreAskedFor() throws {
    let bench = try Bench((1...40).map { ("\($0).txt", "x") })
    #expect(bench.view.list.files.count == MessageAttachmentsView.mostLines)
    #expect(bench.view.moreButton.title == "Show 34 More")
    #expect(bench.view.count == 40)
    bench.view.moreButton.performClick(nil)
    #expect(bench.view.list.files.count == 40)
}
