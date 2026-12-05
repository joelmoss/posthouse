import Foundation
import Observation

/// The Threads of the first Mailbox's Inbox, as the Thread list shows them.
///
/// It reads rows from the engine a page at a time, as the list asks for
/// them, and reloads when the engine says its View changed. The selection
/// follows its Thread's ID through each reload.
@MainActor
public final class ThreadList {
    /// The View shown, once the store holds a Mailbox and its Inbox.
    public private(set) var view: MailView?
    /// The shown Mailbox's primary address, which rows leave out.
    public private(set) var primaryAddress: String?
    /// How many Threads the View holds.
    public private(set) var count = 0
    /// The Mailbox's first sync hasn't finished, so the View isn't complete.
    public private(set) var isGettingMail = true
    public private(set) var selectedThreadID: Uuid?
    /// Where the selected Thread is now, after the last reload.
    public private(set) var selectedIndex: Int?
    /// Called after each reload, for the table to reload too.
    public var onReload: (() -> Void)?

    private let session: Session
    private let pageSize: Int
    /// Pages read since the last reload, by page number.
    private var pages: [Int: [Row]] = [:]
    /// Never more pages than this are kept.
    private let maxPages = 10
    private var seenViewsChange: Int
    private var seenStatus: SyncStatus

    public init(session: Session, pageSize: Int = 100) {
        self.session = session
        self.pageSize = pageSize
        seenViewsChange = session.viewsChange.serial
        seenStatus = session.status
        reload()
        observe()
    }

    /// The Thread at `index`, or nil while the View is shorter than
    /// `count` says, as between a count and a read.
    public func row(at index: Int) -> Row? {
        guard index >= 0, index < count else { return nil }
        let page = index / pageSize
        let rows = pages[page] ?? load(page)
        let offset = index - page * pageSize
        return offset < rows.count ? rows[offset] : nil
    }

    /// Selects the Thread at `index`, or nothing.
    public func select(index: Int?) {
        let row = index.flatMap { row(at: $0) }
        selectedIndex = row == nil ? nil : index
        selectedThreadID = row?.threadId
    }

    /// Where the Thread is in the View, looking first near `near`, where it
    /// was, then at the top, where new mail lifts it, then everywhere.
    public func index(of threadID: Uuid, near: Int) -> Int? {
        guard count > 0 else { return nil }
        let last = (count - 1) / pageSize
        let nearPage = min(max(near, 0) / pageSize, last)
        let likely = [nearPage, nearPage - 1, nearPage + 1, 0].filter { (0...last).contains($0) }
        var searched = Set<Int>()
        for page in likely + Array(0...last) where searched.insert(page).inserted {
            // Only the likely pages are kept, so a long search doesn't fill
            // memory with pages no one shows.
            let rows = pages[page] ?? (likely.contains(page) ? load(page) : read(page))
            if let offset = rows.firstIndex(where: { $0.threadId == threadID }) {
                return page * pageSize + offset
            }
        }
        return nil
    }

    /// Reads the View again, and finds the selected Thread in it.
    public func reload() {
        resolve()
        pages = [:]
        count = view.flatMap { view in engineRead { Int(try $0.rowCount(view: view)) } } ?? 0
        if let selectedThreadID {
            selectedIndex = index(of: selectedThreadID, near: selectedIndex ?? 0)
            if selectedIndex == nil { self.selectedThreadID = nil }
        }
        onReload?()
    }

    // MARK: - Hearing the engine

    private func observe() {
        withObservationTracking {
            _ = session.viewsChange
            _ = session.status
        } onChange: { [weak self] in
            Task { @MainActor in self?.sessionChanged() }
        }
    }

    private func sessionChanged() {
        defer { observe() }
        let change = session.viewsChange
        // Changes can arrive faster than this hears them: when one was
        // missed, it may have named this View.
        let missedOne = change.serial > seenViewsChange + 1
        let namesThisView =
            change.serial > seenViewsChange && (view.map(change.views.contains) ?? true)
        seenViewsChange = change.serial
        let statusChanged = session.status != seenStatus
        seenStatus = session.status

        if missedOne || namesThisView {
            reload()
        } else if statusChanged {
            // A first sync can end, or a Mailbox arrive, without changing
            // any View, so each status looks again.
            let before = (view, primaryAddress, isGettingMail)
            resolve()
            if (view, primaryAddress, isGettingMail) != before { reload() }
        }
    }

    // MARK: - Reading

    /// Finds the first Mailbox's Inbox, and whether its first sync is done.
    private func resolve() {
        let mailboxes = engineRead { try $0.mailboxes() } ?? []
        if let view, !mailboxes.contains(where: { $0.id == view.mailboxId }) {
            self.view = nil
        }
        if view == nil, let first = mailboxes.first,
            let inbox = engineRead({ try $0.labels(mailboxId: first.id) })?
                .first(where: { $0.role == .inbox })
        {
            view = MailView(mailboxId: first.id, labelId: inbox.id)
        }
        let mailbox = mailboxes.first { $0.id == view?.mailboxId }
        primaryAddress = mailbox?.primaryAddress
        isGettingMail =
            mailbox.flatMap { mailbox in engineRead { try $0.firstSyncDone(mailboxId: mailbox.id) } }
            != true
    }

    /// Reads the page and keeps it, dropping far pages once there are many.
    private func load(_ page: Int) -> [Row] {
        let rows = read(page)
        if pages.count >= maxPages {
            pages = pages.filter { abs($0.key - page) <= 2 }
        }
        pages[page] = rows
        return rows
    }

    private func read(_ page: Int) -> [Row] {
        guard let view else { return [] }
        return engineRead {
            try $0.rows(
                view: view, offset: UInt32(page * pageSize), limit: UInt32(pageSize))
        } ?? []
    }

    /// Runs a read, reporting a failure. Signed out, the engine has gone and
    /// the window with it, so that isn't one.
    private func engineRead<T>(_ body: (Engine) throws -> T) -> T? {
        guard let engine = session.engine else { return nil }
        do {
            return try body(engine)
        } catch EngineError.SignedOut {
            return nil
        } catch {
            session.report(.error, "couldn't read the Thread list: \(error)")
            return nil
        }
    }
}
