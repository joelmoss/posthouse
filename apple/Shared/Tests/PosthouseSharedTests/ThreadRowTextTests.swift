import Foundation
import Testing

import PosthouseShared

// 14:02 in London on Saturday 5 December 2026.
private let now = Date(timeIntervalSince1970: 1_796_479_320)

private func text(
    _ row: Row, primaryAddress: String? = "joel@example.com"
) -> ThreadRowText {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = TimeZone(identifier: "Europe/London")!
    return ThreadRowText(
        row, primaryAddress: primaryAddress, now: now, calendar: calendar,
        locale: Locale(identifier: "en_GB"))
}

@Test func aRowNamesEveryoneButTheMailboxsOwnAddress() {
    let row = aRow(people: [
        Person(name: "Joel Moss", address: "Joel@Example.com"),
        Person(name: "Ada Lovelace", address: "ada@example.org"),
        Person(name: nil, address: "grace@example.net"),
    ])

    #expect(text(row).people == "Ada Lovelace, grace@example.net")
}

@Test func aRowWithNoOneElseSaysMe() {
    let row = aRow(people: [Person(name: "Joel Moss", address: "joel@example.com")])

    #expect(text(row).people == "me")
    // In Drafts that would be odd, and so would saying it is to nobody: it may be to its writer, or
    // to someone in Bcc.
    let draft = ThreadRowText(row, primaryAddress: "joel@example.com", isInDrafts: true)
    #expect(draft.people == "Draft")
}

@Test func aRowCountsItsMessagesOnlyWhenThereIsMoreThanOne() {
    #expect(text(aRow(messageCount: 1)).count == nil)
    #expect(text(aRow(messageCount: 3)).count == "3")
}

@Test func aRowDatesTodaysMailByTimeThisWeeksByWeekdayAndOlderByDate() {
    let hour: TimeInterval = 3600
    #expect(text(aRow(sortedAt: now - 2 * hour)).date == "12:02")
    #expect(text(aRow(sortedAt: now - 24 * hour)).date == "Friday")
    #expect(text(aRow(sortedAt: now - 6 * 24 * hour)).date == "Sunday")
    #expect(text(aRow(sortedAt: now - 7 * 24 * hour)).date == "28/11/2026")
}

@Test func aRowCarriesItsSubjectSnippetAndUnread() {
    let row = text(aRow(subject: "Lunch?", snippet: "Are you free on…", unread: true))

    #expect(row.subject == "Lunch?")
    #expect(row.snippet == "Are you free on…")
    #expect(row.unread)
    #expect(text(aRow(subject: "")).subject == "No Subject")
}

func aRow(
    threadID: UUID = UUID(),
    sortedAt: Date = now,
    subject: String = "Hello",
    snippet: String = "",
    people: [Person] = [Person(name: "Ada Lovelace", address: "ada@example.org")],
    messageCount: Int64 = 1,
    unread: Bool = false
) -> Row {
    Row(
        threadId: threadID, sortedAt: sortedAt, receivedAt: sortedAt, subject: subject,
        snippet: snippet, people: people, messageCount: messageCount, unread: unread, starred: false)
}
