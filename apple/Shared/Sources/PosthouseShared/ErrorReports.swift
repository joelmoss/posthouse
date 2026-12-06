import Foundation
import Sentry

/// Crash and error reports, to the app's own Sentry project
/// (docs/architecture.md, "Sentry"): crashes, and the errors the app and the
/// engine report, with the engine's warnings before them as breadcrumbs.
/// Nothing else: no sessions, hangs, tracing, screenshots, network
/// breadcrumbs or user context. Every event is [`scrub`]bed before it
/// leaves, as the server's are.
public enum ErrorReports {
    public struct Settings: Sendable {
        /// The app's Sentry project, from its Info.plist. With none, nothing
        /// is sent.
        public var dsn: String?
        public var app: AppVersion
        /// `production`, or `development` for Debug builds.
        public var environment: String

        public init(dsn: String?, app: AppVersion, environment: String) {
            self.dsn = dsn
            self.app = app
            self.environment = environment
        }
    }

    /// Starts the SDK. Call it once, on the main thread, before anything can
    /// report.
    @MainActor
    public static func start(_ settings: Settings) {
        SentrySDK.start(options: options(settings))
    }

    // MARK: - Options

    static func options(_ settings: Settings) -> Options {
        let options = Options()
        options.dsn = settings.dsn
        options.enabled = settings.dsn != nil
        options.releaseName = release(settings.app)
        options.environment = settings.environment

        // Crashes, and the events `report` sends.
        options.enableCrashHandler = true
        #if os(macOS)
            // An uncaught exception, which AppKit would log and carry on
            // past in a state no one can trust, now quits the app and is
            // reported: the SDK sets NSApplicationCrashOnExceptions.
            options.enableUncaughtNSExceptionReporting = true
        #endif
        // A crash report may never hold memory near its registers, which
        // can be mail.
        options.enableMemoryIntrospection = false
        // A log line's stack is the report closure's, which says nothing, and
        // a crash has its own.
        options.attachStacktrace = false

        // Nothing about the User, the screen or the network.
        options.sendDefaultPii = false
        options.enableAutoBreadcrumbTracking = false
        options.enableNetworkBreadcrumbs = false
        options.enableCaptureFailedRequests = false
        options.enableNetworkTracking = false
        options.enablePropagateTraceparent = false
        options.tracePropagationTargets = []
        options.beforeCaptureScreenshot = { _ in false }
        options.beforeCaptureViewHierarchy = { _ in false }

        // No sessions, hangs, tracing, profiling, logs or metrics.
        options.enableAutoSessionTracking = false
        options.enableAppHangTracking = false
        options.enableWatchdogTerminationTracking = false
        options.tracesSampleRate = nil
        options.enableAutoPerformanceTracing = false
        options.enableFileIOTracing = false
        options.enableCoreDataTracing = false
        options.enableDataSwizzling = false
        options.enableFileManagerSwizzling = false
        options.enableLogs = false
        options.enableMetrics = false
        options.enableMetricKit = false
        options.sendClientReports = false
        options.enableSpotlight = false

        options.beforeBreadcrumb = { breadcrumb in
            breadcrumb.category == breadcrumbCategory ? breadcrumb : nil
        }
        options.beforeSend = { event in scrub(event) }
        return options
    }

    /// `mac@<version>+<build>`.
    static func release(_ app: AppVersion) -> String {
        let platform =
            switch app.platform {
            case .mac: "mac"
            case .ios: "ios"
            }
        return "\(platform)@\(app.version)+\(app.build)"
    }

    /// The category of the breadcrumbs `report` leaves; the SDK's own are
    /// dropped.
    static let breadcrumbCategory = "log"

    // MARK: - Reporting

    /// Sends what the app and the engine report: an error as an event,
    /// grouped by its headline, and a warning as a breadcrumb, which goes
    /// with the next event. Anything quieter stays on this Mac.
    public static func report(_ level: LogLevel, _ message: String) {
        switch level {
        case .error:
            let event = Event(level: .error)
            event.message = SentryMessage(formatted: redact(message))
            event.fingerprint = [redact(headline(of: message))]
            SentrySDK.capture(event: event)
        case .warn:
            let breadcrumb = Breadcrumb(level: .warning, category: breadcrumbCategory)
            breadcrumb.message = redact(message)
            SentrySDK.addBreadcrumb(breadcrumb)
        case .info, .debug, .trace:
            break
        }
    }

    // MARK: - Scrubbing

    /// The contexts an event may carry: the SDK's facts about the app, the
    /// Mac's model and macOS. Not its locale, time zone or trace.
    static let contexts: Set<String> = ["app", "device", "os"]

    /// An event as it may leave this Mac, as the server's: no user, request,
    /// tags, extras or machine name, only `report`'s breadcrumbs, and every
    /// text that could quote mail or name someone redacted. What an uncaught
    /// exception said is removed outright: it can quote anything. A crash's
    /// signal and code stay.
    static func scrub(_ event: Event) -> Event {
        event.user = nil
        event.request = nil
        event.serverName = nil
        event.tags = nil
        event.extra = nil
        event.error = nil
        event.context = event.context?.filter { contexts.contains($0.key) }
        event.context?["device"]?["name"] = nil
        event.message = event.message.map { SentryMessage(formatted: redact($0.formatted)) }
        // Copies: the scope still holds its breadcrumbs, and other threads
        // read them.
        event.breadcrumbs = event.breadcrumbs?
            .filter { $0.category == breadcrumbCategory }
            .map { breadcrumb in
                let copy = Breadcrumb(level: breadcrumb.level, category: breadcrumb.category)
                copy.timestamp = breadcrumb.timestamp
                copy.message = breadcrumb.message.map(redact)
                return copy
            }
        for exception in event.exceptions ?? [] {
            // Fails closed: unless an exception is known to be handled, what
            // it said is removed, and a thrown one's always is.
            let thrown = ["nsexception", "cpp_exception"].contains(exception.mechanism?.type)
            let handled = exception.mechanism?.handled?.boolValue == true
            exception.value = exception.value.map { value in
                (thrown || !handled) && !isCrashCode(value) ? "[message removed]" : redact(value)
            }
            exception.mechanism?.desc = exception.mechanism?.desc.map(redact)
            exception.mechanism?.data = nil
            scrub(exception.stacktrace)
        }
        // Paths of the app's own binaries can be in a home folder.
        for image in event.debugMeta ?? [] {
            image.codeFile = image.codeFile.map(redact)
        }
        for thread in event.threads ?? [] {
            thread.name = thread.name.map(redact)
            scrub(thread.stacktrace)
        }
        scrub(event.stacktrace)
        return event
    }

    /// A crash's codes, as the SDK writes them when the crash left no text.
    private static func isCrashCode(_ value: String) -> Bool {
        value.wholeMatch(of: /Exception \d+, Code \d+, Subcode \d+/) != nil
    }

    private static func scrub(_ stacktrace: SentryStacktrace?) {
        for frame in stacktrace?.frames ?? [] {
            frame.package = frame.package.map(redact)
            frame.fileName = frame.fileName.map(redact)
            frame.vars = nil
        }
    }

    // MARK: - Text

    /// Error text as it may leave this Mac, as the server's
    /// (crates/server/src/report.rs, `redact`): what a panic or a Swift crash
    /// said is removed, and anything shaped like a URL, one of our tokens, an email
    /// address or an IP address is replaced. Loopback addresses stay. A path
    /// in a home folder loses its owner's name.
    static func redact(_ text: String) -> String {
        var text = text
        for (pattern, replacement) in rules {
            text = pattern.stringByReplacingMatches(
                in: text, range: NSRange(text.startIndex..., in: text),
                withTemplate: replacement)
        }
        return redactIPs(text)
    }

    /// Replaces each IPv4 address but loopback, as the server does: an
    /// address is found first, then kept if it starts `127.`.
    private static func redactIPs(_ text: String) -> String {
        text.replacing(/\b(?:\d{1,3}\.){3}\d{1,3}\b/) { found in
            found.output.hasPrefix("127.") ? String(found.output) : "[ip]"
        }
    }

    /// Each pattern and what replaces it, in order: a URL before the address
    /// it may hold, and a home folder before the rest of its path. IP
    /// addresses come after, in `redactIPs`.
    nonisolated(unsafe) private static let rules: [(NSRegularExpression, String)] = [
        // What a panic said, which can quote anything it was handling.
        (#"(?s)panicked.*"#, "panicked [message removed]"),
        // What an engine panic said, as the bindings throw it.
        (#"(?s)rustPanic\(.*"#, "rustPanic([message removed])"),
        // What a Swift crash said, as a crash report carries it.
        (#"(?s)\b(Fatal error|Precondition failed|Assertion failed): .*"#, "$1: [message removed]"),
        (#"\b[A-Za-z][A-Za-z0-9+.-]*://\S+"#, "[url]"),
        // Our access, refresh and Website session tokens.
        (#"\bph[ars]_[A-Za-z0-9_-]+"#, "[token]"),
        (#"[^\s@<>"'(),;:\[\]]+@[^\s@<>"'(),;:\[\]]+\.[^\s@<>"'(),;:\[\]]+"#, "[address]"),
        (#"/Users/[^/\s]+"#, "/Users/[user]"),
    ].map { pattern, replacement in
        // The patterns are literals, tested above.
        (try! NSRegularExpression(pattern: pattern), replacement)
    }

    /// What a log line says happened, without what follows it: the
    /// `name=value` fields the engine adds, or the error the app adds after
    /// `: `, which carry IDs. Errors are grouped by it.
    static func headline(of message: String) -> String {
        guard
            let rest = message.range(
                of: #" [A-Za-z_][A-Za-z0-9_.]*=|: "#, options: .regularExpression)
        else { return message }
        return String(message[..<rest.lowerBound])
    }
}
