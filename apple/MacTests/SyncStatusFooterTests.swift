import AppKit
import PosthouseShared
import PosthouseTestSupport
import SwiftUI
import Testing

@MainActor
@Test func theFootersLineFitsBesideTheButtonAtTheSidebarsNarrowest() async throws {
    _ = NSApplication.shared
    let (session, _, events) = try aSignedInSession()
    let sidebar = SidebarViewController(session: session, list: ThreadList(session: session))
    let view = backdrop(sidebar.view, NSSize(width: 180, height: 480), .aqua)
    view.layoutSubtreeIfNeeded()
    let shown = sidebar.view.subviews.compactMap { $0 as? NSHostingView<SyncStatusFooter> }
    let room = try #require(shown.first).frame.width

    let retryAt = Date.now + 600
    for status in [
        SyncStatus.syncing, .connecting, .offline(retryAt: retryAt),
        .draftsWaiting(retryAt: retryAt), .upgradeRequired, .failing(reason: ""), .idle,
    ] {
        events.yield(.status(status))
        try await until { session.status == status }
        let whole = NSHostingView(rootView: SyncStatusFooter(session: session))
        #expect(whole.intrinsicContentSize.width <= room, "\(status.label)")
    }
}
