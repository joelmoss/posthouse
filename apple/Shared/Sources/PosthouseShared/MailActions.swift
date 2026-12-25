import Foundation
import SwiftUI

/// A Flag the person sets and clears.
public enum MarkedFlag: Sendable, Equatable {
    case read, starred

    var flag: Flag {
        switch self {
        case .read: .read
        case .starred: .starred
        }
    }

    /// The Messages of a Thread, oldest first, that setting or clearing the Flag on it is for.
    ///
    /// A Thread shows as unread or Starred when any of its Messages is. So marking it as read, or
    /// taking its star off, is for all of them. Marking it as unread, or starring it, is for the
    /// newest alone.
    func targets(in thread: [Message], set: Bool) -> [Uuid] {
        switch (self, set) {
        case (.read, true), (.starred, false): thread.map(\.id)
        case (.read, false), (.starred, true): thread.suffix(1).map(\.id)
        }
    }

    /// What the command that sets or clears it is called.
    public func title(set: Bool) -> String {
        switch (self, set) {
        case (.read, true): "Mark as Read"
        case (.read, false): "Mark as Unread"
        case (.starred, true): "Star"
        case (.starred, false): "Remove Star"
        }
    }

    /// What VoiceOver says once it has been.
    func outcome(set: Bool) -> String {
        switch (self, set) {
        case (.read, true): "Marked as read"
        case (.read, false): "Marked as unread"
        case (.starred, true): "Starred"
        case (.starred, false): "Star removed"
        }
    }
}

enum VoiceOver {
    /// Says a line. A quiet one waits for what is being read.
    static func say(_ line: String, quietly: Bool) {
        var line = AttributedString(line)
        line.accessibilitySpeechAnnouncementPriority = quietly ? .low : .high
        AccessibilityNotification.Announcement(line).post()
    }
}

/// What the person does to mail, handed to the engine one change at a time, in order. Each manual
/// one can be undone, and VoiceOver says what each did.
@MainActor
public final class MailActions {
    /// Called when a change the person asked for couldn't be kept, so it won't happen.
    public var onFailure: (() -> Void)?
    /// Says a line through VoiceOver. A quiet one waits for what is being read.
    var announce: (_ line: String, _ quietly: Bool) -> Void = VoiceOver.say

    private weak var session: Session?
    /// The last change asked for, and whether it was kept. The next waits for it.
    private var last: Task<Bool, Never>?
    /// The Threads whose archive has been asked for and not yet made, nor failed. The store still
    /// has them in the Inbox.
    private var archiving: Set<Uuid> = []

    init(session: Session) {
        self.session = session
    }

    /// Sets or clears a Flag on a Thread, or switches it when `set` is nil. It can be undone.
    public func mark(
        _ flag: MarkedFlag, set: Bool?, mailboxID: Uuid, threadID: Uuid, undo: UndoManager?
    ) {
        enqueue(byPerson: true) { actions, engine in
            // Read once the changes before this one show.
            let thread = try engine.thread(mailboxId: mailboxID, threadId: threadID)
            let set = set ?? !thread.shows(flag)
            let change = Change(
                mailboxID: mailboxID,
                what: .flag(flag, set: set, messageIDs: flag.targets(in: thread, set: set)))
            let changed = try await actions.make(change, engine: engine, quietly: false)
            if let undo, !changed.isEmpty {
                actions.offer(toUndo: changed, called: flag.title(set: set), in: undo)
            }
        }
    }

    /// Whether the Thread can be archived: it is in the Inbox, and its Mailbox has an Archive. One
    /// on a server from before there was an Archive has none.
    public func canArchive(mailboxID: Uuid, threadID: Uuid) -> Bool {
        guard !archiving.contains(threadID), let engine = session?.engine,
            let (inbox, _) = try? engine.inboxAndArchive(of: mailboxID),
            let labels = try? engine.threadLabels(mailboxId: mailboxID, threadId: threadID)
        else { return false }
        return labels.contains(inbox)
    }

    /// Whether the Thread is out of the Inbox, or about to be, though a list may show it there
    /// until it reloads. One that can't be read counts as staying.
    public func isLeavingInbox(mailboxID: Uuid, threadID: Uuid) -> Bool {
        if archiving.contains(threadID) { return true }
        guard let engine = session?.engine,
            let (inbox, _) = try? engine.inboxAndArchive(of: mailboxID),
            let labels = try? engine.threadLabels(mailboxId: mailboxID, threadId: threadID)
        else { return false }
        return !labels.contains(inbox)
    }

    /// Archives a Thread: takes Inbox off the Messages that carry it, and adds Archive. Undoing it
    /// puts back the Labels that each of them had.
    public func archive(mailboxID: Uuid, threadID: Uuid, undo: UndoManager?) {
        enqueue(byPerson: true, archiving: threadID) { actions, engine in
            guard let (inbox, archive) = try engine.inboxAndArchive(of: mailboxID) else { return }
            // Read once the changes before this one show.
            let thread = try engine.thread(mailboxId: mailboxID, threadId: threadID)
            let inInbox = thread.filter { $0.labels.contains(inbox) }.map(\.id)
            let change = Change(
                mailboxID: mailboxID,
                what: .labels(
                    [LabelChange(messageIds: inInbox, add: [archive], remove: [inbox])],
                    threadID: threadID, archives: true))
            let changed = try await actions.make(change, engine: engine, quietly: false)
            if let undo, !changed.isEmpty {
                actions.offer(toUndo: changed, called: "Archive", in: undo)
            }
        }
    }

    /// Marks a Message as read because its body was on screen, and says whether that was kept.
    /// There is nothing to undo.
    func markRead(mailboxID: Uuid, messageID: Uuid) async -> Bool {
        let kept = enqueue(byPerson: false) { actions, engine in
            let change = Change(
                mailboxID: mailboxID, what: .flag(.read, set: true, messageIDs: [messageID]))
            _ = try await actions.make(change, engine: engine, quietly: true)
        }
        return await kept?.value ?? false
    }

    /// Returns once every change taken is kept, those taken meanwhile included.
    public func finish() async {
        while let waited = last {
            _ = await waited.value
            if last == waited { last = nil }
        }
    }

    private struct Change {
        enum What {
            case flag(MarkedFlag, set: Bool, messageIDs: [Uuid])
            /// Archiving the Thread, or putting back what that changed.
            case labels([LabelChange], threadID: Uuid, archives: Bool)
        }
        var mailboxID: Uuid
        var what: What

        var isEmpty: Bool {
            switch what {
            case .flag(_, _, let messageIDs): messageIDs.isEmpty
            case .labels(let changes, _, _): changes.isEmpty
            }
        }

        /// The Thread it archives, if it does.
        var archiving: Uuid? {
            if case .labels(_, let threadID, archives: true) = what { return threadID }
            return nil
        }

        /// What VoiceOver says once it has been made.
        var outcome: String {
            switch what {
            case .flag(let flag, let set, _): flag.outcome(set: set)
            case .labels(_, _, let archives): archives ? "Archived" : "Moved back to Inbox"
            }
        }

        var opposite: Change {
            var opposite = self
            switch what {
            case .flag(let flag, let set, let messageIDs):
                opposite.what = .flag(flag, set: !set, messageIDs: messageIDs)
            case .labels(let changes, let threadID, let archives):
                opposite.what = .labels(
                    changes.map {
                        LabelChange(messageIds: $0.messageIds, add: $0.remove, remove: $0.add)
                    }, threadID: threadID, archives: !archives)
            }
            return opposite
        }
    }

    /// Takes a change, to be made once those before it have been. Nil if none can be taken now.
    /// `threadID` is the Thread it archives, if it does.
    @discardableResult
    private func enqueue(
        byPerson: Bool, archiving threadID: Uuid? = nil,
        _ work: @escaping @MainActor (MailActions, Engine) async throws -> Void
    ) -> Task<Bool, Never>? {
        guard session?.takesChanges == true else { return nil }
        if let threadID { archiving.insert(threadID) }
        let task = Task { [last] in
            _ = await last?.value
            // Once the work is done, the store says where the Thread is.
            @MainActor func settle() {
                if let threadID { archiving.remove(threadID) }
            }
            guard let session else { return false }
            guard let engine = session.engine else {
                settle()
                if byPerson { session.changeMissed() }
                return false
            }
            do {
                defer { settle() }
                try await work(self, engine)
                return true
            } catch EngineError.SignedOut {
                if byPerson { session.changeMissed() }
            } catch EngineError.NotFound {
                // The Mailbox has gone, and what it was for with it.
            } catch {
                session.report(.error, "couldn't keep a change: \(error)")
                if byPerson { onFailure?() }
            }
            return false
        }
        last = task
        return task
    }

    /// Makes the change, and returns it with only the Messages it changed.
    private func make(_ change: Change, engine: Engine, quietly: Bool) async throws -> Change {
        var changed = change
        switch change.what {
        case .flag(let flag, let set, let messageIDs):
            let changedIDs = try await engine.setFlag(
                mailboxId: change.mailboxID, messageIds: messageIDs, flag: flag.flag, set: set)
            changed.what = .flag(flag, set: set, messageIDs: changedIDs)
        case .labels(let changes, let threadID, let archives):
            let done = try await engine.changeLabels(
                mailboxId: change.mailboxID, changes: changes)
            changed.what = .labels(done, threadID: threadID, archives: archives)
        }
        if !changed.isEmpty { announce(change.outcome, quietly) }
        return changed
    }

    /// Undoing makes the opposite change, to the same Messages, and offers to redo this one.
    private func offer(toUndo change: Change, called name: String, in undo: UndoManager) {
        undo.registerUndo(withTarget: self) { [weak undo] actions in
            guard actions.session?.takesChanges == true else { return }
            let opposite = change.opposite
            // At once, while the undo is under way, so that it is kept as the redo.
            if let undo { actions.offer(toUndo: opposite, called: name, in: undo) }
            actions.enqueue(byPerson: true, archiving: opposite.archiving) { actions, engine in
                _ = try await actions.make(opposite, engine: engine, quietly: false)
            }
        }
        undo.setActionName(name)
    }
}

extension Engine {
    /// The IDs of the Mailbox's Inbox and Archive labels, once it has both.
    fileprivate func inboxAndArchive(of mailboxID: Uuid) throws -> (inbox: Uuid, archive: Uuid)? {
        let labels = try labels(mailboxId: mailboxID)
        guard let inbox = labels.first(where: { $0.role == .inbox }),
            let archive = labels.first(where: { $0.role == .archive })
        else { return nil }
        return (inbox.id, archive.id)
    }
}

extension [Message] {
    /// Whether the Thread these are shows as read, or as Starred.
    public func shows(_ flag: MarkedFlag) -> Bool {
        switch flag {
        case .read: allSatisfy { $0.flags.contains(.read) }
        case .starred: contains { $0.flags.contains(.starred) }
        }
    }
}

extension Row {
    /// Whether the Thread shows as read, or as Starred.
    public func shows(_ flag: MarkedFlag) -> Bool {
        switch flag {
        case .read: !unread
        case .starred: starred
        }
    }
}
