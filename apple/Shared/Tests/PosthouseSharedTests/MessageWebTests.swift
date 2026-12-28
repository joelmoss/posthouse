import AppKit
import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

@Test func aPartURLNamesItsMessageAndPart() throws {
    let id = UUID()
    let url = try #require(URL(string: "posthouse-part://\(id.uuidString.lowercased())/1.2"))

    #expect(PartURL(url) == PartURL(messageID: id, part: "1.2"))
}

@Test func onlyAPartURLWithAMessageAndAPartNumberReads() {
    let id = UUID().uuidString
    for text in [
        "https://\(id)/1.2", "posthouse-part://not-an-id/1", "posthouse-part://\(id)/",
        "posthouse-part://\(id)/1/2", "posthouse-part://\(id)/../1",
    ] {
        #expect(PartURL(URL(string: text)!) == nil, "\(text)")
    }
}

@Test func webLinksOpenInTheBrowserAndOthersDoNothing() {
    func action(_ text: String) -> LinkAction { LinkAction(URL(string: text)!) }

    #expect(
        action("https://example.org/a?b") == .openInBrowser(URL(string: "https://example.org/a?b")!)
    )
    #expect(action("HTTP://example.org") == .openInBrowser(URL(string: "HTTP://example.org")!))
    // mailto: waits for the composer, in M2.
    #expect(action("mailto:ada@example.org") == .ignore)
    #expect(action("tel:+441234") == .ignore)
    #expect(action("file:///etc/passwd") == .ignore)
    #expect(action("posthouse-part://x/1") == .ignore)
}

@MainActor
@Test func thePartSchemeServesOnlyItsOwnMessagesParts() async throws {
    let (_, engine, _) = try aSignedInSession()
    let message = UUID()
    let other = UUID()
    let png = Part(contentType: "image/png", charset: nil, bytes: Data([0x89, 0x50]))
    engine.parts[message] = ["1.2": png]
    engine.parts[other] = ["1.2": png]
    let handler = PartSchemeHandler(
        mailboxID: engine.mailbox.id, messageID: message, engine: engine)

    let own = FakeSchemeTask("posthouse-part://\(message.uuidString)/1.2")
    let others = FakeSchemeTask("posthouse-part://\(other.uuidString)/1.2")
    let missing = FakeSchemeTask("posthouse-part://\(message.uuidString)/3")
    for task in [own, others, missing] { handler.serve(task) }
    await waitUntil { [own, others, missing].allSatisfy(\.isDone) }

    #expect(own.response?.mimeType == "image/png")
    #expect(own.data == Data([0x89, 0x50]))
    #expect(own.finished)
    #expect(others.failed && others.data.isEmpty)
    #expect(missing.failed)
}

@MainActor
@Test func aStoppedPartIsNeverAnswered() async throws {
    let (_, engine, _) = try aSignedInSession()
    let message = UUID()
    engine.parts[message] = ["1": Part(contentType: "image/gif", charset: nil, bytes: Data([1]))]
    let handler = PartSchemeHandler(
        mailboxID: engine.mailbox.id, messageID: message, engine: engine)
    let task = FakeSchemeTask("posthouse-part://\(message.uuidString)/1")

    handler.serve(task)
    handler.stop(task)
    for _ in 0..<20 { await Task.yield() }

    #expect(!task.isDone)
}

@MainActor
@Test func aBodysPartImageLoadsThroughTheEngineAndItsHeightIsMeasured() async throws {
    let (_, engine, _) = try aSignedInSession()
    let message = UUID()
    // A 2×3 PNG.
    let png = try #require(
        Data(
            base64Encoded:
                "iVBORw0KGgoAAAANSUhEUgAAAAIAAAADCAIAAAA2iEnWAAAAEElEQVR4nGP4z8AARBDqPwA88wX7VZ0X5wAAAABJRU5ErkJggg=="
        ))
    engine.parts[message] = ["2": Part(contentType: "image/png", charset: nil, bytes: png)]
    let view = MessageWebView(
        mailboxID: engine.mailbox.id, messageID: message, engine: engine, openURL: { _ in })
    view.frame = CGRect(x: 0, y: 0, width: 400, height: 50)
    var heights: [CGFloat] = []
    view.onHeightChange = { heights.append($0) }

    view.show(
        """
        <!DOCTYPE html><html><head>\
        <meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src posthouse-part: data:; style-src 'unsafe-inline'">\
        </head><body><img src="posthouse-part://\(message.uuidString.lowercased())/2" width="2" height="300"></body></html>
        """)
    await waitUntil { !heights.isEmpty }

    let width = try await view.callAsyncJavaScript(
        "return document.images[0].naturalWidth", contentWorld: .defaultClient)
    #expect((width as? NSNumber)?.intValue == 2)
    // The image, between the default style's 16px margins.
    #expect(heights.last.map { $0 >= 300 && $0 < 400 } == true)
}

@MainActor
@Test func theBodyNeverNavigatesAway() async throws {
    let (_, engine, _) = try aSignedInSession()
    let view = MessageWebView(
        mailboxID: engine.mailbox.id, messageID: UUID(), engine: engine, openURL: { _ in })
    view.frame = CGRect(x: 0, y: 0, width: 400, height: 50)
    var measured = false
    view.onHeightChange = { _ in measured = true }
    view.show("<!DOCTYPE html><html><body><p>Hello</p></body></html>")
    await waitUntil { measured }

    view.load(URLRequest(url: URL(string: "https://example.org/")!))
    try await Task.sleep(for: .milliseconds(300))

    #expect(view.url?.absoluteString == "about:blank")
    let text = try await view.callAsyncJavaScript(
        "return document.body.innerText", contentWorld: .defaultClient)
    #expect((text as? String)?.contains("Hello") == true)
}

@MainActor
@Test func aClickedWebLinkGoesToTheBrowserAndMailtoDoesNothing() async throws {
    let (_, engine, _) = try aSignedInSession()
    var opened: [URL] = []
    let view = MessageWebView(
        mailboxID: engine.mailbox.id, messageID: UUID(), engine: engine,
        openURL: { opened.append($0) })
    view.frame = CGRect(x: 0, y: 0, width: 400, height: 50)
    var measured = false
    view.onHeightChange = { _ in measured = true }
    view.show(
        """
        <!DOCTYPE html><html><body>\
        <a id="web" href="https://example.org/report" target="_blank">report</a>\
        <a id="mail" href="mailto:ada@example.org">Ada</a></body></html>
        """)
    await waitUntil { measured }

    for id in ["mail", "web"] {
        _ = try await view.callAsyncJavaScript(
            "document.getElementById('\(id)').click()", contentWorld: .defaultClient)
    }
    await waitUntil { !opened.isEmpty }
    try await Task.sleep(for: .milliseconds(200))

    #expect(opened == [URL(string: "https://example.org/report")!])
    #expect(view.url?.absoluteString == "about:blank")
}

// MARK: - The message a draft quotes

/// A click there is as likely meant for the text.
@MainActor
@Test func aLinkInAQuoteDoesNothing() async throws {
    let (_, engine, _) = try aSignedInSession()
    let view = MessageWebView(quotedBy: UUID(), in: engine.mailbox.id, engine: engine)
    view.frame = CGRect(x: 0, y: 0, width: 400, height: 50)
    view.show("<!DOCTYPE html><html><body><a id='a' href='https://example.org/'>a</a></body></html>")
    await waitUntil { view.contentHeight != nil }

    _ = try await view.callAsyncJavaScript(
        "document.getElementById('a').click()", contentWorld: .defaultClient)
    try await Task.sleep(for: .milliseconds(200))

    #expect(view.url?.absoluteString == "about:blank")
}

@MainActor
@Test func aQuotesPicturesAreServedAsTheDraftsOwn() async throws {
    let (_, engine, _) = try aSignedInSession()
    let draft = UUID()
    let png = try #require(
        Data(
            base64Encoded:
                "iVBORw0KGgoAAAANSUhEUgAAAAIAAAADCAIAAAA2iEnWAAAAEElEQVR4nGP4z8AARBDqPwA88wX7VZ0X5wAAAABJRU5ErkJggg=="
        ))
    engine.parts[draft] = ["1": Part(contentType: "image/png", charset: nil, bytes: png)]
    let view = MessageWebView(quotedBy: draft, in: engine.mailbox.id, engine: engine)
    view.frame = CGRect(x: 0, y: 0, width: 400, height: 50)
    view.show(
        """
        <!DOCTYPE html><html><body>\
        <img src="posthouse-part://\(draft.uuidString.lowercased())/1" height="300"></body></html>
        """)
    await waitUntil { view.contentHeight != nil }

    let width = try await view.callAsyncJavaScript(
        "return document.images[0].naturalWidth", contentWorld: .defaultClient)
    #expect((width as? NSNumber)?.intValue == 2)
}

@MainActor
@Test(arguments: [("", true), ("<div></div>", true), ("<p>Hi</p>", false)])
func aBodyWithNothingInItSaysSo(body: String, isEmpty: Bool) async throws {
    let (_, engine, _) = try aSignedInSession()
    let view = MessageWebView(quotedBy: UUID(), in: engine.mailbox.id, engine: engine)
    view.frame = CGRect(x: 0, y: 0, width: 400, height: 50)
    view.show("<!DOCTYPE html><html><body>\(body)</body></html>")
    await waitUntil { view.contentHeight != nil }
    #expect(view.isEmpty == isEmpty)
}

/// WebKit offers these on a link or a picture, and in a quote they would do nothing.
@MainActor
@Test func aQuotesMenuOnlyOffersWhatWorks() throws {
    let (_, engine, _) = try aSignedInSession()
    let mailbox = engine.mailbox.id
    func offered(by view: MessageWebView) throws -> [String] {
        let menu = NSMenu()
        for name in ["OpenLink", "OpenLinkInNewWindow", "DownloadLinkedFile", "CopyLink", "Reload"] {
            menu.addItem(withTitle: name, action: nil, keyEquivalent: "").identifier =
                .init("WKMenuItemIdentifier\(name)")
        }
        let click = try #require(
            NSEvent.mouseEvent(
                with: .rightMouseDown, location: .zero, modifierFlags: [], timestamp: 0,
                windowNumber: 0, context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        view.willOpenMenu(menu, with: click)
        return menu.items.map(\.title)
    }
    #expect(
        try offered(by: MessageWebView(quotedBy: UUID(), in: mailbox, engine: engine))
            == ["CopyLink"])
    let read = MessageWebView(
        mailboxID: mailbox, messageID: UUID(), engine: engine, openURL: { _ in })
    #expect(try offered(by: read).contains("OpenLink"))
}
