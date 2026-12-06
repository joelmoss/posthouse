import Testing

@testable import PosthouseShared

// What a report's text may say, as the server's (crates/server/src/report.rs):
// these inputs and outputs are its tests', so the two can't drift.

@Test func redactReplacesEmailAddresses() {
    #expect(
        ErrorReports.redact(
            "couldn't deliver to <Joel.Moss+x@mail.example.com>, or bob@example.org")
            == "couldn't deliver to <[address]>, or [address]")
}

@Test func redactReplacesAddressesWithLettersBeyondASCII() {
    #expect(
        ErrorReports.redact("couldn't deliver to josé@exämple.de, or 用户@例子.广告")
            == "couldn't deliver to [address], or [address]")
}

@Test func redactReplacesOurTokens() {
    let access = "pha_" + String(repeating: "A", count: 43)
    let refresh = "phr_" + String(repeating: "b", count: 40) + "-_9"
    let session = "phs_" + String(repeating: "c", count: 43)
    #expect(
        ErrorReports.redact("tokens \(access), \(refresh) and session=\(session).")
            == "tokens [token], [token] and session=[token].")
}

@Test func redactReplacesURLsAndIPAddresses() {
    #expect(
        ErrorReports.redact(
            "Error performing PUT https://s3.example.com/posthouse/ws/ab12?x=1 "
                + "from 203.0.113.7: the blocklist answered 127.255.255.254")
            == "Error performing PUT [url] from [ip]: the blocklist answered 127.255.255.254")
}

@Test func redactRemovesWhatAPanicSaid() {
    #expect(
        ErrorReports.redact("task 12 panicked with message \"inside 'é' of `Subject: hello`\"")
            == "task 12 panicked [message removed]")
}

// The Mac's own: a path in a home folder names its owner.

@Test func redactRemovesTheHomeFolderOwnersName() {
    #expect(
        ErrorReports.redact("couldn't open /Users/joel.moss/Library/Containers/x/engine.db")
            == "couldn't open /Users/[user]/Library/Containers/x/engine.db")
}

// Errors are grouped by what happened, not by the IDs that vary.

@Test func aLogLinesHeadlineIsItsMessageWithoutItsFields() {
    #expect(
        ErrorReports.headline(of: "mailbox sync failed mailbox_id=4f0e failure=Offline")
            == "mailbox sync failed")
    #expect(ErrorReports.headline(of: "sync failed; waiting") == "sync failed; waiting")
}

// A Swift crash's message, as a crash report carries it, can quote anything,
// as a panic's can.

@Test func redactRemovesWhatASwiftCrashSaid() {
    #expect(
        ErrorReports.redact("Posthouse/Reader.swift:12: Fatal error: no body for joel")
            == "Posthouse/Reader.swift:12: Fatal error: [message removed]")
    #expect(
        ErrorReports.redact("Session.swift:9: Precondition failed: Subject: hello\n")
            == "Session.swift:9: Precondition failed: [message removed]")
}

// An engine panic reaches Swift as `rustPanic("…")`, without "panicked".

@Test func redactRemovesWhatAnEnginePanicSaid() {
    #expect(
        ErrorReports.redact(
            #"couldn't read a Thread: rustPanic("byte index 5 is inside 'é' of `Subject: hello`")"#)
            == "couldn't read a Thread: rustPanic([message removed])")
}

@Test func redactKeepsLoopbackAsTheServerDoes() {
    #expect(ErrorReports.redact("answered 127.1.2.3.4") == "answered 127.1.2.3.4")
    #expect(ErrorReports.redact("from 10.0.0.1.") == "from [ip].")
}

@Test func anErrorFromSwiftIsGroupedByWhatFailed() {
    #expect(
        ErrorReports.headline(of: #"couldn't read a Thread: Bug(reason: "no thread 0192")"#)
            == "couldn't read a Thread")
    #expect(
        ErrorReports.headline(of: "sync failed reason=couldn't deliver: offline")
            == "sync failed")
}
