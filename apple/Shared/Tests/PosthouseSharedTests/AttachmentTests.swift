import Foundation
import PosthouseTestSupport
import Testing
import UniformTypeIdentifiers

@testable import PosthouseShared

// What an attachment is called and opens as, and how those of a Message are getting on.

private func named(_ name: String?, _ type: String = "application/octet-stream") -> String {
    AttachmentName(name, contentType: type).text
}

@Test func aNameKeepsWhatCanBeSeen() {
    #expect(named("Report 2026.pdf") == "Report 2026.pdf")
    #expect(named("Café 日本語.csv") == "Café 日本語.csv")
    #expect(named("cafe\u{301}.txt") == "caf\u{e9}.txt")
    #expect(named("👩\u{200D}💻 ❤\u{FE0F}.txt") == "👩\u{200D}💻 ❤\u{FE0F}.txt")
    #expect(named("Makefile", "text/plain") == "Makefile")
}

@Test func aNameHasNoPathAndIsNeverHidden() {
    #expect(named("../../etc/passwd") == "_.._etc_passwd")
    #expect(named("C:\\Windows\\a.exe") == "C__Windows_a.exe")
    #expect(named(".bashrc") == "bashrc")
    #expect(named(". . .") == "Attachment")
    #expect(named("a\u{0}b\u{7}.txt") == "ab.txt")
    #expect(named("two\r\nlines.txt") == "two lines.txt")
}

/// `fdp.exe`, written so that it reads as `exe.pdf`, and one whose ending is far to the right.
@Test func aNameCantHideWhatItOpensAs() {
    let turned = AttachmentName("invoice\u{202E}fdp.exe", contentType: "application/pdf")
    #expect(turned.text == "invoicefdp.exe")
    #expect(!turned.kind.conforms(to: .pdf))
    for hidden in ["\u{2066}", "\u{200F}", "\u{200B}", "\u{FEFF}", "\u{3164}", "\u{E0041}"] {
        #expect(named("a\(hidden).pdf\(hidden).exe") == "a.pdf.exe")
    }
    let spaces = String(repeating: " \u{A0}\u{2003}\u{2800}", count: 40)
    #expect(named("invoice.pdf\(spaces).exe") == "invoice.pdf .exe")
    #expect(named("invoice.exe. .") == "invoice.exe")
}

@Test func aLongNameIsCutBeforeItsEnding() {
    let long = named(String(repeating: "日本", count: 90) + ".pdf")
    #expect(long.utf8.count <= 200)
    #expect(long.hasPrefix("日本") && long.hasSuffix(".pdf"))
    let ending = AttachmentName("a." + String(repeating: "x", count: 300), contentType: "")
    #expect(ending.text.utf8.count <= 200)
}

@Test func whatItOpensAsGoesByItsEndingAndNotByTheTypeItCameWith() {
    let image = AttachmentName("holiday.png", contentType: "application/zip")
    #expect(image.kind == .png)
    let script = AttachmentName("holiday.png.command", contentType: "image/png")
    #expect(!script.kind.conforms(to: .image))
    let none = AttachmentName("README", contentType: "application/octet-stream")
    #expect((none.kind, none.kindText) == (.data, "File"))
    #expect(AttachmentName("a.qqqz", contentType: "").kindText == "QQQZ file")
}

@Test func oneWithNoNameIsCalledByItsType() {
    #expect(named(nil, "application/pdf") == "Attachment.pdf")
    #expect(named("", "image/png; name=x") == "Attachment.png")
    #expect(named(nil) == "Attachment")
    #expect(named("scan", "application/pdf") == "scan.pdf")
    #expect(AttachmentName(nil, contentType: "application/pdf").kind == .pdf)
}

@Test func aNumberGoesBeforeTheEnding() {
    let name = { (text: String) in AttachmentName(text, contentType: "") }
    #expect(name("a.tar.gz").numbered(2) == "a.tar 2.gz")
    #expect(name("README").numbered(3) == "README 3")
}

/// The Mac's own disk refuses a name with a character that Unicode doesn't have.
@Test func aNameIsOneThatTheDiskTakes() throws {
    for name in ["a\u{378}.pdf", "a\u{FFFF}.pdf", "a\u{10FFFF}.pdf"] {
        #expect(named(name) == "a_.pdf")
    }
    let marks = "e" + String(repeating: "\u{302}", count: 400)
    #expect(named(marks + ".pdf") == "ê" + String(repeating: "\u{302}", count: 10) + ".pdf")
    #expect(named(String(repeating: "\u{200D}", count: 400) + ".pdf") == "Attachment.pdf")
    for name in [marks, marks + ".pdf", "日本\u{378}" + marks + ".txt"] {
        let safe = AttachmentName(name, contentType: "")
        #expect(safe.text.utf8.count <= 200)
        for text in [safe.text, safe.numbered(2)] {
            let url = FileManager.default.temporaryDirectory.appending(path: text)
            try Data().write(to: url)
            try FileManager.default.removeItem(at: url)
        }
    }
    // The mark is of the dot, so the two are one character.
    let dotted = AttachmentName("report.\u{302}pdf", contentType: "")
    #expect(dotted.numbered(2).hasPrefix("report 2"))
}

// MARK: - How they are getting on

@MainActor
private func aReaderOnFiles() throws -> (
    Reader, Session, FakeEngine, AsyncStream<EngineEvent>.Continuation, Message
) {
    let (session, engine, events) = try aSignedInSession()
    let files = ["2", "3"].map {
        Attachment(part: $0, filename: "\($0).txt", contentType: "text/plain", size: 5)
    }
    let message = aMessage(attachments: files)
    engine.threadMessages[message.threadId] = [message]
    engine.attachmentsHeld[message.id] = ["2": Data("two".utf8), "3": Data("three".utf8)]
    let reader = Reader(session: session)
    reader.open(mailboxID: engine.mailbox.id, threadID: message.threadId)
    return (reader, session, engine, events, message)
}

@MainActor
@Test func anAttachmentIsDownloadedOnlyWhenAskedForAndIsThenHere() async throws {
    let (reader, _, engine, _, message) = try aReaderOnFiles()
    let mailbox = engine.mailbox.id
    let states = { reader.attachments.states(of: message, in: mailbox) }
    #expect(states() == ["2": .notHere(isOffline: false), "3": .notHere(isOffline: false)])
    #expect(engine.downloaded.isEmpty)
    let to = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
    defer { try? FileManager.default.removeItem(at: to) }

    let id = AttachmentID(mailboxID: mailbox, message: message, part: "2")
    try await reader.attachments.get(id, to: to)

    #expect(try Data(contentsOf: to) == Data("two".utf8))
    #expect(states() == ["2": .here, "3": .notHere(isOffline: false)])
    #expect(engine.downloaded == ["2"])
}

@MainActor
@Test func eachFailureIsSaidUntilItIsTriedAgain() async throws {
    let (reader, _, engine, _, message) = try aReaderOnFiles()
    let id = AttachmentID(mailboxID: engine.mailbox.id, message: message, part: "2")
    let to = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
    defer { try? FileManager.default.removeItem(at: to) }
    let failures: [(EngineError, AttachmentProblem)] = [
        (.Offline, .offline), (.NotFound, .gone), (.DiskFull, .diskFull),
        (.Bug(reason: "403"), .broken),
    ]
    for (error, problem) in failures {
        engine.downloadError = error
        await #expect(throws: problem) { try await reader.attachments.get(id, to: to) }
    }
    engine.downloadError = .Cancelled
    await #expect(throws: CancellationError.self) { try await reader.attachments.get(id, to: to) }

    reader.attachments.note(.cantOpen, for: id)
    let states = { reader.attachments.states(of: message, in: engine.mailbox.id) }
    #expect(states()["2"] == .failed(.cantOpen))
    engine.downloadError = nil
    try await reader.attachments.get(id, to: to)
    #expect(states()["2"] == .here)
}

@MainActor
@Test func whatIsOnItsWaySaysHowFarAndBackOnlineItCanBeHadAgain() async throws {
    let (reader, session, engine, events, message) = try aReaderOnFiles()
    let id = AttachmentID(mailboxID: engine.mailbox.id, message: message, part: "2")
    let states = { reader.attachments.states(of: message, in: engine.mailbox.id) }
    var changes = 0
    reader.attachments.onChange = { changes += 1 }
    engine.downloading = [
        AttachmentDownload(
            mailboxId: engine.mailbox.id, messageId: message.id, raw: "one", part: "2", received: 1, total: 5,
            isWaiting: true)
    ]
    events.yield(.downloadsChanged)
    await waitUntil { changes == 1 }
    #expect(states()["2"] == .downloading(received: 1, total: 5, isWaiting: true))

    engine.downloading = []
    events.yield(.status(.offline(retryAt: .now)))
    await waitUntil { if case .offline = session.status { true } else { false } }
    reader.attachments.note(.offline, for: id)
    #expect(states() == ["2": .failed(.offline), "3": .notHere(isOffline: true)])

    events.yield(.status(.idle))
    await waitUntil { states()["2"] == .notHere(isOffline: false) }
}
