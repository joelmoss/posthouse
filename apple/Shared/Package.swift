// swift-tools-version: 6.2
// Code shared by the Mac and iPhone apps: the engine wrapper and models, the
// reader setup, composer logic, and settings screens. The compiled Rust engine
// joins it as an XCFramework, which bin/build-bridge builds with the Swift
// bindings in Sources/PosthouseEngine. Run it before building this package.
import PackageDescription

let package = Package(
    name: "PosthouseShared",
    platforms: [.macOS(.v26), .iOS(.v26)],
    products: [
        .library(name: "PosthouseShared", targets: ["PosthouseShared"]),
        // Fakes for tests, here and in the Mac app's test target.
        .library(name: "PosthouseTestSupport", targets: ["PosthouseTestSupport"]),
    ],
    dependencies: [
        // Crash and error reports (docs/architecture.md, "Sentry").
        .package(url: "https://github.com/getsentry/sentry-cocoa", exact: "9.36.1")
    ],
    targets: [
        .target(
            name: "PosthouseShared",
            dependencies: [
                "PosthouseEngine",
                .product(name: "Sentry", package: "sentry-cocoa"),
            ]
        ),
        // The Swift bindings UniFFI generates, over the engine's C module.
        .target(
            name: "PosthouseEngine",
            dependencies: ["PosthouseEngineFFI"],
            linkerSettings: [
                // What the Rust library needs, from rustc's
                // --print native-static-libs.
                .linkedFramework("Security"),
                .linkedFramework("CoreFoundation"),
                .linkedLibrary("iconv"),
            ]
        ),
        .binaryTarget(name: "PosthouseEngineFFI", path: "PosthouseEngine.xcframework"),
        .target(
            name: "PosthouseTestSupport",
            dependencies: ["PosthouseShared"],
            path: "TestSupport"
        ),
        .testTarget(
            name: "PosthouseSharedTests",
            dependencies: ["PosthouseShared", "PosthouseTestSupport"]
        ),
    ]
)
