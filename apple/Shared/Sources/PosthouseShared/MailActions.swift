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

/// Some of a Thread's Messages, which a command on the Thread is for. The rest are left alone.
public enum ThreadPart: Sendable {
    /// Those in Trash.
    case trash
    /// Those in Junk. Until the server hears of one marked, it is among the others of its Thread.
    case junk
    /// Those in neither.
    case rest

    /// The one that holds the Message.
    fileprivate init(of message: Message, _ labels: SystemLabels) {
        self =
            if message.isIn(labels.trash) {
                .trash
            } else {
                message.isIn(labels.junk) ? .junk : .rest
            }
    }

    fileprivate func holds(_ message: Message, _ labels: SystemLabels) -> Bool {
        self == ThreadPart(of: message, labels)
    }
}

/// A move of a Thread, or of one Message, from some Views to others.
public enum MailMove: Sendable, Equatable {
    /// Out of the Inbox, to Archive.
    case archive
    /// To Trash. The other Labels stay, so taking it out puts it back where it was.
    case delete
    case takeOutOfTrash
    /// To Junk, for one Message. Once the server hears, it is alone in a Thread of its own.
    case junk
    /// Out of Junk to the Inbox, for one Message. The server threads it as if it had just arrived.
    case notJunk
    /// A person's own Label, put on or taken off. What has it stays wherever else it is.
    case label(Uuid, name: String, on: Bool)

    /// The one that moves mail to Trash, or out of it if it is there.
    public static func trash(of inTrash: Bool) -> Self { inTrash ? .takeOutOfTrash : .delete }

    /// The one that marks a Message as Junk, or as not Junk if it is.
    public static func junk(of inJunk: Bool) -> Self { inJunk ? .notJunk : .junk }

    /// What the command is called, for a Thread or for one of its Messages.
    public func title(oneMessage: Bool = false) -> String {
        switch (self, oneMessage) {
        case (.archive, _): "Archive"
        case (.delete, false): "Delete"
        case (.delete, true): "Delete Message"
        case (.takeOutOfTrash, false): "Move Out of Trash"
        case (.takeOutOfTrash, true): "Move Message Out of Trash"
        case (.junk, _): "Mark as Junk"
        case (.notJunk, _): "Mark as Not Junk"
        case (.label(_, let name, true), _): "Add Label “\(name)”"
        case (.label(_, let name, false), _): "Remove Label “\(name)”"
        }
    }

    /// Whether it is for mail in Trash. The others leave that alone.
    public var isForTrash: Bool { self == .takeOutOfTrash }

    /// What it does to those of the Messages it would alter. Nothing, if the Mailbox lacks a Label
    /// it needs. Archiving takes Inbox off those that carry it, and leaves what is in Trash alone.
    /// Marking as Junk takes off every Label but Sent, as mail that arrives as Junk has no other,
    /// and leaves alone what is in Trash, and drafts, which nobody sent. A person's Label goes on
    /// nothing in Trash or Junk. The store puts a Message that is left with no Label in the Inbox.
    fileprivate func changes(to messages: [Message], labels: SystemLabels) -> [LabelChange] {
        func change(
            _ which: (Message) -> Bool, add: [Uuid] = [], remove: [Uuid] = []
        ) -> LabelChange {
            LabelChange(messageIds: messages.filter(which).map(\.id), add: add, remove: remove)
        }
        let trash = labels.trash
        let changes: [LabelChange]
        switch self {
        case .archive:
            guard let inbox = labels.inbox, let archive = labels.archive else { return [] }
            changes = [
                change(
                    { !$0.isIn(trash) && $0.labels.contains(inbox) }, add: [archive],
                    remove: [inbox])
            ]
        case .delete:
            guard let trash else { return [] }
            changes = [change({ !$0.isIn(trash) }, add: [trash])]
        case .takeOutOfTrash:
            guard let trash else { return [] }
            changes = [change({ $0.isIn(trash) }, remove: [trash])]
        case .junk:
            guard let junk = labels.junk else { return [] }
            // Another Device may have archived it since, so that is named whether it shows or not.
            let always = [labels.inbox, labels.archive].compactMap(\.self)
            let kept = [labels.sent].compactMap(\.self) + always
            changes = messages.filter {
                !$0.isIn(trash) && !$0.isIn(junk) && !$0.isIn(labels.drafts)
            }.map { message in
                LabelChange(
                    messageIds: [message.id], add: [junk],
                    remove: always + message.labels.filter { !kept.contains($0) })
            }
        case .notJunk:
            guard let junk = labels.junk, let inbox = labels.inbox else { return [] }
            changes = [
                change({ !$0.isIn(trash) && $0.isIn(junk) }, add: [inbox], remove: [junk])
            ]
        case .label(let label, _, let on):
            let which = { (message: Message) in
                !message.isIn(trash) && !message.isIn(labels.junk) && !message.isSending
                    && message.isIn(label) != on
            }
            changes = [on ? change(which, add: [label]) : change(which, remove: [label])]
        }
        return changes.filter { !$0.messageIds.isEmpty }
    }
}

/// The IDs of the System labels that moves name, for those the Mailbox has.
struct SystemLabels {
    var inbox, archive, sent, drafts, junk, trash: Uuid?

    init(_ labels: [MailLabel]) {
        func id(_ role: LabelRole) -> Uuid? { labels.first { $0.role == role }?.id }
        (inbox, archive, sent) = (id(.inbox), id(.archive), id(.sent))
        (drafts, junk, trash) = (id(.drafts), id(.junk), id(.trash))
    }
}

public enum VoiceOver {
    /// Says a line. A quiet one waits for what is being read.
    public static func say(_ line: String, quietly: Bool) {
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
    /// Called once a move or a deletion that was asked for has been made, or won't be. If it
    /// changed nothing, nothing else says so.
    public var onSettled: (() -> Void)?
    /// Called when a message that waits to be sent couldn't be stopped, since the server may have
    /// it already.
    public var onTooLateToStop: (() -> Void)?
    /// Called when a Label couldn't have the name asked for after all, as when another Device's has
    /// just come with it.
    public var onLabelRefused: ((LabelRefusal) -> Void)?
    /// Says a line through VoiceOver. A quiet one waits for what is being read.
    var announce: (_ line: String, _ quietly: Bool) -> Void = VoiceOver.say

    private weak var session: Session?
    /// The last change asked for, and whether it was kept. The next waits for it.
    private var last: Task<Bool, Never>?
    /// The moves asked for and not yet made, nor failed, undoing one included, in order. The store
    /// may still have the mail where it was.
    private var pending: [Pending] = []

    private struct Pending {
        let id = UUID()
        /// Two Mailboxes can each have a Message with one ID, since a Device chooses a new draft's.
        /// It names no Thread: what it is for can be in another by now, and in more than one.
        var mailboxID: Uuid
        /// What it does to those of these Messages that it is for, once those before it have been
        /// made.
        var changes: ([Message], SystemLabels) -> [LabelChange]
        /// Which Messages it deletes for good.
        var deletes: () -> Set<Uuid> = { [] }
    }

    /// A change that can be undone, or made again. What `UndoManager` was given to do holds it, and
    /// nothing else, so it goes with that, whoever drops it.
    @MainActor
    private final class Step {
        let change: Change
        weak var undo: UndoManager?

        init(_ change: Change, in undo: UndoManager) {
            self.change = change
            self.undo = undo
        }
    }
    private let steps = NSHashTable<Step>.weakObjects()
    /// How many changes are kept to be undone, or made again.
    var undoable: Int { autoreleasepool { steps.allObjects.count } }

    init(session: Session) {
        self.session = session
    }

    /// Sets or clears a Flag on a Thread, or switches it when `set` is nil. It can be undone. It is
    /// for this part of the Thread as it is once what has been asked for is done. If that leaves
    /// none of it, it is for the Thread's other mail out of Trash, as the Thread then shows.
    public func mark(
        _ flag: MarkedFlag, set: Bool?, mailboxID: Uuid, threadID: Uuid, part: ThreadPart = .rest,
        undo: UndoManager?
    ) {
        // Settled now, since a change on its way can move them to another part, or the server to
        // another Thread. It can keep a draft among them as another Message too.
        let at = position
        let targets = markable(part, of: threadID, in: mailboxID)
        enqueue(byPerson: true) { actions, engine in
            // Their Flags are read once the changes before this one show.
            let now = try engine.now(targets, asOf: at, in: mailboxID)
            let messages = try engine.messages(now, in: mailboxID)
            let set = set ?? !messages.shows(flag)
            let change = Change(
                mailboxID: mailboxID,
                what: .flag(flag, set: set, messageIDs: flag.targets(in: messages, set: set)),
                at: at)
            let changed = try await actions.make(change, engine: engine, quietly: false)
            if let undo, !changed.isEmpty {
                actions.offer(toUndo: changed, called: flag.title(set: set), in: undo)
            }
        }
    }

    /// Where the engine's outbox stands, as the person chooses something. It is read before the
    /// Messages that is for, or an answer that came between would be taken for an older one.
    private var position: Int64? { try? session?.engine?.outboxPosition() }

    /// The Messages that marking this part of the Thread is for. When a change on its way leaves
    /// none in Junk, that is those it takes out, and never the others, which are genuine. When none
    /// are left in the rest, it is those in Junk, which the reader may still show as the rest.
    private func markable(_ part: ThreadPart, of threadID: Uuid, in mailboxID: Uuid) -> [Uuid] {
        guard let engine = session?.engine,
            let labels = try? engine.systemLabels(of: mailboxID),
            let thread = try? engine.thread(mailboxId: mailboxID, threadId: threadID)
        else { return [] }
        let after = afterPending(thread, in: mailboxID, labels: labels)
        let held = after.filter { part.holds($0, labels) }
        if part == .trash || !held.isEmpty { return held.map(\.id) }
        if part == .rest { return after.filter { ThreadPart.junk.holds($0, labels) }.map(\.id) }
        let inTrash = Set(after.filter { ThreadPart.trash.holds($0, labels) }.map(\.id))
        return thread.filter { part.holds($0, labels) && !inTrash.contains($0.id) }.map(\.id)
    }

    /// The part of the Thread that this Message is in, once what has been asked for is done.
    public func part(
        holding messageID: Uuid, of threadID: Uuid, in mailboxID: Uuid
    ) -> ThreadPart? {
        guard let engine = session?.engine,
            let labels = try? engine.systemLabels(of: mailboxID),
            let thread = try? engine.thread(mailboxId: mailboxID, threadId: threadID)
        else { return nil }
        return afterPending(thread, in: mailboxID, labels: labels)
            .first { $0.id == messageID }
            .map { ThreadPart(of: $0, labels) }
    }

    /// The part of a Thread in the list that a command on it is for, in the View of the Label with
    /// this role: in Trash its Messages there, in Junk those there, and in any other the rest. In
    /// Junk that holds when none are left there, since the list may not have read yet that the
    /// server moved them. A Thread whose Messages out of Trash are all in Junk is for those from
    /// any View. The Messages are given too when the Thread's row describes others with them.
    public func part(
        of threadID: Uuid, in mailboxID: Uuid, role: LabelRole?
    ) -> (part: ThreadPart, messages: [Message]?) {
        if role == .trash { return (.trash, nil) }
        guard let engine = session?.engine,
            let labels = try? engine.systemLabels(of: mailboxID), let junk = labels.junk,
            let carried = try? engine.threadLabels(mailboxId: mailboxID, threadId: threadID),
            carried.contains(junk),
            let thread = try? engine.thread(mailboxId: mailboxID, threadId: threadID)
        else { return (role == .junk ? .junk : .rest, nil) }
        let inJunk = thread.filter { ThreadPart.junk.holds($0, labels) }
        let rest = thread.filter { ThreadPart.rest.holds($0, labels) }
        if rest.isEmpty { return (.junk, nil) }
        if role == .junk { return (.junk, inJunk) }
        return (.rest, inJunk.isEmpty ? nil : rest)
    }

    /// Whether there is anything to move so in the part of the Thread, or in the one Message, once
    /// what has been asked for is done. With no part, it is any Message the move is for. Its
    /// Mailbox must have the Label it goes to: one on a server from before there was an Archive has
    /// none. Only a Thread in the Inbox can be archived.
    public func canMove(
        _ move: MailMove, mailboxID: Uuid, threadID: Uuid, messageID: Uuid? = nil,
        part: ThreadPart? = nil
    ) -> Bool {
        guard let engine = session?.engine,
            let labels = try? engine.systemLabels(of: mailboxID)
        else { return false }
        if messageID == nil, !isPending(in: mailboxID) {
            switch move {
            case .delete, .takeOutOfTrash:
                // Whether it has mail in Trash, or not there, is for the caller to know.
                return labels.trash != nil
            case .archive:
                guard let inbox = labels.inbox, labels.archive != nil else { return false }
                let carried = try? engine.threadLabels(mailboxId: mailboxID, threadId: threadID)
                guard let carried, carried.contains(inbox) else { return false }
                // Without mail in Junk, all it has out of Trash is in the one part.
                if !(labels.junk.map(carried.contains) ?? false) { return part != .junk }
            case .junk, .notJunk, .label: break
            }
        }
        guard let thread = try? engine.thread(mailboxId: mailboxID, threadId: threadID) else {
            return false
        }
        let messages = afterPending(thread, in: mailboxID, labels: labels).filter {
            messageID == nil ? part?.holds($0, labels) ?? true : $0.id == messageID
        }
        return !move.changes(to: messages, labels: labels).isEmpty
    }

    /// The Message that marking a Thread in the list as Junk, or as not Junk, is for, and whether
    /// it is Junk now. It is the Thread's only one, or in the Junk View the only one of it there:
    /// until the server hears, a Message marked is still in its old Thread. Those in Trash don't
    /// count.
    public func junkMessage(
        mailboxID: Uuid, threadID: Uuid, inJunk: Bool
    ) -> (id: Uuid, isJunk: Bool)? {
        guard let engine = session?.engine,
            let labels = try? engine.systemLabels(of: mailboxID), let junk = labels.junk,
            let thread = try? engine.thread(mailboxId: mailboxID, threadId: threadID)
        else { return nil }
        let messages = thread.filter { !$0.isIn(labels.trash) && (!inJunk || $0.isIn(junk)) }
        guard let only = messages.first, messages.count == 1 else { return nil }
        return (only.id, only.isIn(junk))
    }

    /// The person's own Labels, A–Z, and whether this part of the Thread has each, once what has
    /// been asked for is done. Nil if it can't have any: mail in Trash or Junk, or that waits to be
    /// sent, or none at all.
    public func labelChoices(
        mailboxID: Uuid, threadID: Uuid, part: ThreadPart
    ) -> [LabelChoice]? {
        guard part == .rest, let engine = session?.engine,
            let held = try? engine.labels(mailboxId: mailboxID),
            let thread = try? engine.thread(mailboxId: mailboxID, threadId: threadID)
        else { return nil }
        let labels = SystemLabels(held)
        let messages = afterPending(thread, in: mailboxID, labels: labels)
            .filter { part.holds($0, labels) && !$0.isSending }
        guard !messages.isEmpty else { return nil }
        return held.filter { $0.role == nil }
            .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
            .map { label in
                let count = messages.count { $0.labels.contains(label.id) }
                return LabelChoice(
                    label: label,
                    carried: count == 0 ? .none : count == messages.count ? .all : .some)
            }
    }

    /// Makes a Label, then hands it over, so it can be put on mail at once. It isn't undone: it can
    /// be deleted.
    public func makeLabel(
        named name: String, in mailboxID: Uuid,
        then: @escaping @MainActor (MailLabel) -> Void = { _ in }
    ) {
        enqueue(byPerson: true) { actions, engine in
            let id = try await engine.createLabel(mailboxId: mailboxID, name: name)
            actions.announce("Label made", false)
            let made = try engine.labels(mailboxId: mailboxID).first { $0.id == id }
            if let made { then(made) }
        }
    }

    /// Renames a Label, and those nested under it.
    public func renameLabel(_ labelID: Uuid, in mailboxID: Uuid, to name: String) {
        enqueue(byPerson: true) { actions, engine in
            try await engine.renameLabel(mailboxId: mailboxID, labelId: labelID, name: name)
            actions.announce("Label renamed", false)
        }
    }

    /// Deletes a Label, which takes it off every Message and deletes none. The person has been asked.
    public func deleteLabel(_ labelID: Uuid, in mailboxID: Uuid) {
        enqueue(byPerson: true) { actions, engine in
            try await engine.deleteLabel(mailboxId: mailboxID, labelId: labelID)
            actions.announce("Label deleted", false)
        }
    }

    /// Some of the reader's Messages, by what can be done to them.
    public struct Movable: Equatable, Sendable {
        /// Those that can go to the other side of Trash.
        public var trash: Set<Uuid>
        /// Those that can be marked as Junk, or as not Junk.
        public var junk: Set<Uuid>

        public init(trash: Set<Uuid> = [], junk: Set<Uuid> = []) {
            self.trash = trash
            self.junk = junk
        }
    }

    /// Which of these Messages of the Thread, as the reader has them, can be moved to the other
    /// side of Trash, and into Junk or out of it. The rest are on their way there. It reads the
    /// Labels once, and no Message.
    public func movable(_ messages: [Message], mailboxID: Uuid) -> Movable {
        guard let engine = session?.engine, let labels = try? engine.systemLabels(of: mailboxID)
        else { return Movable() }
        let before = Dictionary(messages.map { ($0.id, $0) }) { first, _ in first }
        let after = afterPending(messages, in: mailboxID, labels: labels)
        func staying(_ label: Uuid?, _ which: (Message) -> Bool = { _ in true }) -> Set<Uuid> {
            guard let label else { return [] }
            let stays = after.filter { before[$0.id]?.isIn(label) == $0.isIn(label) && which($0) }
            return Set(stays.map(\.id))
        }
        return Movable(
            trash: staying(labels.trash),
            junk: staying(labels.junk) { !$0.isIn(labels.trash) && !$0.isIn(labels.drafts) })
    }

    /// Those of these Messages that can be replied to, in the same order, once what has been asked
    /// for is done: neither a draft, sent off or not, nor in Trash.
    public func answerable(_ messages: [Message], in mailboxID: Uuid) -> [Message] {
        guard let engine = session?.engine, let labels = try? engine.systemLabels(of: mailboxID)
        else { return [] }
        return afterPending(messages, in: mailboxID, labels: labels).filter {
            !$0.isIn(labels.trash) && !$0.isIn(labels.drafts) && !$0.isSending
        }
    }

    /// The Message that replying to a Thread in the list, or forwarding it, is for: its newest that
    /// can be.
    public func newestAnswerable(ofThread threadID: Uuid, in mailboxID: Uuid) -> Message? {
        let thread = try? session?.engine?.thread(mailboxId: mailboxID, threadId: threadID)
        return answerable(thread ?? [], in: mailboxID).last
    }

    /// Whether the Thread is out of the View, or will be once what has been asked for is done,
    /// though a list may show it there until it reloads. One that can't be read counts as staying.
    public func isLeaving(_ view: MailView, threadID: Uuid) -> Bool {
        guard let engine = session?.engine else { return false }
        let mailboxID = view.mailboxId
        guard isPending(in: mailboxID) else {
            let carried = try? engine.threadLabels(mailboxId: mailboxID, threadId: threadID)
            return carried.map { !$0.contains(view.labelId) } ?? false
        }
        guard let labels = try? engine.systemLabels(of: mailboxID),
            let thread = try? engine.thread(mailboxId: mailboxID, threadId: threadID)
        else { return false }
        return !afterPending(thread, in: mailboxID, labels: labels).contains {
            $0.isIn(labels.trash)
                ? view.labelId == labels.trash : $0.labels.contains(view.labelId)
        }
    }

    private func isPending(in mailboxID: Uuid) -> Bool {
        pending.contains { $0.mailboxID == mailboxID }
    }

    /// The Thread's Messages as they will be once the moves asked for are made. One that the store
    /// has made already changes nothing more.
    private func afterPending(_ messages: [Message], in mailboxID: Uuid, labels: SystemLabels)
        -> [Message]
    {
        let pending = pending.filter { $0.mailboxID == mailboxID }
        return pending.reduce(into: messages) { messages, move in
            for change in move.changes(messages, labels) {
                for index in messages.indices
                where change.messageIds.contains(messages[index].id) {
                    messages[index].labels.removeAll { (change.add + change.remove).contains($0) }
                    messages[index].labels += change.add
                    if messages[index].labels.isEmpty {
                        messages[index].labels = [labels.inbox].compactMap(\.self)
                    }
                }
            }
            let deleted = move.deletes()
            messages.removeAll { deleted.contains($0.id) }
        }
    }

    /// The Messages in Trash that deleting for good is for, as they are now: the Thread's, or this
    /// one alone. Not one that is on its way out, or is being deleted already.
    public func inTrash(
        mailboxID: Uuid, threadID: Uuid, messageID: Uuid? = nil
    ) -> [Message] {
        guard let engine = session?.engine,
            let labels = try? engine.systemLabels(of: mailboxID),
            let thread = try? engine.thread(mailboxId: mailboxID, threadId: threadID)
        else { return [] }
        let staying = Set(
            afterPending(thread, in: mailboxID, labels: labels)
                .filter { $0.isIn(labels.trash) }.map(\.id))
        return thread.filter {
            $0.isIn(labels.trash) && staying.contains($0.id)
                && (messageID == nil || $0.id == messageID)
        }
    }

    /// Those of these Messages that are still as they were when the person was asked: in Trash, and
    /// saying the same. The server may have moved one to another Thread since.
    public func stillInTrash(_ messages: [Message], mailboxID: Uuid) -> [Message] {
        guard let engine = session?.engine,
            let labels = try? engine.systemLabels(of: mailboxID),
            let now = try? engine.messages(messages.map(\.id), in: mailboxID)
        else { return [] }
        let staying = afterPending(now, in: mailboxID, labels: labels)
        return messages.filter { message in
            staying.contains {
                $0.id == message.id && $0.raw == message.raw && $0.isIn(labels.trash)
            }
        }
    }

    /// Deletes these Messages for good, as they were when the person was asked, and agreed. It
    /// can't be undone, nor can anything done to them before. `writing` is what the drafts open in
    /// a window are called. `then` hears how many went: one that has left Trash meanwhile, or a
    /// draft that says something else, stays.
    public func deleteForever(
        _ messages: [Message], mailboxID: Uuid, writing: [Uuid],
        then: @escaping @MainActor (Int) -> Void = { _ in }
    ) {
        guard let engine = session?.engine,
            let labels = try? engine.systemLabels(of: mailboxID)
        else {
            onFailure?()
            return
        }
        let ids = Set(messages.map(\.id))
        let unwanted = messages.map { message in
            UnwantedMessage(
                messageId: message.id, draft: message.isIn(labels.drafts) ? message.raw : nil)
        }
        let pending = Pending(mailboxID: mailboxID, changes: { _, _ in [] }, deletes: { ids })
        enqueue(byPerson: true, pending: pending) { actions, engine in
            let deleted = try await engine.deleteForever(
                mailboxId: mailboxID, messages: unwanted, writing: writing)
            if !deleted.isEmpty {
                actions.announce("Deleted forever", false)
                actions.forgetUndos(engine)
            }
            then(deleted.count)
        }
    }

    /// Takes out of the undo stack what is only for mail that has gone.
    private func forgetUndos(_ engine: Engine) {
        for step in steps.allObjects {
            let (change, mailboxID) = (step.change, step.change.mailboxID)
            guard let now = try? engine.now(change.messageIDs, asOf: change.at, in: mailboxID),
                let held = try? engine.messages(now, in: mailboxID), held.isEmpty
            else { continue }
            step.undo?.removeAllActions(withTarget: step)
        }
    }

    /// Deletes a draft for good that was begun in a window which is closing with nothing in it,
    /// once the changes before this have been made. Returns whether the engine did, and has
    /// forgotten what was typed.
    func deleteEmptied(draft id: Uuid, mailboxID: Uuid) async -> Bool {
        let pending = Pending(
            mailboxID: mailboxID, changes: { _, _ in [] },
            deletes: { [weak engine = session?.engine] in
                guard let now = try? engine?.draftState(mailboxId: mailboxID, id: id),
                    !now.isReplaced, !now.inTrash
                else { return [] }
                return [now.messageId]
            })
        let deleting = enqueue(byPerson: false, pending: pending) { actions, engine in
            try await engine.deleteEmptiedDraft(mailboxId: mailboxID, id: id)
            // It may have stayed, as one in Trash does.
            actions.forgetUndos(engine)
        }
        return await deleting?.value ?? false
    }

    /// Moves the part of a Thread as it is when its turn comes, or one of its Messages alone. With
    /// no part, it moves every Message the move is for. Undoing it puts back the Labels that each
    /// had. Those of `others` are left alone, as they are moved in another way.
    public func move(
        _ move: MailMove, mailboxID: Uuid, threadID: Uuid, messageID: Uuid? = nil,
        part: ThreadPart? = nil, except others: Set<Uuid> = [], undo: UndoManager?
    ) {
        let at = position
        let thread = try? session?.engine?.thread(mailboxId: mailboxID, threadId: threadID)
        let all = messageID.map { [$0] } ?? thread?.map(\.id) ?? []
        let chosen = all.filter { !others.contains($0) }
        // One for the Thread is for what comes to it meanwhile too.
        let isNew = { (message: Message) in
            messageID == nil && message.threadId == threadID && !all.contains(message.id)
        }
        let changes = { (messages: [Message], now: [Uuid], labels: SystemLabels) in
            move.changes(
                to: messages.filter {
                    (now.contains($0.id) || isNew($0))
                        && (messageID != nil || part?.holds($0, labels) ?? true)
                }, labels: labels)
        }
        let pending = Pending(mailboxID: mailboxID) { [weak engine = session?.engine] in
            let now = try? engine?.now(chosen, asOf: at, in: mailboxID)
            return changes($0, now ?? chosen, $1)
        }
        enqueue(byPerson: true, pending: pending) { actions, engine in
            // Read once the changes before this one show. The server may have moved one to another
            // Thread since, or kept a draft as another Message, which has a Thread of its own.
            let now = try engine.now(chosen, asOf: at, in: mailboxID)
            let thread = try engine.thread(mailboxId: mailboxID, threadId: threadID)
            let new = thread.filter { isNew($0) && !now.contains($0.id) }
            let messages = try engine.messages(now, in: mailboxID) + new
            let labels = changes(messages, now, try engine.systemLabels(of: mailboxID))
            guard !labels.isEmpty else { return }
            let change = Change(
                mailboxID: mailboxID, what: .labels(labels, move, undone: false), at: at)
            let changed = try await actions.make(change, engine: engine, quietly: false)
            if move == .delete {
                actions.say(whatCameOf: messages.filter(\.isSending), changed: changed)
            }
            if let undo, !changed.isEmpty {
                let name = move.title(oneMessage: messageID != nil)
                actions.offer(toUndo: changed, called: name, in: undo)
            }
        }
    }

    /// Deleting a message that waits to be sent stops it, unless the server may have it already.
    /// Then the engine leaves it, and somebody has to say so.
    private func say(whatCameOf sending: [Message], changed: Change) {
        guard !sending.isEmpty else { return }
        let stopped = Set(changed.messageIDs)
        if sending.allSatisfy({ stopped.contains($0.id) }) {
            announce("It won’t be sent", true)
        } else {
            onTooLateToStop?()
        }
    }

    /// Moves a draft being written to Trash, with what was last typed into it. Its Message can
    /// become another while this waits for the changes before it, so the engine is told which
    /// draft, not which Message. One that shows nowhere has nothing to move, nor does one that
    /// another Device has replaced by then.
    ///
    /// `givingUp` is what it says and has, if that is too large to save and the person has agreed
    /// to lose it. The engine forgets it with the move. If nothing moves, or something else has
    /// been typed by then, the text stays.
    public func trash(
        draft id: Uuid, mailboxID: Uuid, givingUp: GivenUp? = nil, undo: UndoManager?
    ) {
        guard let engine = session?.engine,
            let kept = try? engine.draftState(mailboxId: mailboxID, id: id), kept.isListed
        else { return }
        let pending = Pending(mailboxID: mailboxID) { [weak engine] thread, labels in
            guard let now = try? engine?.draftState(mailboxId: mailboxID, id: id), !now.isReplaced
            else { return [] }
            return MailMove.delete.changes(
                to: thread.filter { $0.id == now.messageId }, labels: labels)
        }
        enqueue(byPerson: true, pending: pending) { actions, engine in
            let done = try await engine.trashDraft(
                mailboxId: mailboxID, id: id, givingUp: givingUp)
            let change = Change(
                mailboxID: mailboxID, what: .labels(done.changes, .delete, undone: false),
                at: done.at)
            guard !change.isEmpty else { return }
            actions.announce(change.outcome, false)
            if let undo {
                let name = MailMove.delete.title(oneMessage: true)
                actions.offer(toUndo: change, called: name, in: undo)
            }
        }
    }

    /// Marks a Message as read because its body was on screen, and says whether that was kept.
    /// There is nothing to undo.
    func markRead(mailboxID: Uuid, messageID: Uuid) async -> Bool {
        let at = position
        let kept = enqueue(byPerson: false) { actions, engine in
            let read = Change.What.flag(.read, set: true, messageIDs: [messageID])
            let change = Change(mailboxID: mailboxID, what: read, at: at)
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
            /// Moving the Thread's Messages, or putting back what that changed.
            case labels([LabelChange], MailMove, undone: Bool)
        }
        var mailboxID: Uuid
        var what: What
        /// Where the outbox stood when its Messages were what the person meant: as they chose them,
        /// or as the engine says once it has been made. Undoing it and making it again name the
        /// same. The server can keep a draft as another Message at any time, so only the engine
        /// knows which Messages it is for by now.
        var at: Int64?

        var isEmpty: Bool {
            switch what {
            case .flag(_, _, let messageIDs): messageIDs.isEmpty
            case .labels(let changes, _, _): changes.isEmpty
            }
        }

        var messageIDs: [Uuid] {
            switch what {
            case .flag(_, _, let messageIDs): messageIDs
            case .labels(let changes, _, _): changes.flatMap(\.messageIds)
            }
        }

        /// What it is while it waits, if it changes Labels. Its Messages are asked for each time,
        /// as they can become others meanwhile.
        @MainActor
        func pending(_ engine: Engine?) -> Pending? {
            guard case .labels(let changes, _, _) = what else { return nil }
            return Pending(mailboxID: mailboxID) { _, labels in
                resolved(changes, labels).map { change in
                    var change = change
                    let now = try? engine?.now(change.messageIds, asOf: at, in: mailboxID)
                    change.messageIds = now ?? change.messageIds
                    return change
                }
            }
        }

        /// These changes, as they are to be made now. Any that puts mail in Junk takes it out of
        /// Inbox and Archive too, as marking it does: another Device may have moved it since. One
        /// that only takes a Label off adds none, though what it did last time included Inbox: that
        /// is for mail left with nothing, which this may not be now.
        func resolved(_ changes: [LabelChange], _ labels: SystemLabels) -> [LabelChange] {
            if onlyTakesOff {
                return changes.map {
                    LabelChange(messageIds: $0.messageIds, add: [], remove: $0.remove)
                }
            }
            guard putsInJunk else { return changes }
            let always = [labels.inbox, labels.archive].compactMap(\.self)
            return changes.map { change in
                var change = change
                change.remove += always.filter { !change.remove.contains($0) }
                return change
            }
        }

        private var onlyTakesOff: Bool {
            switch what {
            case .labels(_, .label(_, _, on: false), undone: false),
                .labels(_, .label(_, _, on: true), undone: true),
                .labels(_, .takeOutOfTrash, undone: false),
                .labels(_, .delete, undone: true):
                true
            default: false
            }
        }

        private var putsInJunk: Bool {
            switch what {
            case .labels(_, .junk, undone: false), .labels(_, .notJunk, undone: true): true
            default: false
            }
        }

        /// What VoiceOver says once it has been made.
        var outcome: String {
            switch what {
            case .flag(let flag, let set, _): flag.outcome(set: set)
            case .labels(_, .archive, let undone): undone ? "Moved back to Inbox" : "Archived"
            case .labels(_, .delete, undone: false),
                .labels(_, .takeOutOfTrash, undone: true):
                "Moved to Trash"
            case .labels(_, .delete, undone: true),
                .labels(_, .takeOutOfTrash, undone: false):
                "Moved out of Trash"
            case .labels(_, .junk, let undone): undone ? "Moved out of Junk" : "Marked as junk"
            case .labels(_, .notJunk, let undone):
                undone ? "Moved back to Junk" : "Marked as not junk"
            case .labels(_, .label(_, let name, let on), let undone):
                on != undone ? "Added label \(name)" : "Removed label \(name)"
            }
        }

        var opposite: Change {
            var opposite = self
            switch what {
            case .flag(let flag, let set, let messageIDs):
                opposite.what = .flag(flag, set: !set, messageIDs: messageIDs)
            case .labels(let changes, let move, let undone):
                opposite.what = .labels(
                    changes.map {
                        LabelChange(messageIds: $0.messageIds, add: $0.remove, remove: $0.add)
                    }, move, undone: !undone)
            }
            return opposite
        }
    }

    /// Takes a change, to be made once those before it have been. Nil if none can be taken now.
    @discardableResult
    private func enqueue(
        byPerson: Bool, pending move: Pending? = nil,
        _ work: @escaping @MainActor (MailActions, Engine) async throws -> Void
    ) -> Task<Bool, Never>? {
        guard session?.takesChanges == true else { return nil }
        if let move { pending.append(move) }
        let task = Task { [last] in
            _ = await last?.value
            // Once the work is done, the store says where the mail is.
            @MainActor func settle() {
                guard let move else { return }
                pending.removeAll { $0.id == move.id }
                onSettled?()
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
            } catch EngineError.LabelRefused(let refusal) {
                onLabelRefused?(refusal)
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
            let done = try await engine.setFlag(
                mailboxId: change.mailboxID, messageIds: messageIDs, flag: flag.flag, set: set,
                asOf: change.at)
            changed.what = .flag(flag, set: set, messageIDs: done.messageIds)
            changed.at = done.at
        case .labels(let changes, let move, let undone):
            let labels = try engine.systemLabels(of: change.mailboxID)
            let done = try await engine.changeLabels(
                mailboxId: change.mailboxID, changes: change.resolved(changes, labels),
                asOf: change.at)
            changed.what = .labels(done.changes, move, undone: undone)
            changed.at = done.at
        }
        if !changed.isEmpty { announce(change.outcome, quietly) }
        return changed
    }

    /// Undoing makes the opposite change, to whichever Messages this one is for by then, and offers
    /// to redo this one.
    private func offer(toUndo change: Change, called name: String, in undo: UndoManager) {
        let step = Step(change, in: undo)
        steps.add(step)
        // `UndoManager` keeps no hold of its target, but does of this.
        undo.registerUndo(withTarget: step) { [weak undo, weak self, step] _ in
            let change = step.change
            guard let actions = self, actions.session?.takesChanges == true else { return }
            let opposite = change.opposite
            // At once, while the undo is under way, so that it is kept as the redo.
            if let undo { actions.offer(toUndo: opposite, called: name, in: undo) }
            let pending = opposite.pending(actions.session?.engine)
            actions.enqueue(byPerson: true, pending: pending) { actions, engine in
                _ = try await actions.make(opposite, engine: engine, quietly: false)
            }
        }
        undo.setActionName(name)
    }
}

extension Engine {
    func systemLabels(of mailboxID: Uuid) throws -> SystemLabels {
        SystemLabels(try labels(mailboxId: mailboxID))
    }

    /// The Thread the Message is in now, if there is a Message and the store holds it.
    func thread(of messageID: Uuid?, in mailboxID: Uuid) throws -> Uuid? {
        try messageID.flatMap { try threadOf(mailboxId: mailboxID, messageId: $0) }
    }

    /// What these Messages are by now, which the person meant when the outbox stood there.
    func now(_ messageIDs: [Uuid], asOf at: Int64?, in mailboxID: Uuid) throws -> [Uuid] {
        guard let at else { return messageIDs }
        return try messagesNow(mailboxId: mailboxID, messageIds: messageIDs, at: at)
    }

    /// Those of these Messages that the store holds, in this order, whichever Threads they are in.
    func messages(_ messageIDs: [Uuid], in mailboxID: Uuid) throws -> [Message] {
        var held: [Uuid: Message] = [:]
        for id in messageIDs where held[id] == nil {
            guard let thread = try thread(of: id, in: mailboxID) else { continue }
            for message in try self.thread(mailboxId: mailboxID, threadId: thread) {
                held[message.id] = message
            }
        }
        return messageIDs.compactMap { held[$0] }
    }
}

extension Message {
    /// Whether it carries the Label with this ID, such as Trash, if its Mailbox has one.
    func isIn(_ label: Uuid?) -> Bool {
        label.map(labels.contains) ?? false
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
