import Foundation
import Sentry
import Testing

@testable import PosthouseShared

// The SDK's options: crashes and handled errors only, and nothing that could
// carry text from the screen, a URL or who the User is.

@Test func theReleaseNamesThePlatformVersionAndBuild() {
    let options = ErrorReports.options(.init(dsn: nil, app: anApp, environment: "production"))

    #expect(options.releaseName == "mac@1.2.0+34")
    #expect(options.environment == "production")
}

@Test func withNoDSNNothingIsSent() {
    let options = ErrorReports.options(.init(dsn: nil, app: anApp, environment: "production"))

    #expect(!options.enabled)
}

@Test func onlyCrashesAndHandledErrorsAreOn() {
    let options = ErrorReports.options(
        .init(dsn: "https://key@o1.ingest.sentry.io/1", app: anApp, environment: "production"))

    #expect(options.enabled)
    #expect(options.enableCrashHandler)
    #if os(macOS)
        #expect(options.enableUncaughtNSExceptionReporting)
    #endif
    // Nothing about the User, the screen, the network or the Mac's memory.
    #expect(!options.sendDefaultPii)
    #expect(!options.enableMemoryIntrospection)
    #expect(!options.enableAutoBreadcrumbTracking)
    #expect(!options.enableNetworkBreadcrumbs)
    #expect(!options.enableCaptureFailedRequests)
    #expect(!options.enableNetworkTracking)
    #expect(!options.enablePropagateTraceparent)
    #expect(options.beforeCaptureScreenshot?(Event()) == false)
    #expect(options.beforeCaptureViewHierarchy?(Event()) == false)
    // No sessions, hangs, tracing, profiling, logs or metrics.
    #expect(!options.enableAutoSessionTracking)
    #expect(!options.enableAppHangTracking)
    #expect(!options.enableWatchdogTerminationTracking)
    #expect(!options.isTracingEnabled)
    #expect(!options.enableAutoPerformanceTracing)
    #expect(!options.enableFileIOTracing)
    #expect(!options.enableCoreDataTracing)
    #expect(!options.enableDataSwizzling)
    #expect(!options.enableFileManagerSwizzling)
    #expect(options.configureProfiling == nil)
    #expect(!options.enableLogs)
    #expect(!options.enableMetrics)
    #expect(!options.enableMetricKit)
    #expect(!options.sendClientReports)
    #expect(!options.enableSpotlight)
    // A log line's stack is the report closure's, which says nothing.
    #expect(!options.attachStacktrace)
}

private let anApp = AppVersion(platform: .mac, version: "1.2.0", build: "34")
