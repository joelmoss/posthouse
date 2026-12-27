import Foundation
import Observation

/// The Threads of a View, as the Thread list shows them: the one picked in the sidebar, or the
/// first Mailbox's Inbox.
///
/// It reads rows from the engine a page at a time, as the list asks for them, and reloads when the
/// engine says its View changed. The selection follows its Thread's ID through each reload, or the
/// Message it lists the Thread for, once the server has moved that to another.
@MainActor
public final class ThreadList {
    /// The View shown, once the store holds a Mailbox and its Inbox.
    public private(set) var view: MailView?
    /// The shown View's Label's name.
    public private(set) var labelName: String?
    /// What the shown View's Label is, if it is a System label.
    public private(set) var labelRole: LabelRole?
    /// The shown Mailbox's primary address, which rows leave out.
    public private(set) var primaryAddress: String?
    /// How many Threads the View holds.
    public private(set) var count = 0
    /// The Mailbox's first sync hasn't finished, so the View isn't complete,
    /// or no Mailbox has arrived while the engine is still syncing.
    public private(set) var isGettingMail = true
    public private(set) var selectedThreadID: Uuid?
    /// Where the selected Thread is now, after the last reload.
    public private(set) var selectedIndex: Int?
    /// The Message that puts the selected Thread in the View.
    private var selectedMessageID: Uuid?
    /// Called after a reload that found the selected Thread's Message in another Thread, which is
    /// selected in its place, before `onReload`.
    public var onFollow: ((_ view: MailView, _ from: Uuid, _ to: Uuid) -> Void)?
    /// Called after each reload, for the table to reload too.
    public var onReload: (() -> Void)?
    /// Called after a reload that changed the View, as when a picked one's
    /// Label goes, for the sidebar to select the one shown.
    public var onViewChange: (() -> Void)?

    private let session: Session
    /// The View picked in the sidebar, shown while its Label is there.
    private var picked: MailView?
    private let pageSize: Int
    /// Pages read since the last reload, by page number.
    private var pages: [Int: [Row]] = [:]
    /// Never more pages than this are kept.
    private let maxPages = 10
    private var seenViewsChange: Int

    public init(session: Session, pageSize: Int = 100) {
        self.session = session
        self.pageSize = pageSize
        seenViewsChange = session.viewsChange.serial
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

    /// The selected Thread's row, or nil if a sync has moved it since the last reload. The change
    /// that moved it brings another.
    public var selectedRow: Row? {
        guard let row = selectedIndex.flatMap(row(at:)), row.threadId == selectedThreadID else {
            return nil
        }
        return row
    }

    /// The draft that the selected Thread is in Drafts for, or nil in any other View. Not one that
    /// waits to be sent, which can only be read.
    public var selectedDraftID: Uuid? {
        labelRole == .drafts && selectedRow?.isSending != true ? selectedMessageID : nil
    }

    /// Selects the Thread at `index`, or nothing.
    public func select(index: Int?) {
        let selected = index.flatMap { self.row(at: $0) }
        selectedIndex = selected == nil ? nil : index
        selectedThreadID = selected?.threadId
        noteSelectedMessage()
    }

    private func noteSelectedMessage() {
        selectedMessageID = view.flatMap { view in
            selectedThreadID.flatMap { id in
                engineRead { try $0.listedMessage(view: view, threadId: id) } ?? nil
            }
        }
    }

    /// The Thread to show in place of this one of the View's, if it is the one selected, has left
    /// the View, and the next reload will select another that its Message has gone to.
    public func successor(of threadID: Uuid, in view: MailView) -> Uuid? {
        guard view == self.view, threadID == selectedThreadID, index(of: threadID) == nil else {
            return nil
        }
        return followed()?.to
    }

    /// The Thread that the selected one's Message is in now, if the server has moved it to another
    /// that the View lists, and where that is.
    private func followed() -> (from: Uuid, to: Uuid, index: Int)? {
        guard let mailboxID = view?.mailboxId, let from = selectedThreadID, let selectedMessageID,
            let to = engineRead({ try $0.thread(of: selectedMessageID, in: mailboxID) }) ?? nil,
            to != from, let index = index(of: to)
        else { return nil }
        return (from, to, index)
    }

    /// The row nearest a Thread's whose own Thread isn't `leaving`: the first below it, or else the
    /// first above. Nil if there is none.
    public func neighbour(of threadID: Uuid, leaving: (Uuid) -> Bool) -> Int? {
        let selected = threadID == selectedThreadID ? selectedIndex : nil
        guard let index = selected ?? index(of: threadID) else { return nil }
        func stays(_ index: Int) -> Bool { row(at: index).map { !leaving($0.threadId) } ?? false }
        let below = (index + 1)..<max(index + 1, count)
        return below.first(where: stays) ?? (0..<min(index, count)).last(where: stays)
    }

    /// Where the Thread is in the View, or nil once it has left it.
    public func index(of threadID: Uuid) -> Int? {
        guard let view else { return nil }
        return engineRead { try $0.threadIndex(view: view, threadId: threadID) }
            .flatMap { $0.map(Int.init) }
    }

    /// How many rows the Threads that were in view, from `firstIndex` down,
    /// have moved by: the move most of them share, so one Thread lifted to
    /// the top by a reply doesn't count. Nil when none of them is left.
    public func shift(of visible: [Uuid], from firstIndex: Int) -> Int? {
        var moves: [Int: Int] = [:]
        var order: [Int] = []
        for (offset, threadID) in visible.enumerated() {
            guard let index = index(of: threadID) else { continue }
            let move = index - (firstIndex + offset)
            if moves[move] == nil { order.append(move) }
            moves[move, default: 0] += 1
        }
        // On a tie, the move of the Thread nearest the top wins.
        var most: Int?
        for move in order where most.map({ moves[move]! > moves[$0]! }) ?? true {
            most = move
        }
        return most
    }

    /// What the list says when the View is empty, such as "No Mail in Junk".
    public var emptyText: String {
        if labelRole == .drafts { return "No Drafts" }
        return labelName.map { "No Mail in \($0)" } ?? "No Mail"
    }

    /// Shows a View picked in the sidebar.
    public func show(_ view: MailView) {
        picked = view
        reload()
    }

    /// Reads the View again, and finds the selected Thread in it.
    public func reload() {
        reload(after: view)
    }

    /// Reloads, telling `onViewChange` if the View is no longer `shown`.
    private func reload(after shown: MailView?) {
        resolve()
        pages = [:]
        count = view.flatMap { view in engineRead { Int(try $0.rowCount(view: view)) } } ?? 0
        let viewChanged = view != shown
        if viewChanged {
            selectedThreadID = nil
        }
        var index = selectedThreadID.flatMap(index(of:))
        let followed = index == nil ? followed() : nil
        if let followed { (selectedThreadID, index) = (followed.to, followed.index) }
        if index == nil { selectedThreadID = nil }
        noteSelectedMessage()
        // Sync can write between the count and that read, leaving the
        // Thread past the count. The change it made brings another reload,
        // which selects it again.
        selectedIndex = index.flatMap { $0 < count ? $0 : nil }
        if let followed, let view { onFollow?(view, followed.from, followed.to) }
        onReload?()
        if viewChanged { onViewChange?() }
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

        if missedOne || namesThisView {
            reload()
        } else {
            // A first sync can end, a Mailbox arrive, or a Label be renamed
            // or removed, without changing any View, and statuses can arrive
            // faster than this hears them, so each change looks again. A
            // change to another View may be to a new Inbox, which replaced
            // this one.
            let shown = view
            let before = (view, labelName, primaryAddress, isGettingMail)
            resolve()
            if (view, labelName, primaryAddress, isGettingMail) != before {
                reload(after: shown)
            }
        }
    }

    // MARK: - Reading

    /// Finds the picked View, or its Mailbox's Inbox once its Label has gone,
    /// or the first Mailbox's once that has too, and whether its Mailbox's
    /// first sync is done.
    /// It looks each time, so a Mailbox or Label that is replaced is
    /// followed.
    /// A read that fails changes nothing, so a store that is busy for a
    /// moment doesn't lose the picked View.
    private func resolve() {
        var failed = false
        func read<T>(_ body: (Engine) throws -> [T]) -> [T] {
            guard let read = engineRead(body) else {
                failed = true
                return []
            }
            return read
        }
        let mailboxes = read { try $0.mailboxes() }
        func labels(of mailbox: Mailbox) -> [MailLabel] {
            read { try $0.labels(mailboxId: mailbox.id) }
        }
        let pickedLabel: (Mailbox, MailLabel)? = picked.flatMap { picked in
            mailboxes.first { $0.id == picked.mailboxId }.flatMap { mailbox in
                labels(of: mailbox).first { $0.id == picked.labelId }.map { (mailbox, $0) }
            }
        }
        let shown: (Mailbox, MailLabel)? =
            pickedLabel
            ?? (mailboxes.first { $0.id == picked?.mailboxId } ?? mailboxes.first).flatMap {
                mailbox in labels(of: mailbox).first { $0.role == .inbox }.map { (mailbox, $0) }
            }
        guard !failed, session.engine != nil else { return }
        if pickedLabel == nil, let picked {
            // It stays in that Mailbox.
            let inbox = shown.flatMap { $0.0.id == picked.mailboxId ? $0.1.id : nil }
            self.picked = inbox.map { MailView(mailboxId: picked.mailboxId, labelId: $0) }
        }
        let mailbox = shown?.0 ?? mailboxes.first
        view = shown.map { MailView(mailboxId: $0.0.id, labelId: $0.1.id) }
        labelName = shown?.1.name
        labelRole = shown?.1.role
        primaryAddress = mailbox?.primaryAddress
        if let mailbox {
            isGettingMail = engineRead { try $0.firstSyncDone(mailboxId: mailbox.id) } != true
        } else {
            // A pass that ends with no Mailbox means there is none to get,
            // and one the engine can't finish won't bring one.
            switch session.status {
            case .syncing, .offline: isGettingMail = true
            case .idle, .draftsWaiting, .upgradeRequired, .failing: isGettingMail = false
            }
        }
    }

    /// Reads the page and keeps it, dropping far pages once there are many.
    private func load(_ page: Int) -> [Row] {
        guard let view else { return [] }
        // A page that failed to read isn't kept, so it is read again.
        guard
            let rows = engineRead({
                try $0.rows(
                    view: view, offset: UInt32(page * pageSize), limit: UInt32(pageSize))
            })
        else { return [] }
        if pages.count >= maxPages {
            pages = pages.filter { abs($0.key - page) <= 2 }
        }
        pages[page] = rows
        return rows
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
