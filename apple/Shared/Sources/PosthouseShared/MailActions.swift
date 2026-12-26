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

/// A move of a Thread, or of one Message, from some Views to others.
public enum MailMove: Sendable {
    /// Out of the Inbox, to Archive.
    case archive
    /// To Trash. The other Labels stay, so taking it out puts it back where it was.
    case delete
    case takeOutOfTrash

    /// The one that moves mail to Trash, or out of it if it is there.
    public static func trash(of inTrash: Bool) -> Self { inTrash ? .takeOutOfTrash : .delete }

    /// What the command is called, for a Thread or for one of its Messages.
    public func title(oneMessage: Bool = false) -> String {
        switch (self, oneMessage) {
        case (.archive, _): "Archive"
        case (.delete, false): "Delete"
        case (.delete, true): "Delete Message"
        case (.takeOutOfTrash, false): "Move Out of Trash"
        case (.takeOutOfTrash, true): "Move Message Out of Trash"
        }
    }

    /// Whether it is for mail in Trash. The others leave that alone.
    public var isForTrash: Bool { self == .takeOutOfTrash }

    /// Whether a Thread moved whole leaves the View of the Label with this role.
    public func leaves(_ role: LabelRole?) -> Bool {
        switch self {
        case .archive: role == .inbox
        case .delete: role != .trash
        case .takeOutOfTrash: role == .trash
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
    /// The moves asked for and not yet made, nor failed. The store still has the mail where it was.
    private var underWay: Set<Moving> = []

    private struct Moving: Hashable {
        /// The Thread, or the one Message.
        var id: Uuid
        var move: MailMove
    }

    init(session: Session) {
        self.session = session
    }

    /// Sets or clears a Flag on a Thread, or switches it when `set` is nil. It can be undone. It is
    /// for the Thread's Messages in Trash if `inTrash`, and otherwise for the rest.
    public func mark(
        _ flag: MarkedFlag, set: Bool?, mailboxID: Uuid, threadID: Uuid, inTrash: Bool = false,
        undo: UndoManager?
    ) {
        enqueue(byPerson: true) { actions, engine in
            // Read once the changes before this one show.
            let trash = try engine.label(.trash, of: mailboxID)
            let thread = try engine.thread(mailboxId: mailboxID, threadId: threadID)
                .filter { $0.isIn(trash) == inTrash }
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

    /// Whether the Thread, or one of its Messages, can be moved so. Its Mailbox must have the Label
    /// it goes to: one on a server from before there was an Archive has none. Only a Thread in the
    /// Inbox can be archived. Whether the mail is in Trash is for the caller to know.
    public func canMove(
        _ move: MailMove, mailboxID: Uuid, threadID: Uuid, messageID: Uuid? = nil
    ) -> Bool {
        guard let engine = session?.engine, !isUnderWay(move, of: threadID),
            messageID.map({ !isUnderWay(move, of: $0) }) ?? true
        else { return false }
        guard move == .archive else {
            return (try? engine.label(.trash, of: mailboxID)) != nil
        }
        guard !isUnderWay(.delete, of: threadID),
            let inbox = try? engine.label(.inbox, of: mailboxID),
            (try? engine.label(.archive, of: mailboxID)) != nil,
            let labels = try? engine.threadLabels(mailboxId: mailboxID, threadId: threadID)
        else { return false }
        return labels.contains(inbox)
    }

    /// Whether this move of the Thread, or of the one Message, has been asked for and not yet made.
    public func isUnderWay(_ move: MailMove, of id: Uuid) -> Bool {
        underWay.contains(Moving(id: id, move: move))
    }

    /// Whether the Thread is out of the View, or about to be, though a list may show it there until
    /// it reloads. One that can't be read counts as staying.
    public func isLeaving(_ view: MailView, threadID: Uuid) -> Bool {
        guard let engine = session?.engine,
            let label = try? engine.labels(mailboxId: view.mailboxId)
                .first(where: { $0.id == view.labelId })
        else { return false }
        if underWay.contains(where: { $0.id == threadID && $0.move.leaves(label.role) }) {
            return true
        }
        guard let labels = try? engine.threadLabels(mailboxId: view.mailboxId, threadId: threadID)
        else { return false }
        return !labels.contains(view.labelId)
    }

    /// Moves a Thread, or one of its Messages. Undoing it puts back the Labels that each Message had.
    public func move(
        _ move: MailMove, mailboxID: Uuid, threadID: Uuid, messageID: Uuid? = nil,
        undo: UndoManager?
    ) {
        let id = messageID ?? threadID
        enqueue(byPerson: true, moving: Moving(id: id, move: move)) { actions, engine in
            // Read once the changes before this one show.
            let messages = try engine.thread(mailboxId: mailboxID, threadId: threadID)
                .filter { messageID == nil || $0.id == messageID }
            guard let labels = try engine.change(for: move, of: messages, in: mailboxID) else {
                return
            }
            let change = Change(
                mailboxID: mailboxID, what: .labels([labels], of: id, move, undone: false))
            let changed = try await actions.make(change, engine: engine, quietly: false)
            if let undo, !changed.isEmpty {
                let name = move.title(oneMessage: messageID != nil)
                actions.offer(toUndo: changed, called: name, in: undo)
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
            /// Moving the Thread, or the one Message, or putting back what that changed.
            case labels([LabelChange], of: Uuid, MailMove, undone: Bool)
        }
        var mailboxID: Uuid
        var what: What

        var isEmpty: Bool {
            switch what {
            case .flag(_, _, let messageIDs): messageIDs.isEmpty
            case .labels(let changes, _, _, _): changes.isEmpty
            }
        }

        /// The move it makes, if it does. Putting mail back from Archive isn't one.
        var moving: Moving? {
            switch what {
            case .flag, .labels(_, _, .archive, undone: true): nil
            case .labels(_, let id, let move, undone: false): Moving(id: id, move: move)
            case .labels(_, let id, let move, undone: true):
                Moving(id: id, move: .trash(of: move == .delete))
            }
        }

        /// What VoiceOver says once it has been made.
        var outcome: String {
            switch what {
            case .flag(let flag, let set, _): flag.outcome(set: set)
            case .labels(_, _, .archive, let undone): undone ? "Moved back to Inbox" : "Archived"
            case .labels(_, _, .delete, undone: false), .labels(_, _, .takeOutOfTrash, undone: true):
                "Moved to Trash"
            case .labels(_, _, .delete, undone: true), .labels(_, _, .takeOutOfTrash, undone: false):
                "Moved out of Trash"
            }
        }

        var opposite: Change {
            var opposite = self
            switch what {
            case .flag(let flag, let set, let messageIDs):
                opposite.what = .flag(flag, set: !set, messageIDs: messageIDs)
            case .labels(let changes, let id, let move, let undone):
                opposite.what = .labels(
                    changes.map {
                        LabelChange(messageIds: $0.messageIds, add: $0.remove, remove: $0.add)
                    }, of: id, move, undone: !undone)
            }
            return opposite
        }
    }

    /// Takes a change, to be made once those before it have been. Nil if none can be taken now.
    @discardableResult
    private func enqueue(
        byPerson: Bool, moving: Moving? = nil,
        _ work: @escaping @MainActor (MailActions, Engine) async throws -> Void
    ) -> Task<Bool, Never>? {
        guard session?.takesChanges == true else { return nil }
        if let moving { underWay.insert(moving) }
        let task = Task { [last] in
            _ = await last?.value
            // Once the work is done, the store says where the mail is.
            @MainActor func settle() {
                if let moving { underWay.remove(moving) }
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
        case .labels(let changes, let id, let move, let undone):
            let done = try await engine.changeLabels(
                mailboxId: change.mailboxID, changes: changes)
            changed.what = .labels(done, of: id, move, undone: undone)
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
            actions.enqueue(byPerson: true, moving: opposite.moving) { actions, engine in
                _ = try await actions.make(opposite, engine: engine, quietly: false)
            }
        }
        undo.setActionName(name)
    }
}

extension Engine {
    /// The ID of the Mailbox's Label with this role, once it has one.
    func label(_ role: LabelRole, of mailboxID: Uuid) throws -> Uuid? {
        try labels(mailboxId: mailboxID).first { $0.role == role }?.id
    }

    /// What the move does to those of the Messages it is for, or nil if the Mailbox lacks a Label it
    /// needs. Archiving takes Inbox off those that carry it, and leaves what is in Trash alone.
    fileprivate func change(for move: MailMove, of messages: [Message], in mailboxID: Uuid) throws
        -> LabelChange?
    {
        let trash = try label(.trash, of: mailboxID)
        let ids = { (messages: [Message]) in messages.map(\.id) }
        switch move {
        case .archive:
            guard let inbox = try label(.inbox, of: mailboxID),
                let archive = try label(.archive, of: mailboxID)
            else { return nil }
            let inInbox = messages.filter { !$0.isIn(trash) && $0.labels.contains(inbox) }
            return LabelChange(messageIds: ids(inInbox), add: [archive], remove: [inbox])
        case .delete:
            guard let trash else { return nil }
            let kept = messages.filter { !$0.isIn(trash) }
            return LabelChange(messageIds: ids(kept), add: [trash], remove: [])
        case .takeOutOfTrash:
            guard let trash else { return nil }
            let trashed = messages.filter { $0.isIn(trash) }
            return LabelChange(messageIds: ids(trashed), add: [], remove: [trash])
        }
    }
}

extension Message {
    /// Whether it is in Trash, the Label with this ID, if its Mailbox has one.
    func isIn(_ trash: Uuid?) -> Bool {
        trash.map(labels.contains) ?? false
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
