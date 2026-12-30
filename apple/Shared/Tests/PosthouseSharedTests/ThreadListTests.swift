import Foundation
import PosthouseTestSupport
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

/// As once the server has heard of a Message marked as Junk offline.
@MainActor
@Test func theSelectionFollowsItsMessageToAnotherThreadInTheView() throws {
    let (session, engine, _) = try aSignedInSession()
    let rows = (0..<3).map { _ in aRow() }
    engine.inboxRows = rows
    let inbox = engine.inboxLabel.id
    let left = rows[1].threadId
    // The newest isn't in the View, so it isn't what lists the Thread there.
    let (message, other) = (aMessage(labels: [inbox]), aMessage())
    engine.threadMessages[left] = [message, other]
    let list = ThreadList(session: session, pageSize: 2)
    var followed: [[Uuid]] = []
    list.onFollow = { followed.append([$0.labelId, $1, $2]) }
    list.select(index: 1)

    // The Thread is there still for its other Messages, but not in this View.
    let own = aRow()
    engine.threadMessages = [left: [other], own.threadId: [message]]
    engine.inboxRows = [rows[0], rows[2], own]
    list.reload()

    #expect(list.selectedThreadID == own.threadId && list.selectedIndex == 2)
    #expect(followed == [[inbox, left, own.threadId]])

    // To a Thread that this View doesn't list, it isn't followed.
    engine.threadMessages = [UUID(): [message]]
    engine.inboxRows = [rows[0], rows[2]]
    list.reload()
    #expect(list.selectedThreadID == nil && followed.count == 1)
}

@MainActor
@Test func theRowsInViewHoldStillWhenAReplyLiftsTheTopOne() throws {
    let (session, engine, _) = try aSignedInSession()
    let rows = (0..<8).map { _ in aRow() }
    engine.inboxRows = rows
    let list = ThreadList(session: session)
    // Rows 4 to 7 are in view.
    let visible = rows[4...].map(\.threadId)

    // A reply lifts row 4 to the top, and new mail arrives above it.
    let new = aRow()
    engine.inboxRows = [new, rows[4]] + rows[0..<4] + rows[5...]
    list.reload()

    // The other three each moved down by one, the new mail.
    #expect(list.shift(of: visible, from: 4) == 1)
    #expect(list.shift(of: [rows[0].threadId], from: 0) == 2)
    #expect(list.shift(of: [UUID()], from: 0) == nil)
}

@MainActor
@Test func theListFollowsAnInboxLabelThatIsReplaced() throws {
    let (session, engine, _) = try aSignedInSession()
    engine.inboxRows = [aRow()]
    let list = ThreadList(session: session)

    engine.inboxLabel = MailLabel(id: UUID(), version: 2, name: "Inbox", role: .inbox)
    list.reload()

    #expect(list.view == engine.inbox)
    #expect(list.count == 1)
}

@MainActor
@Test func aSessionWithNoMailboxStopsGettingMailOnceSynced() async throws {
    let (session, engine, events) = try aSignedInSession()
    engine.hasMailbox = false
    let list = ThreadList(session: session)
    #expect(list.isGettingMail)

    events.yield(.status(.idle))
    await waitUntil { !list.isGettingMail }
    #expect(list.count == 0)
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
@Test func aSelectionThatMovesPastTheCountWaitsForTheNextReload() throws {
    let (session, engine, _) = try aSignedInSession()
    let rows = [aRow(), aRow()]
    engine.inboxRows = rows
    let list = ThreadList(session: session)
    list.select(index: 1)

    // Mail arrives between the count and finding the selected Thread.
    engine.afterRowCount = {
        engine.afterRowCount = {}
        engine.inboxRows.insert(aRow(), at: 0)
    }
    list.reload()

    #expect(list.count == 2)
    #expect(list.selectedIndex == nil)
    #expect(list.selectedThreadID == rows[1].threadId)

    list.reload()
    #expect(list.selectedIndex == 2)
}

@MainActor
@Test func aPageThatFailsToReadIsReadAgain() throws {
    let (session, engine, _) = try aSignedInSession()
    let row = aRow()
    engine.inboxRows = [row]
    let list = ThreadList(session: session)

    engine.failNextRows = true
    #expect(list.row(at: 0) == nil)
    #expect(list.row(at: 0)?.threadId == row.threadId)
}

@MainActor
@Test func aViewsChangeNamingANewInboxIsFollowed() async throws {
    let (session, engine, events) = try aSignedInSession()
    engine.inboxRows = [aRow()]
    let list = ThreadList(session: session)

    engine.inboxLabel = MailLabel(id: UUID(), version: 2, name: "Inbox", role: .inbox)
    events.yield(.viewsChanged([engine.inbox]))

    await waitUntil { list.view == engine.inbox }
    #expect(list.count == 1)
}

@MainActor
@Test(arguments: [
    (SyncStatus.syncing, true),
    (.offline(retryAt: .now), true),
    (.connecting, false),
    (.draftsWaiting(retryAt: .now), false),
    (.upgradeRequired, false),
    (.failing(reason: "the store is broken"), false),
])
func withNoMailboxTheListGetsMailOnlyWhileItCan(status: SyncStatus, gettingMail: Bool)
    async throws
{
    let (session, engine, events) = try aSignedInSession()
    engine.hasMailbox = false
    let list = ThreadList(session: session)

    events.yield(.status(status))
    await waitUntil { session.status == status }
    await waitUntil { list.isGettingMail == gettingMail }
    #expect(list.isGettingMail == gettingMail)
}

@MainActor
@Test func aPickedViewShowsItsThreads() throws {
    let (session, engine, _) = try aSignedInSession()
    let junk = aLabel("Junk", .junk)
    engine.moreLabels = [junk]
    let junkView = MailView(mailboxId: engine.mailbox.id, labelId: junk.id)
    let row = aRow()
    engine.viewRows[junkView] = [row]
    let list = ThreadList(session: session)

    list.show(junkView)

    #expect(list.view == junkView)
    #expect(list.count == 1)
    #expect(list.row(at: 0)?.threadId == row.threadId)
}

@MainActor
@Test func anEmptyViewSaysSoByName() throws {
    let (session, engine, _) = try aSignedInSession()
    let junk = aLabel("Junk", .junk)
    engine.moreLabels = [junk]
    let list = ThreadList(session: session)
    #expect(list.emptyText == "No Mail in Inbox")

    list.show(MailView(mailboxId: engine.mailbox.id, labelId: junk.id))

    #expect(list.emptyText == "No Mail in Junk")
}

@MainActor
@Test func aPickedViewWhoseLabelGoesFallsBackToTheInbox() throws {
    let (session, engine, _) = try aSignedInSession()
    let travel = aLabel("Travel")
    engine.moreLabels = [travel]
    let list = ThreadList(session: session)
    list.show(MailView(mailboxId: engine.mailbox.id, labelId: travel.id))

    engine.moreLabels = []
    list.reload()

    #expect(list.view == engine.inbox)
}

/// The first Mailbox's Inbox would be someone else's mail.
@MainActor
@Test func aPickedViewWhoseLabelGoesStaysInItsMailbox() throws {
    let (session, engine, _) = try aSignedInSession()
    let (inbox, travel) = (aLabel("Inbox", .inbox), aLabel("Travel"))
    let second = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "support@example.com", version: 1)
    engine.moreMailboxes = [(second, [inbox, travel])]
    let list = ThreadList(session: session)
    list.show(MailView(mailboxId: second.id, labelId: travel.id))

    engine.moreMailboxes = [(second, [inbox])]
    list.reload()
    #expect(list.view == MailView(mailboxId: second.id, labelId: inbox.id))
    // It is still that one as mail comes to the first.
    list.reload()
    #expect(list.view?.mailboxId == second.id)

    engine.moreMailboxes = []
    list.reload()
    #expect(list.view == engine.inbox)
}

/// As when the User is given one that was made before their own.
@MainActor
@Test func aMailboxThatComesDoesntTakeThePlaceOfTheOneOnShow() async throws {
    let (session, engine, events) = try aSignedInSession()
    let list = ThreadList(session: session)
    var reads = 0
    list.onReload = { reads += 1 }

    let second = SecondMailbox()
    second.join(engine)
    engine.listsFirstLast = true
    events.yield(.viewsChanged([engine.inbox, second.view(of: second.inbox)]))

    await waitUntil { reads == 1 }
    #expect(list.view == engine.inbox)
    #expect(list.primaryAddress == "joel@example.com")
}

@MainActor
@Test func aPickedLabelThatASyncRemovesFallsBackToTheInboxAndSaysSo() async throws {
    let (session, engine, events) = try aSignedInSession()
    let travel = aLabel("Travel")
    engine.moreLabels = [travel]
    let list = ThreadList(session: session)
    list.show(MailView(mailboxId: engine.mailbox.id, labelId: travel.id))
    var viewChanges = 0
    list.onViewChange = { viewChanges += 1 }

    engine.moreLabels = []
    events.yield(.status(.idle))

    await waitUntil { list.view == engine.inbox }
    #expect(viewChanges == 1)
}

@MainActor
@Test func aLabelRenamedOnASyncIsShownByItsNewName() async throws {
    let (session, engine, events) = try aSignedInSession()
    events.yield(.status(.idle))
    await waitUntil { session.status == .idle }
    let travel = aLabel("Travel")
    engine.moreLabels = [travel]
    let list = ThreadList(session: session)
    list.show(MailView(mailboxId: engine.mailbox.id, labelId: travel.id))

    // A sync that only renames a Label changes no View, and its two
    // statuses can arrive before the list hears either.
    engine.moreLabels = [MailLabel(id: travel.id, version: 2, name: "Trips", role: nil)]
    events.yield(.status(.syncing))
    events.yield(.status(.idle))

    await waitUntil { list.emptyText == "No Mail in Trips" }
    #expect(list.emptyText == "No Mail in Trips")
}

@MainActor
@Test func aFailedLabelReadKeepsThePickedView() throws {
    let (session, engine, _) = try aSignedInSession()
    let travel = aLabel("Travel")
    engine.moreLabels = [travel]
    let travelView = MailView(mailboxId: engine.mailbox.id, labelId: travel.id)
    let list = ThreadList(session: session)
    list.show(travelView)

    engine.failNextLabels = true
    list.reload()
    list.reload()

    #expect(list.view == travelView)
}

/// Sync writes between the reload that found the selected Thread and the read of its row.
@MainActor
@Test func theSelectedRowIsNeverAnotherThreads() async throws {
    let (session, engine, events) = try aSignedInSession()
    func row() -> Row {
        Row(
            threadId: UUID(), sortedAt: .now, receivedAt: .now, subject: "Hello", snippet: "",
            people: [], messageCount: 1, unread: true, starred: false)
    }
    let selected = row()
    engine.inboxRows = [selected]
    let list = ThreadList(session: session)
    list.select(index: 0)
    #expect(list.selectedRow == selected)
    var reloads = 0
    list.onReload = {
        reloads += 1
        if reloads == 1 { engine.inboxRows = [row(), selected] }
    }

    events.yield(.viewsChanged([engine.inbox]))
    await waitUntil { reloads == 1 }
    #expect(list.selectedThreadID == selected.threadId)
    #expect(list.selectedRow == nil)

    // The change that moved it brings another reload.
    events.yield(.viewsChanged([engine.inbox]))
    await waitUntil { reloads == 2 }
    #expect(list.selectedRow == selected)
}
