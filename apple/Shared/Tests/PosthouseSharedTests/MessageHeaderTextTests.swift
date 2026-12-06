import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

private let london = TimeZone(identifier: "Europe/London")!
private let locale = Locale(identifier: "en_GB")
private var calendar: Calendar {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = london
    return calendar
}
private let sent = Date(timeIntervalSince1970: 1_796_202_842)  // Wed 2 Dec 2026, 09:14 in London
private let later = sent + 86_400 * 10

private func header(_ message: Message) -> MessageHeaderText {
    MessageHeaderText(
        message, primaryAddress: "Joel@example.com", now: later, calendar: calendar,
        locale: locale)
}

@Test func theHeaderNamesTheSenderAndEveryoneItWentTo() {
    var message = aMessage(receivedAt: sent)
    message.to = [
        Person(name: nil, address: "joel@example.com"),
        Person(name: "Charles Babbage", address: "charles@example.org"),
    ]
    message.cc = [Person(name: "", address: "mary@example.org")]

    let text = header(message)

    #expect(text.sender == "Ada Lovelace")
    #expect(text.senderAddress == "ada@example.org")
    #expect(text.to == "me, Charles Babbage")
    #expect(text.cc == "mary@example.org")
    #expect(text.date == "2 Dec 2026 at 9:14")
    #expect(text.shortDate == "02/12/2026")
}

@Test func aSenderWithNoNameIsShownByAddressAlone() {
    var message = aMessage(from: Person(name: nil, address: "ada@example.org"))
    message.cc = []
    message.to = []

    let text = header(message)

    #expect(text.sender == "ada@example.org")
    #expect(text.senderAddress == nil)
    #expect(text.to == nil)
    #expect(text.cc == nil)
}

@Test func theDateFallsBackToWhenTheMessageArrived() {
    var message = aMessage(receivedAt: sent)
    message.date = nil
    message.from = []

    let text = header(message)

    #expect(text.date == "2 Dec 2026 at 9:14")
    #expect(text.sender == "Unknown Sender")
}
