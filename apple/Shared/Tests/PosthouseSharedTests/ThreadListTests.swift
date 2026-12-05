import Foundation
import Testing

@testable import PosthouseShared

@MainActor
@Test func theSelectionFollowsItsThreadAsNewMailMovesIt() throws {
    let (session, engine, _) = try aSignedInSession()
    let rows = (0..<5).map { _ in aRow() }
    engine.inboxRows = rows
    // Pages of two, so finding the Thread again reads more than one.
    let list = ThreadList(session: session, pageSize: 2)
    list.select(index: 3)

    // A reply lifts the selected Thread to the top, under new mail.
    let new = aRow()
    engine.inboxRows = [new, rows[3], rows[0], rows[1], rows[2], rows[4]]
    list.reload()

    #expect(list.count == 6)
    #expect(list.selectedIndex == 1)
    #expect(list.row(at: 1)?.threadId == rows[3].threadId)
    #expect(list.row(at: 5)?.threadId == rows[4].threadId)
}

@MainActor
@Test func aThreadThatLeavesTheViewIsNoLongerSelected() throws {
    let (session, engine, _) = try aSignedInSession()
    let rows = (0..<3).map { _ in aRow() }
    engine.inboxRows = rows
    let list = ThreadList(session: session, pageSize: 2)
    list.select(index: 1)

    engine.inboxRows = [rows[0], rows[2]]
    list.reload()

    #expect(list.selectedIndex == nil)
    #expect(list.selectedThreadID == nil)
}

@MainActor
@Test func theListSaysItIsGettingMailUntilTheFirstSyncIsDone() async throws {
    let (session, engine, events) = try aSignedInSession()
    engine.firstSyncDone = false
    let list = ThreadList(session: session)
    #expect(list.isGettingMail)

    // An empty Inbox changes no View, so the status must clear it.
    engine.firstSyncDone = true
    events.yield(.status(.idle))
    await waitUntil { !list.isGettingMail }
}

@MainActor
@Test func viewsChangedReachesTheList() async throws {
    let (session, engine, events) = try aSignedInSession()
    engine.inboxRows = [aRow()]
    let list = ThreadList(session: session)
    var reloads = 0
    list.onReload = { reloads += 1 }

    engine.inboxRows.insert(aRow(), at: 0)
    events.yield(.viewsChanged([engine.inbox]))

    await waitUntil { list.count == 2 }
    #expect(reloads == 1)
}

@MainActor
private func aSignedInSession() throws -> (
    Session, FakeEngine, AsyncStream<EngineEvent>.Continuation
) {
    let engines = FakeEngines()
    let session = aSession(
        keychain: TokenKeychain(accessGroup: "TEAMID.group", items: FakeSecItems()),
        engines: engines)
    try session.signIn(with: aPair())
    let opened = try #require(engines.opened)
    return (session, opened.engine, opened.events)
}
