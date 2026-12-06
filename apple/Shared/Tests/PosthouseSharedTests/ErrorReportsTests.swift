import Foundation
import Sentry
import Testing

@testable import PosthouseShared

// The report path through the real SDK: an error from the engine becomes an
// event, with the warnings before it as breadcrumbs, and the event that would
// leave this Mac carries nothing else. The DSN is made up and every event is
// kept here, never sent. The SDK is one per process, so these run one at a
// time.

@Suite(.serialized) @MainActor struct ErrorReportsTests {
    @Test func anEngineErrorArrivesAsAnEventWithTheWarningsBeforeItAsBreadcrumbs() async throws {
        let sent = startRecording()
        defer { SentrySDK.close() }

        ErrorReports.report(.warn, "changes expired; resyncing mailbox_id=4f0e since=12")
        ErrorReports.report(.info, "sync done")
        ErrorReports.report(
            .warn, "live connection lost; reconnecting ended=https://posthouse.email/v1/live?t=1")
        ErrorReports.report(.error, "sync failed reason=couldn't deliver to joel@example.com")
        await waitUntil { !sent.events.isEmpty }

        let event = try #require(sent.events.first)
        #expect(event.level == .error)
        #expect(event.releaseName == "mac@1.2.0+34")
        #expect(event.message?.formatted == "sync failed reason=couldn't deliver to [address]")
        #expect(event.fingerprint == ["sync failed"])
        #expect(
            event.breadcrumbs?.map(\.message) == [
                "changes expired; resyncing mailbox_id=4f0e since=12",
                "live connection lost; reconnecting ended=[url]",
            ])
        #expect(event.breadcrumbs?.allSatisfy { $0.level == .warning } == true)
    }

    @Test func anEventCarriesNoUserScreenOrPlaceDetails() async throws {
        let sent = startRecording()
        defer { SentrySDK.close() }
        // As the SDK, or a later change, might set them.
        SentrySDK.configureScope { scope in
            let user = User(userId: "4f0e")
            user.email = "joel@example.com"
            user.ipAddress = "203.0.113.7"
            scope.setUser(user)
            scope.setTag(value: "joel@example.com", key: "from")
            scope.setExtra(value: "Subject: hello", key: "subject")
            scope.setContext(value: ["name": "Joel's MacBook"], key: "screen")
        }
        SentrySDK.addBreadcrumb(
            {
                let crumb = Breadcrumb(level: .info, category: "ui.click")
                crumb.message = "Reply to Joel"
                return crumb
            }())

        ErrorReports.report(.error, "couldn't open /Users/joel/Library/engine.db")
        await waitUntil { !sent.events.isEmpty }

        let event = try #require(sent.events.first)
        #expect(event.message?.formatted == "couldn't open /Users/[user]/Library/engine.db")
        #expect(event.user == nil)
        #expect(event.request == nil)
        #expect(event.serverName == nil)
        #expect(event.tags?.isEmpty ?? true)
        #expect(event.extra?.isEmpty ?? true)
        #expect(event.breadcrumbs?.isEmpty ?? true)
        #expect(Set((event.context ?? [:]).keys).isSubset(of: ["os", "device", "app"]))
        #expect(event.context?["device"]?["name"] == nil)
        #expect(event.threads == nil)
        let images = event.debugMeta?.compactMap(\.codeFile) ?? []
        #expect(images.allSatisfy { !$0.contains("/Users/") || $0.contains("/Users/[user]/") })
    }

    @Test func whatACrashSaidIsRemovedButNotWhatKindItWas() {
        let event = Event(level: .fatal)
        let thrown = Exception(
            value: "*** -[NSArray objectAtIndex:]: index 3 Subject: hello", type: "NSRangeException"
        )
        // With no `handled` flag, as an exception may come: still removed.
        thrown.mechanism = Mechanism(type: "nsexception")
        let signal = Exception(value: "Exception 1, Code 1, Subcode 8", type: "EXC_BAD_ACCESS")
        signal.mechanism = Mechanism(type: "mach")
        signal.mechanism?.handled = false
        // Runtime text in place of the codes, which no pattern knows.
        let trap = Exception(
            value: "Reader.swift:9: Unexpectedly found joel", type: "EXC_BREAKPOINT")
        trap.mechanism = Mechanism(type: "mach")
        trap.mechanism?.handled = false
        event.exceptions = [thrown, signal, trap]

        let scrubbed = ErrorReports.scrub(event)

        #expect(
            scrubbed.exceptions?.map(\.type) == [
                "NSRangeException", "EXC_BAD_ACCESS", "EXC_BREAKPOINT",
            ])
        #expect(
            scrubbed.exceptions?.map(\.value) == [
                "[message removed]", "Exception 1, Code 1, Subcode 8", "[message removed]",
            ])
    }

    /// The SDK's scope still holds an event's breadcrumbs, and other threads
    /// read them: scrubbing leaves them as they were.
    @Test func scrubbingLeavesTheScopesBreadcrumbsAlone() {
        let breadcrumb = Breadcrumb(level: .warning, category: ErrorReports.breadcrumbCategory)
        breadcrumb.message = "from joel@example.com"
        breadcrumb.data = ["kept": "here"]
        let event = Event(level: .error)
        event.breadcrumbs = [breadcrumb]

        let scrubbed = ErrorReports.scrub(event)

        #expect(scrubbed.breadcrumbs?.map(\.message) == ["from [address]"])
        #expect(scrubbed.breadcrumbs?.first !== breadcrumb)
        #expect(breadcrumb.message == "from joel@example.com")
        #expect(breadcrumb.data?["kept"] as? String == "here")
    }
}

/// The events the SDK would send, after scrubbing. The SDK may scrub on
/// another thread.
private final class Sent: @unchecked Sendable {
    private let lock = NSLock()
    private var kept: [Event] = []
    var events: [Event] { lock.withLock { kept } }
    func keep(_ event: Event) { lock.withLock { kept.append(event) } }
}

/// Starts the SDK as the app does, with a made-up DSN and no crash handler,
/// keeping each scrubbed event instead of sending it.
@MainActor
private func startRecording() -> Sent {
    let sent = Sent()
    let options = ErrorReports.options(
        .init(
            dsn: "https://key@o1.ingest.sentry.io/1",
            app: AppVersion(platform: .mac, version: "1.2.0", build: "34"),
            environment: "test"))
    options.enableCrashHandler = false
    options.cacheDirectoryPath =
        FileManager.default.temporaryDirectory
        .appending(path: UUID().uuidString).path
    let scrub = options.beforeSend
    options.beforeSend = { event in
        let scrubbed = scrub?(event)
        scrubbed.map(sent.keep)
        return nil
    }
    SentrySDK.start(options: options)
    return sent
}
