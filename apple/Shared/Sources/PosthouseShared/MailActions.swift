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
                flag: flag, set: set, mailboxID: mailboxID,
                messageIDs: flag.targets(in: thread, set: set))
            let changed = try await actions.make(change, engine: engine, quietly: false)
            if let undo, !changed.messageIDs.isEmpty {
                actions.offer(toUndo: changed, called: flag.title(set: set), in: undo)
            }
        }
    }

    /// Marks a Message as read because its body was on screen, and says whether that was kept.
    /// There is nothing to undo.
    func markRead(mailboxID: Uuid, messageID: Uuid) async -> Bool {
        let kept = enqueue(byPerson: false) { actions, engine in
            let change = Change(
                flag: .read, set: true, mailboxID: mailboxID, messageIDs: [messageID])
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
        var flag: MarkedFlag
        var set: Bool
        var mailboxID: Uuid
        var messageIDs: [Uuid]
    }

    /// Takes a change, to be made once those before it have been. Nil if none can be taken now.
    @discardableResult
    private func enqueue(
        byPerson: Bool, _ work: @escaping @MainActor (MailActions, Engine) async throws -> Void
    ) -> Task<Bool, Never>? {
        guard session?.takesChanges == true else { return nil }
        let task = Task { [last] in
            _ = await last?.value
            guard let session else { return false }
            guard let engine = session.engine else {
                if byPerson { session.changeMissed() }
                return false
            }
            do {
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
        changed.messageIDs = try await engine.setFlag(
            mailboxId: change.mailboxID, messageIds: change.messageIDs, flag: change.flag.flag,
            set: change.set)
        if !changed.messageIDs.isEmpty {
            announce(change.flag.outcome(set: change.set), quietly)
        }
        return changed
    }

    /// Undoing makes the opposite change, to the same Messages, and offers to redo this one.
    private func offer(toUndo change: Change, called name: String, in undo: UndoManager) {
        undo.registerUndo(withTarget: self) { [weak undo] actions in
            guard actions.session?.takesChanges == true else { return }
            var opposite = change
            opposite.set.toggle()
            // At once, while the undo is under way, so that it is kept as the redo.
            if let undo { actions.offer(toUndo: opposite, called: name, in: undo) }
            actions.enqueue(byPerson: true) { actions, engine in
                _ = try await actions.make(opposite, engine: engine, quietly: false)
            }
        }
        undo.setActionName(name)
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
