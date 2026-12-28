import Foundation
import PosthouseTestSupport
import Testing

@testable import PosthouseShared

@MainActor
@Test func eachMailboxListsItsSystemLabelsInOrderThenItsLabelsAToZ() throws {
    let (session, engine, _) = try aSignedInSession()
    engine.moreLabels = [
        aLabel("Receipts"), aLabel("Trash", .trash), aLabel("bills"), aLabel("Junk", .junk),
        aLabel("Travel"), aLabel("Sent", .sent), aLabel("Drafts", .drafts),
        aLabel("Archive", .archive),
    ]

    let sidebar = Sidebar(session: session)

    #expect(sidebar.sections.map(\.title) == ["joel@example.com"])
    #expect(
        sidebar.sections[0].labels.map(\.name) == [
            "Inbox", "Archive", "Sent", "Drafts", "Junk", "Trash", "bills", "Receipts", "Travel",
        ])
}

@MainActor
@Test func aMailboxWithNoPrimaryAddressIsCalledMailbox() throws {
    let (session, engine, _) = try aSignedInSession()
    let other = Mailbox(id: UUID(), workspaceId: UUID(), primaryAddress: nil, version: 1)
    engine.moreMailboxes = [(other, [aLabel("Inbox", .inbox)])]

    let sidebar = Sidebar(session: session)

    #expect(sidebar.sections.map(\.title) == ["joel@example.com", "Mailbox"])
    #expect(
        sidebar.sections[1].view(of: sidebar.sections[1].labels[0].label!).mailboxId == other.id)
}

@MainActor
@Test func theSidebarReadsAgainWhenASyncEnds() async throws {
    let (session, engine, events) = try aSignedInSession()
    let sidebar = Sidebar(session: session)
    var reloads = 0
    sidebar.onReload = { reloads += 1 }

    engine.moreLabels = [aLabel("Travel")]
    events.yield(.status(.syncing))
    events.yield(.status(.idle))

    await waitUntil { sidebar.sections.first?.labels.count == 2 }
    #expect(reloads == 1)
}

/// As when the server's migration makes a Label the person had named Archive the System label.
@MainActor
@Test func aLabelThatBecomesTheArchiveTakesItsPlaceAndCanBeArchivedTo() async throws {
    let (session, engine, events) = try aSignedInSession()
    let inbox = engine.inboxLabel.id
    let message = aMessage(labels: [inbox])
    engine.threadMessages[message.threadId] = [message]
    var own = aLabel("ARCHIVE")
    engine.moreLabels = [aLabel("Sent", .sent), aLabel("Accounts"), own]
    let sidebar = Sidebar(session: session)
    var names: [String]? { sidebar.sections.first?.labels.map(\.name) }
    var canArchive: Bool {
        session.actions.canMove(.archive, mailboxID: engine.mailbox.id, threadID: message.threadId)
    }
    #expect(names == ["Inbox", "Sent", "Accounts", "ARCHIVE"])
    #expect(!canArchive)

    (own.name, own.role) = ("Archive", .archive)
    engine.moreLabels[2] = own
    events.yield(.status(.idle))

    await waitUntil { names == ["Inbox", "Archive", "Sent", "Accounts"] }
    #expect(names == ["Inbox", "Archive", "Sent", "Accounts"])
    #expect(canArchive)
}

@MainActor
@Test func aMailboxThatComesOrGoesWhileTheAppRunsDoesSoInTheSidebar() async throws {
    let (session, engine, events) = try aSignedInSession()
    let sidebar = Sidebar(session: session)
    var titles: [String] { sidebar.sections.map(\.title) }
    let second = SecondMailbox()

    // Each Mailbox has a Label of this name, and they are two Labels.
    engine.moreLabels = [aLabel("Work")]
    second.join(engine, more: [aLabel("Work")])
    events.yield(.status(.idle))
    await waitUntil { titles == ["joel@example.com", "hello@posthouse.example"] }
    let work = sidebar.sections.map { section in
        section.labels.last.flatMap(\.label).map(section.view(of:))
    }
    #expect(work.map { $0?.mailboxId } == [engine.mailbox.id, second.mailbox.id])
    #expect(work[0]?.labelId != work[1]?.labelId)

    engine.moreMailboxes = []
    events.yield(.viewsChanged([second.view(of: second.inbox)]))
    await waitUntil { titles == ["joel@example.com"] }
}
