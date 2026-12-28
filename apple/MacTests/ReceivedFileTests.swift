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
            mailboxId: bench.engine.mailbox.id, messageId: bench.message.id, raw: "one", part: "2",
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
    #expect(cell.accessibilityCustomActions()?.last?.name == "Download")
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

    // Trying again asks where.
    let somewhere = bench.folder.appending(path: "b.txt")
    bench.reader.files.chooseFile = { _, _ in somewhere }
    try bench.cell(0).button.performClick(nil)
    try await until { bench.states == [.here] && bench.said.count == 2 }
    #expect(try String(contentsOf: somewhere, encoding: .utf8) == "one")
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

/// In Finder's folders the sandbox lets the app write under the name it was given and no other, as
/// this folder does.
@MainActor
@Test func oneWhoseNameIsTakenBeforeItComesSaysSoAndCanBeSavedElsewhere() async throws {
    let bench = try Bench([("a.txt", "holds")])
    let writer = bench.view.list.tableView(bench.table, pasteboardWriterForRow: 0)
    let provider = try #require(writer as? NSFilePromiseProvider)
    let finder = bench.folder.appending(path: "Finder")
    try FileManager.default.createDirectory(at: finder, withIntermediateDirectories: false)
    let to = finder.appending(path: "a.txt")
    try Data("theirs".utf8).write(to: to)
    let path = finder.path(percentEncoded: false)
    #expect(chmod(path, 0o555) == 0)
    defer { chmod(path, 0o755) }

    let error = await write(provider, to: to)

    #expect(error as? AttachmentProblem == .nameTaken)
    #expect(bench.states == [.failed(.nameTaken)])
    #expect(try String(contentsOf: to, encoding: .utf8) == "theirs")
    bench.reader.files.chooseFile = { [folder = bench.folder] _, _ in
        folder.appending(path: "b.txt")
    }
    try bench.cell(0).button.performClick(nil)
    try await until { bench.said.last == "a.txt saved" }
    #expect(try bench.names() == ["Finder", "b.txt"])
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
    #expect(bench.reader.files.underWay.count == 0)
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
    bench.table.panel = .init(isShown: { _ in false }, show: { shown += 1 })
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

// MARK: - What the person didn't ask for

/// A second save to the same place, or another app, can put a file there while the first is on its
/// way. Nobody agreed to lose that.
@MainActor
@Test(arguments: [false, true])
func savingNeverReplacesAFileThatCameSinceThePersonChose(isThereBefore: Bool) async throws {
    let bench = try Bench([("a.txt", "holds")])
    let to = bench.folder.appending(path: "a.txt")
    if isThereBefore { try Data("old".utf8).write(to: to) }
    var asked = 0
    bench.reader.files.chooseFile = { [folder = bench.folder] _, _ in
        asked += 1
        return asked == 1 ? to : folder.appending(path: "b.txt")
    }
    let downloading = ManualPause()
    bench.engine.onDownload = { try? await downloading.wait() }
    bench.view.saveAll()
    try await until { downloading.count == 1 }
    try? FileManager.default.removeItem(at: to)
    try Data("theirs".utf8).write(to: to)
    downloading.end()

    try await until { !bench.said.isEmpty }
    #expect(try String(contentsOf: to, encoding: .utf8) == "theirs")
    #expect(bench.said.first?.hasSuffix("There’s another file of that name there now.") == true)
    // Trying again asks where.
    try bench.cell(0).button.performClick(nil)
    try await until { bench.said.count == 2 }
    #expect((asked, bench.said.last) == (2, "a.txt saved"))
    #expect(try bench.names() == ["a.txt", "b.txt"])
}

@MainActor
@Test func theArrowsDownloadNothingWhileQuickLookIsOpen() async throws {
    let bench = try Bench([("a.txt", "a"), ("b.txt", "b"), ("c.txt", "c")], here: ["2", "4"])
    var (hidden, reloads) = (0, 0)
    bench.table.panel = .init(
        isShown: { _ in true }, show: {}, hide: { hidden += 1 }, reload: { reloads += 1 })
    let shown = {
        (0..<bench.table.numberOfPreviewItems(in: nil)).compactMap {
            (bench.table.previewPanel(nil, previewItemAt: $0) as? URL)?.lastPathComponent
        }
    }
    bench.select([0])
    try await until { shown() == ["a.txt"] }

    let before = reloads
    bench.select([1])
    try await until { reloads > before }
    #expect(shown().isEmpty)
    bench.select([2])
    try await until { shown() == ["c.txt"] }
    try await Task.sleep(for: .milliseconds(50))
    #expect(shown() == ["c.txt"])
    #expect(bench.engine.downloaded.isEmpty)
    #expect(hidden == 0)
}

@MainActor
@Test func theArrowsKeepWhatIsSelectedInSight() throws {
    let bench = try Bench((1...40).map { ("\($0).txt", "x") })
    bench.window.setContentSize(NSSize(width: 860, height: 480))
    bench.view.moreButton.performClick(nil)
    bench.window.layoutIfNeeded()
    bench.select([0])
    let clip = bench.reader.scrollView.contentView
    let isInSight = { () -> Bool in
        let row = bench.table.rect(ofRow: bench.table.selectedRow)
        let line = bench.table.convert(row, to: bench.reader.documentView)
        return clip.bounds.insetBy(dx: 0, dy: -1).contains(NSRect(
            x: clip.bounds.minX, y: line.minY, width: 1, height: line.height))
    }
    for _ in 0..<39 {
        try bench.press("\u{F701}", code: 125)
        #expect(isInSight(), "row \(bench.table.selectedRow)")
    }
    #expect(bench.table.selectedRow == 39)
    for _ in 0..<39 { try bench.press("\u{F700}", code: 126) }
    #expect(bench.table.selectedRow == 0 && isInSight())
}

@MainActor
@Test func voiceOverHearsThatADownloadHasEnded() async throws {
    let bench = try Bench([("a.txt", "holds")])
    try bench.cell(0).button.performClick(nil)
    try await until { bench.states == [.here] && !bench.said.isEmpty }
    #expect(bench.said == ["a.txt downloaded"])
}

@MainActor
@Test func aTinyFileIsNeverLessThanWhatHasComeOfIt() async throws {
    let bench = try Bench([("a.txt", String(repeating: "x", count: 60))])
    bench.engine.downloading = [
        AttachmentDownload(
            mailboxId: bench.engine.mailbox.id, messageId: bench.message.id, raw: "one", part: "2",
            received: 0, total: 60, isWaiting: false)
    ]
    bench.events.yield(.downloadsChanged)
    try await until { bench.states != [.notHere(isOffline: false)] }
    let texts = try bench.cell(0).texts
    #expect(texts.contains("60 bytes of 60 bytes"), "\(texts)")
}

/// A disk of 2 MB, as a stick that is nearly full.
@MainActor
@Test(.enabled(if: windowsMayShow))
func aFullDiskElsewhereIsntSaidToBeThisMac() async throws {
    let bench = try Bench([("a.txt", String(repeating: "x", count: 3_000_000))])
    let image = bench.folder.appending(path: "stick.dmg").path(percentEncoded: false)
    let stick = bench.folder.appending(path: "Stick")
    let mount = stick.path(percentEncoded: false)
    try hdiutil("create", "-size", "2m", "-fs", "HFS+", "-volname", "Stick", image)
    try hdiutil("attach", "-nobrowse", "-mountpoint", mount, image)
    defer { try? hdiutil("detach", "-force", mount) }
    bench.reader.files.chooseFile = { name, _ in stick.appending(path: name.text) }
    bench.view.saveAll()
    try await until { !bench.said.isEmpty }
    #expect(bench.said == ["a.txt. There isn’t enough space there."])
}

private func hdiutil(_ arguments: String...) throws {
    let process = try Process.run(URL(filePath: "/usr/bin/hdiutil"), arguments: arguments)
    process.waitUntilExit()
    #expect(process.terminationStatus == 0)
}

extension NSView {
    /// What every label in it says.
    fileprivate var texts: [String] {
        subviews.flatMap { ($0 as? NSTextField).map { [$0.stringValue] } ?? $0.texts }
    }
}

// MARK: - Closing the last window and quitting

/// The whole app, on a Message with one attachment that is on its way to where it is saved.
@MainActor
private struct Saving {
    let office: Office
    let folder: URL
    let downloading = ManualPause()
    let provider: NSFilePromiseProvider?
    var to: URL { folder.appending(path: "a.txt") }

    init(dragged: Bool) async throws {
        office = try Office()
        folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let engine = office.engine
        let file = Attachment(part: "2", filename: "a.txt", contentType: "text/plain", size: 5)
        let message = aMessage(attachments: [file])
        engine.threadMessages[message.threadId] = [message]
        engine.attachmentsHeld[message.id] = ["2": Data("holds".utf8)]
        engine.onDownload = { [downloading] in try? await downloading.wait() }
        let reader = try #require(office.windows.main?.readerController)
        reader.files.announce = { _ in }
        reader.files.chooseFile = { [folder] _, _ in folder.appending(path: "a.txt") }
        reader.reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
        let view = reader.messageViews[0].attachments
        if dragged {
            let writer = view.list.tableView(view.list.table, pasteboardWriterForRow: 0)
            provider = writer as? NSFilePromiseProvider
            let (provider, to) = (try #require(provider), folder.appending(path: "a.txt"))
            Task { _ = await write(provider, to: to) }
        } else {
            provider = nil
            view.saveAll()
        }
        try await until { [downloading] in downloading.count == 1 }
    }

    var isSaved: Bool { FileManager.default.fileExists(atPath: to.path(percentEncoded: false)) }

    func end() { try? FileManager.default.removeItem(at: folder) }
}

@MainActor
@Test(arguments: [false, true])
func theAppStaysUntilAFileIsSaved(dragged: Bool) async throws {
    let saving = try await Saving(dragged: dragged)
    defer { saving.end() }
    saving.office.windows.main?.close()
    #expect(!saving.office.windows.quitsWithLastWindow)

    saving.downloading.end()

    try await until { saving.office.windows.quitsWithLastWindow }
    #expect(saving.isSaved)
}

/// Nobody would hear of it with the window closed, and the app isn't kept for ever.
@MainActor
@Test func aSaveThatFailsBringsTheWindowBackAndEndsTheWait() async throws {
    let saving = try await Saving(dragged: false)
    defer { saving.end() }
    saving.office.windows.main?.close()
    saving.office.shown = []
    saving.office.engine.downloadError = .Offline

    saving.downloading.end()

    try await until { saving.office.windows.quitsWithLastWindow }
    #expect(saving.office.shown.map { $0 === saving.office.windows.main } == [true])
}

@MainActor
@Test(arguments: [false, true])
func quittingAsksAboutAFileThatIsStillBeingSaved(agrees: Bool) async throws {
    let saving = try await Saving(dragged: false)
    defer { saving.end() }
    let quitting = Work { await saving.office.leaving.quit() }

    try await saving.office.answer(agrees)

    if agrees {
        try await until { saving.office.engine.cancelled == ["2"] }
        saving.downloading.end()
    }
    #expect(try await quitting.end() == agrees)
    #expect(saving.office.asked == ["A file is still being saved"])
    if !agrees {
        saving.downloading.end()
        try await until { saving.isSaved }
    }
}
