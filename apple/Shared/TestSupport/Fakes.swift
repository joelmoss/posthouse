import Foundation

@testable import PosthouseShared

// Fakes for the tests of PosthouseShared and of the Mac app's views. It
// imports PosthouseShared for testing, so it builds only in Debug.

/// Opens a `FakeEngine` in place of the real one, and keeps what it was
/// opened with, so a test can save tokens and send events through it.
public final class FakeEngines: @unchecked Sendable {
    public struct Opened {
        public let config: EngineConfig
        public let tokens: TokenPair
        public let saveTokens: @Sendable (TokenPair) throws -> Void
        public let events: AsyncStream<EngineEvent>.Continuation
        public let engine: FakeEngine
    }

    public private(set) var opened: Opened?
    /// Runs as the engine opens, before it returns.
    public var onOpen: () -> Void = {}
    /// Sets up each engine as it is made.
    public var onMake: (FakeEngine) -> Void = { _ in }
    /// Runs as the engine starts.
    public var onStart: () -> Void = {}
    /// What the next opens fail with, in order, before one works. The session may open the engine
    /// off the main actor, while a test polls this from it.
    public var openErrors: [EngineError] {
        get { lock.withLock { _openErrors } }
        set { lock.withLock { _openErrors = newValue } }
    }
    private let lock = NSLock()
    private var _openErrors: [EngineError] = []

    public init() {}

    public var open: Session.OpenEngine {
        { config, tokens, saveTokens, _ in
            self.onOpen()
            let error = self.lock.withLock {
                self._openErrors.isEmpty ? nil : self._openErrors.removeFirst()
            }
            if let error { throw error }
            let engine = FakeEngine()
            self.onMake(engine)
            engine.onStart = { self.onStart() }
            let (events, continuation) = AsyncStream.makeStream(of: EngineEvent.self)
            self.opened = Opened(
                config: config, tokens: tokens, saveTokens: saveTokens,
                events: continuation, engine: engine)
            return (engine, events)
        }
    }
}

/// An `Auth` that says whose mail is kept, and records who it signs out.
public final class FakeAuth: Auth, @unchecked Sendable {
    /// The User every sign-in is for, and the server's History.
    public static let signedIn = SignedIn(userId: UUID(), history: UUID())
    /// What `keptStore` answers.
    public var kept: Result<KeptStore, EngineError> = .success(.usable(signedIn: signedIn))
    /// The session signs out off the main actor, while a test polls this from it.
    public var signedOut: [TokenPair] { lock.withLock { _signedOut } }
    private let lock = NSLock()
    private var _signedOut: [TokenPair] = []

    public init() {
        super.init(noHandle: NoHandle())
    }

    public required init(unsafeFromHandle handle: UInt64) {
        fatalError("a fake has no handle")
    }

    /// How many times `keptStore` was asked.
    public var checks: Int { lock.withLock { _checks } }
    private var _checks = 0

    public override func keptStore(dataDir: String, tokens: TokenPair) async throws -> KeptStore {
        lock.withLock { _checks += 1 }
        return try kept.get()
    }

    public override func signOut(tokens: TokenPair) async throws {
        lock.withLock { _signedOut.append(tokens) }
    }
}

public final class FakeEngine: Engine, @unchecked Sendable {
    public private(set) var started = false
    public var signOutError: EngineError?
    public private(set) var signOutCalls = 0
    /// Runs while the server is asked to sign out.
    public var onSignOut: @Sendable () async -> Void = {}

    public init() {
        super.init(noHandle: NoHandle())
    }

    public required init(unsafeFromHandle handle: UInt64) {
        fatalError("a fake has no handle")
    }

    public var onStart: () -> Void = {}

    public override func start() {
        started = true
        onStart()
    }

    /// Runs as the app stops the engine to quit.
    public var onStop: @Sendable () async -> Void = {}
    /// Runs while the last saves get a moment to reach the server.
    public var onFinishSaves: @Sendable () async -> Void = {}

    public override func stop() async { await onStop() }

    public override func finishSaves() async { await onFinishSaves() }

    public private(set) var wokeCalls = 0

    public override func woke() {
        wokeCalls += 1
    }

    public override func signOut() async throws {
        signOutCalls += 1
        await onSignOut()
        if let signOutError { throw signOutError }
        if isStoreClosed { throw EngineError.SignedOut }
    }

    // MARK: Mail

    /// One Mailbox, unless `hasMailbox` is false, with an Inbox whose
    /// Threads are `inboxRows`.
    public let mailbox = Mailbox(
        id: UUID(), workspaceId: UUID(), primaryAddress: "joel@example.com", version: 1)
    public var hasMailbox = true
    public var inboxLabel = MailLabel(id: UUID(), version: 1, name: "Inbox", role: .inbox)
    public var inbox: MailView { MailView(mailboxId: mailbox.id, labelId: inboxLabel.id) }
    public var firstSyncDone = true
    public var inboxRows: [Row] = []
    /// The first Mailbox's other Labels, after its Inbox.
    public var moreLabels: [MailLabel] = []
    /// Mailboxes after the first, with their Labels.
    public var moreMailboxes: [(Mailbox, [MailLabel])] = []
    /// Those of them whose first sync is done.
    public var syncedMailboxes: Set<Uuid> = []
    /// Whether they are listed before the first.
    public var listsFirstLast = false
    /// The Threads of Views other than the Inbox.
    public var viewRows: [MailView: [Row]] = [:]
    /// The next page read throws, as a busy store's can.
    public var failNextRows = false
    /// The next Label read throws.
    public var failNextLabels = false
    /// Runs just after the row count is read, as sync can write then.
    public var afterRowCount: () -> Void = {}

    public override func mailboxes() throws -> [Mailbox] {
        guard hasMailbox else { return [] }
        let others = moreMailboxes.map(\.0)
        return listsFirstLast ? others + [mailbox] : [mailbox] + others
    }

    public override func firstSyncDone(mailboxId: Uuid) throws -> Bool {
        mailboxId == mailbox.id ? firstSyncDone : syncedMailboxes.contains(mailboxId)
    }

    /// How many times the Labels were read.
    public private(set) var labelReads = 0

    public override func labels(mailboxId: Uuid) throws -> [MailLabel] {
        labelReads += 1
        if failNextLabels {
            failNextLabels = false
            throw EngineError.Bug(reason: "the store is busy")
        }
        if mailboxId == mailbox.id { return [inboxLabel] + moreLabels }
        return moreMailboxes.first { $0.0.id == mailboxId }?.1 ?? []
    }

    public override func rowCount(view: MailView) throws -> UInt32 {
        defer { afterRowCount() }
        return UInt32(threads(in: view).count)
    }

    public override func threadIndex(view: MailView, threadId: Uuid) throws -> UInt32? {
        threads(in: view).firstIndex { $0.threadId == threadId }.map(UInt32.init)
    }

    public override func rows(view: MailView, offset: UInt32, limit: UInt32) throws -> [Row] {
        if failNextRows {
            failNextRows = false
            throw EngineError.Bug(reason: "the store is busy")
        }
        return Array(threads(in: view).dropFirst(Int(offset)).prefix(Int(limit)))
    }

    private func threads(in view: MailView) -> [Row] {
        view == inbox ? inboxRows : viewRows[view] ?? []
    }

    // MARK: Actions

    public struct FlagChange: Equatable, Sendable {
        public var messageIDs: [Uuid]
        public var flag: Flag
        public var set: Bool

        public init(_ messageIDs: [Uuid], _ flag: Flag, _ set: Bool) {
            self.messageIDs = messageIDs
            self.flag = flag
            self.set = set
        }
    }
    /// The changes made, in order, each with only the Messages it changed.
    public var flagChanges: [FlagChange] { lock.withLock { _flagChanges } }
    private var _flagChanges: [FlagChange] = []
    /// The next change can't be kept, as on a full disk.
    public var failNextFlag = false
    /// The store has closed, as once the server has ended the sign-in.
    public var flagsRefused = false
    /// Runs before each change.
    public var onFlag: @Sendable () async -> Void = {}
    public var unsent: Result<UInt32, EngineError> = .success(0)
    public var dropped: [DroppedAction] = []

    /// How many changes were made and answers heard, which the last is named by.
    private var changesMade: Int64 = 0
    /// Each draft kept as another, with how many changes had been made by then.
    private var keptAs: [(old: Uuid, new: Uuid, after: Int64)] = []

    /// The server answers that it kept this Mac's save of the draft as another Message, which gets
    /// what was done to it here. The first is as another Mac left it. The engine's own tests cover
    /// which changes those are: here it is every one.
    @discardableResult
    public func keepAsAnother(_ old: Uuid, theirs: [Uuid]) -> Uuid {
        lock.withLock {
            let new = UUID()
            for (key, var messages) in _threads where key[0] == mailbox.id {
                guard let index = messages.firstIndex(where: { $0.id == old }) else { continue }
                var ours = messages[index]
                (ours.id, ours.threadId) = (new, new)
                (messages[index].labels, messages[index].flags) = (theirs, [.read])
                _threads[key] = messages
                _threads[[mailbox.id, new]] = [ours]
            }
            for (key, state) in _draftStates where key[0] == mailbox.id && state.messageId == old {
                _draftStates[key]?.messageId = new
            }
            keptAs.append((old, new, changesMade))
            // The answer counts too, so what is chosen next is after it.
            changesMade += 1
            return new
        }
    }

    /// The drafts that another Device's text has come to, by Mailbox and Message, each with how
    /// many changes had been made by then.
    private var textsCame: [[Uuid]: Int64] = [:]

    /// A sync brings what another Device wrote in this draft of the first Mailbox. A change of
    /// Labels chosen before this was for what the draft said then.
    public func takeAnothersText(_ messageID: Uuid) {
        lock.withLock {
            for key in _threads.keys where key[0] == mailbox.id {
                guard let index = _threads[key]?.firstIndex(where: { $0.id == messageID })
                else { continue }
                _threads[key]?[index].raw = "theirs"
            }
            if let id = written(as: messageID, in: mailbox.id) {
                let place = _draftStates[[mailbox.id, id]]?.place
                _draftStates[[mailbox.id, id]]?.isReplaced = true
                if place != .here { _draftStates[[mailbox.id, id]]?.place = .replaced }
            }
            textsCame[[mailbox.id, messageID]] = changesMade
            // It counts too, so what is chosen next is after it.
            changesMade += 1
        }
    }

    /// Whether the store has forgotten which drafts were kept as others, up to now.
    public var forgetsKept = false

    /// With the lock held.
    private func now(_ messageIDs: [Uuid], at: Int64?) -> [Uuid] {
        guard let at else { return messageIDs }
        if forgetsKept { return [] }
        return keptAs.filter { at <= $0.after }.reduce(messageIDs) { ids, kept in
            ids.map { $0 == kept.old ? kept.new : $0 }
        }
    }

    public override func outboxPosition() throws -> Int64 { lock.withLock { changesMade } }

    public override func messagesNow(
        mailboxId: Uuid, messageIds: [Uuid], at: Int64
    ) throws -> [Uuid] {
        lock.withLock { now(messageIds, at: at) }
    }

    /// Changes `threadMessages`, but not the rows, and says nothing: a test yields `viewsChanged`.
    public override func setFlag(
        mailboxId: Uuid, messageIds: [Uuid], flag: Flag, set: Bool, asOf: Int64? = nil
    ) async throws -> FlagDone {
        await onFlag()
        return try lock.withLock {
            let messageIds = now(messageIds, at: asOf)
            if flagsRefused { throw EngineError.SignedOut }
            if failNextFlag {
                failNextFlag = false
                throw EngineError.Bug(reason: "the disk is full")
            }
            var changed: [Uuid] = []
            for (key, var messages) in _threads where key[0] == mailboxId {
                for index in messages.indices
                where messageIds.contains(messages[index].id)
                    && messages[index].flags.contains(flag) != set
                {
                    if set {
                        messages[index].flags.append(flag)
                    } else {
                        messages[index].flags.removeAll { $0 == flag }
                    }
                    changed.append(messages[index].id)
                }
                _threads[key] = messages
            }
            _flagChanges.append(FlagChange(changed, flag, set))
            changesMade += 1
            return FlagDone(
                messageIds: changed, at: changed.isEmpty ? nil : asOf ?? changesMade)
        }
    }

    /// The changes to Labels made, in order, each as `changeLabels` returned it.
    public var labelChanges: [[LabelChange]] { lock.withLock { _labelChanges } }
    private var _labelChanges: [[LabelChange]] = []
    /// Hears each change to Labels as it was asked for.
    public var onLabels: ([LabelChange]) -> Void = { _ in }

    /// The Messages being sent that the server may have already, so their Labels stay.
    public var tooLate: Set<Uuid> = []

    /// Changes `threadMessages` as `setFlag` does.
    public override func changeLabels(
        mailboxId: Uuid, changes: [LabelChange], asOf: Int64? = nil
    ) async throws -> LabelsDone {
        onLabels(changes)
        return try lock.withLock {
            if failNextFlag {
                failNextFlag = false
                throw EngineError.Bug(reason: "the disk is full")
            }
            var done: [LabelChange] = []
            for change in changes {
                let messageIDs = now(change.messageIds, at: asOf).filter { id in
                    if tooLate.contains(id) { return false }
                    guard let asOf, let came = textsCame[[mailboxId, id]] else { return true }
                    return asOf > came
                }
                for (key, var messages) in _threads where key[0] == mailboxId {
                    for index in messages.indices
                    where messageIDs.contains(messages[index].id) {
                        let before = messages[index].labels
                        var after = before + change.add.filter { !before.contains($0) }
                        after.removeAll(where: change.remove.contains)
                        if after.isEmpty { after = [inboxLabel.id] }
                        let add = after.filter { !before.contains($0) }
                        let remove = before.filter { !after.contains($0) }
                        if add.isEmpty && remove.isEmpty { continue }
                        messages[index].labels = after
                        done.append(
                            LabelChange(messageIds: [messages[index].id], add: add, remove: remove))
                    }
                    _threads[key] = messages
                }
            }
            _labelChanges.append(done)
            changesMade += 1
            return LabelsDone(changes: done, at: done.isEmpty ? nil : asOf ?? changesMade)
        }
    }

    /// What was deleted for good, in order, each with only the Messages that went.
    public var deletions: [[Uuid]] { lock.withLock { _deletions } }
    private var _deletions: [[Uuid]] = []
    /// Which drafts the app said were open in a window, the last time.
    public private(set) var writing: [Uuid] = []

    /// Takes each Message that is still in Trash and says the same out of `threadMessages`, but not
    /// out of the rows.
    public override func deleteForever(
        mailboxId: Uuid, messages: [UnwantedMessage], writing: [Uuid]
    ) async throws -> [Uuid] {
        await onFlag()
        return try lock.withLock {
            if failNextFlag {
                failNextFlag = false
                throw EngineError.Bug(reason: "the disk is full")
            }
            self.writing = writing
            let trash = trash(in: mailboxId)
            let labels = mailboxId == mailbox.id ? moreLabels : []
            let drafts = labels.first { $0.role == .drafts }?.id
            var deleted: [Uuid] = []
            for key in _threads.keys where key[0] == mailboxId {
                _threads[key]?.removeAll { message in
                    guard message.isIn(trash),
                        let unwanted = messages.first(where: { $0.messageId == message.id }),
                        unwanted.draft == (message.isIn(drafts) ? message.raw : nil)
                    else { return false }
                    deleted.append(message.id)
                    return true
                }
            }
            _deletions.append(deleted)
            changesMade += 1
            return deleted
        }
    }

    /// What was done to the first Mailbox's Labels, in order, such as `make Work`.
    public private(set) var labelEdits: [String] = []
    /// What the next one asked for is refused with, though `labelRefusal` allowed it.
    public var refuseNextLabel: LabelRefusal?

    private func editLabels(_ edit: String) throws {
        if let refusal = refuseNextLabel {
            refuseNextLabel = nil
            throw EngineError.LabelRefused(refusal: refusal)
        }
        if failNextFlag {
            failNextFlag = false
            throw EngineError.Bug(reason: "the disk is full")
        }
        labelEdits.append(edit)
    }

    /// Tidied as the engine does it, but for its letters. The engine's own tests cover its rules.
    private func tidied(_ name: String) -> String {
        name.split(separator: "/").map { part in
            part.split { $0.isWhitespace || $0.isNewline }.joined(separator: " ")
        }.filter { !$0.isEmpty }.joined(separator: "/")
    }

    /// Only whether it is empty, or another's in any case.
    public override func labelRefusal(
        mailboxId: Uuid, name: String, renaming: Uuid?
    ) throws -> LabelRefusal? {
        let name = tidied(name)
        if name.isEmpty { return .empty }
        let others = [inboxLabel] + moreLabels.filter { $0.id != renaming }
        let taken = others.first { labelNameKey(name: $0.name) == labelNameKey(name: name) }
        return taken.map { .taken(name: $0.name) }
    }

    public override func createLabel(mailboxId: Uuid, name: String) async throws -> Uuid {
        let name = tidied(name)
        try editLabels("make \(name)")
        let label = MailLabel(id: UUID(), version: 0, name: name, role: nil)
        moreLabels.append(label)
        return label.id
    }

    public override func renameLabel(mailboxId: Uuid, labelId: Uuid, name: String) async throws {
        let name = tidied(name)
        try editLabels("rename to \(name)")
        for index in moreLabels.indices where moreLabels[index].id == labelId {
            moreLabels[index].name = name
        }
    }

    public override func deleteLabel(mailboxId: Uuid, labelId: Uuid) async throws {
        let label = moreLabels.first { $0.id == labelId }
        try editLabels("delete \(label?.name ?? "")")
        moreLabels.removeAll { $0.id == labelId }
    }

    /// A Message in Trash counts only towards that, as in the store.
    public override func threadLabels(mailboxId: Uuid, threadId: Uuid) throws -> [Uuid] {
        let trash = moreLabels.first { $0.role == .trash }?.id
        let labels = try thread(mailboxId: mailboxId, threadId: threadId).flatMap { message in
            trash.map { message.labels.contains($0) ? [$0] : message.labels } ?? message.labels
        }
        return Array(Set(labels))
    }

    /// Whether `unsentActions` counts the drafts the server hasn't got too, as the store does.
    public var countsDrafts = false

    /// The store has closed, as it does a while before the engine says that the sign-in is over.
    public var isStoreClosed: Bool {
        get { lock.withLock { _isStoreClosed } }
        set { lock.withLock { _isStoreClosed = newValue } }
    }
    private var _isStoreClosed = false

    public override func unsentActions() throws -> UInt32 {
        if isStoreClosed { throw EngineError.SignedOut }
        let states = lock.withLock { _draftStates.values }
        let drafts = states.filter { $0.place == .here || $0.place == .waiting }.count
        return try unsent.get() + (countsDrafts ? UInt32(drafts) : 0)
    }

    public override func droppedActions() throws -> [DroppedAction] {
        lock.withLock { dropped }
    }

    public override func threadOf(mailboxId: Uuid, messageId: Uuid) throws -> Uuid? {
        lock.withLock {
            _threads.first { key, messages in
                key[0] == mailboxId && messages.contains { $0.id == messageId }
            }?.key[1]
        }
    }

    public override func listedMessage(view: MailView, threadId: Uuid) throws -> Uuid? {
        let trash = moreLabels.first { $0.role == .trash }?.id
        return try thread(mailboxId: view.mailboxId, threadId: threadId).last { message in
            let labels = message.labels
            return labels.contains(view.labelId)
                && (view.labelId == trash || !(trash.map(labels.contains) ?? false))
        }?.id
    }

    /// Runs before the store forgets any.
    public var onForget: @Sendable () async -> Void = {}

    public override func forgetDroppedActions(position: Int64) async throws {
        await onForget()
        lock.withLock { dropped.removeAll { $0.position <= position } }
    }

    /// The Threads and bodies of `moreMailboxes`, by Mailbox and Thread or Message.
    public var moreThreads: [[Uuid]: [Message]] {
        get { lock.withLock { _threads.filter { $0.key[0] != mailbox.id } } }
        set {
            lock.withLock {
                _threads = _threads.filter { $0.key[0] == mailbox.id }
                    .merging(newValue) { _, new in new }
            }
        }
    }
    public var moreBodies: [[Uuid]: Body] = [:]

    // MARK: Drafts

    /// What was done to drafts, in order, such as `write Hello` and `save`.
    public var draftCalls: [String] { lock.withLock { _draftCalls } }
    private var _draftCalls: [String] = []
    /// What each draft of the first Mailbox was last written as, by what the app calls it.
    public var drafts: [Uuid: DraftContent] { lock.withLock { ofFirst(_drafts) } }
    /// Every Mailbox's, by Mailbox and ID.
    private var _drafts: [[Uuid]: DraftContent] = [:]
    /// The files of each draft of the first Mailbox, by what the app calls it.
    public var files: [Uuid: [AttachedFile]] { lock.withLock { ofFirst(_files) } }
    private var _files: [[Uuid]: [AttachedFile]] = [:]
    /// Those taken out that can be put back, each with where it was.
    private var _removed: [Uuid: (file: AttachedFile, at: Int)] = [:]
    /// What each file attached holds.
    private var _held: [Uuid: Data] = [:]
    /// What attaching a file fails with, by its name.
    public var attachErrors: [String: EngineError] = [:]
    /// Runs before each file is taken out or put back, and what that then fails with, by its name.
    public var onFileChange: @Sendable () async -> Void = {}
    public var changeErrors: [String: EngineError] = [:]
    /// Runs before each file is attached, as it is copied.
    public var onAttach: @Sendable () async -> Void = {}
    /// The size of the largest file any draft has room for, and whether each is too large as it is.
    public var room: UInt64 = 19_000_000
    public var isTooLarge = false
    /// How long every draft's raw message is.
    public var length: UInt64 = 0
    public var uploading: [DraftUpload] = []

    public override func uploads() -> [DraftUpload] { uploading }

    /// The draft is begun if there is none, and is here alone until it is saved.
    public override func attachFile(
        mailboxId: Uuid, id: Uuid, name: String, contentType: String, source: FileSource
    ) async throws -> AttachedFile {
        await onAttach()
        let holds = switch source {
        case .bytes(let bytes): bytes
        case .path(let path): try Data(contentsOf: URL(filePath: path))
        }
        return try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            if let error = attachErrors[name] { throw error }
            if holds.count > room { throw EngineError.FileRefused(refusal: .tooLarge(room: room)) }
            _draftCalls.append("attach \(name)")
            let file = AttachedFile(
                id: UUID(), name: name, contentType: contentType, size: UInt64(holds.count))
            _held[file.id] = holds
            _files[[mailboxId, id], default: []].append(file)
            changeFiles([mailboxId, id])
            return file
        }
    }

    /// With the lock held.
    private func changeFiles(_ key: [Uuid]) {
        if _drafts[key] == nil { _drafts[key] = begunWith(key) }
        let before = _draftStates[key]
        _draftStates[key] = DraftState(
            messageId: before?.messageId ?? UUID(), place: .here,
            isListed: before?.isListed ?? false, inTrash: before?.inTrash ?? false,
            isReplaced: before.map(isReplaced) ?? false)
    }

    public override func removeFile(mailboxId: Uuid, id: Uuid, file: Uuid) async throws {
        await onFileChange()
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            let key = [mailboxId, id]
            let name = _files[key]?.first { $0.id == file }?.name
            if let error = name.flatMap({ changeErrors[$0] }) { throw error }
            guard let at = _files[key]?.firstIndex(where: { $0.id == file }),
                let removed = _files[key]?.remove(at: at)
            else { return }
            _draftCalls.append("remove \(removed.name)")
            _removed[file] = (removed, at)
            changeFiles(key)
        }
    }

    public override func restoreFile(mailboxId: Uuid, id: Uuid, file: Uuid) async throws {
        await onFileChange()
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            guard let (removed, at) = _removed.removeValue(forKey: file) else {
                throw EngineError.NotFound
            }
            _draftCalls.append("restore \(removed.name)")
            _files[[mailboxId, id], default: []].insert(removed, at: at)
            changeFiles([mailboxId, id])
        }
    }

    /// It lets go of a reply that isn't a draft too, with what it quotes.
    public override func forgetRemovedFiles(id: Uuid) async throws {
        lock.withLock {
            _removed = [:]
            let held = _begun.count
            _begun = _begun.filter { $0.key[1] != id || _draftStates[$0.key] != nil }
            if _begun.count < held { _repliesForgotten += 1 }
            _forgotten.append(id)
        }
    }

    /// How many times one of those was let go.
    public var repliesForgotten: Int { lock.withLock { _repliesForgotten } }
    private var _repliesForgotten = 0

    /// The replies that the engine holds what they quote for, by what the app calls them.
    public var repliesHeld: [Uuid] { lock.withLock { _begun.keys.map { $0[1] } } }

    /// Each is in a folder of its own, under a name that says nothing.
    public override func filePath(mailboxId: Uuid, id: Uuid, file: Uuid) throws -> String? {
        guard let holds = lock.withLock({ _held[file] }) else { return nil }
        let folder = FileManager.default.temporaryDirectory.appending(path: "FakeFiles")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let path = folder.appending(path: file.uuidString)
        try holds.write(to: path)
        return path.path(percentEncoded: false)
    }
    /// How far each of those has got. One written gets a Message of its own.
    public var draftStates: [Uuid: DraftState] {
        get { lock.withLock { ofFirst(_draftStates) } }
        set { lock.withLock { setFirst(&_draftStates, to: newValue) } }
    }
    private var _draftStates: [[Uuid]: DraftState] = [:]
    /// What the server's copy of a draft opens as, by Mailbox and Message ID.
    public var openable: [[Uuid]: Result<OpenDraft, EngineError>] = [:]
    /// Whether nobody can say how far a draft has got.
    public var failDraftStates = false
    /// Runs before a draft that isn't kept here opens, as its download does.
    public var onOpenDraft: @Sendable () async -> Void = {}
    /// What each write, and each save, fails with.
    public var writeError: EngineError?
    public var saveError: EngineError?
    /// What a save of one draft alone fails with, by what the app calls it.
    public var saveErrors: [Uuid: EngineError] = [:]
    /// Whether a save gets to the server, or waits here.
    public var savesReachServer = true
    /// Runs before each save.
    public var onSave: @Sendable () async -> Void = {}
    /// Runs before each write.
    public var onWrite: @Sendable () async -> Void = {}

    public override func writeDraft(
        mailboxId: Uuid, id: Uuid, content: DraftContent
    ) async throws {
        await onWrite()
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            if let writeError { throw writeError }
            _draftCalls.append("write \(content.text)")
            let key = [mailboxId, id]
            let before = _draftStates[key]
            // Nothing in it, or nothing new.
            if (before == nil ? begunWith(key) : _drafts[key]) == content { return }
            _drafts[key] = content
            _draftStates[key] = DraftState(
                messageId: before?.messageId ?? UUID(), place: .here,
                isListed: before?.isListed ?? false, inTrash: before?.inTrash ?? false,
                isReplaced: before.map(isReplaced) ?? false)
        }
    }

    public override func saveDraft(mailboxId: Uuid, id: Uuid) async throws {
        await onSave()
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            _draftCalls.append("save")
            try save([mailboxId, id])
        }
    }

    /// Saves what has yet to be, if anything has. With the lock held.
    private func save(_ key: [Uuid]) throws {
        guard _draftStates[key]?.place == .here else { return }
        if let error = saveErrors[key[1]] ?? saveError { throw error }
        _draftStates[key]?.place = savesReachServer ? .server : .waiting
        _draftStates[key]?.isListed = true
        _draftStates[key]?.isReplaced = false
    }

    /// What a reply to each Message of the first Mailbox begins with. The ID is the app's.
    public var replies: [Uuid: Result<OpenDraft, EngineError>] = [:]
    /// Those Messages that a reply to everyone reaches more people for.
    public var answersEveryone: Set<Uuid> = []
    /// The replies asked for, in order.
    public var replyCalls: [ReplyCall] { lock.withLock { _replyCalls } }
    private var _replyCalls: [ReplyCall] = []
    /// Runs before each reply or forward begins, as the download of the original does.
    public var onReply: @Sendable () async -> Void = {}
    /// The replies begun, which are no drafts until something in them changes.
    private var _begun: [[Uuid]: OpenDraft] = [:]

    public struct ReplyCall: Equatable, Sendable {
        public var messageID: Uuid
        public var to: ReplyTo
        public var utcOffset: Int32
    }

    /// With the lock held.
    private func begunWith(_ key: [Uuid]) -> DraftContent {
        _begun[key]?.content ?? DraftKeeper.nothing
    }

    public override func beginReply(
        mailboxId: Uuid, id: Uuid, messageId: Uuid, to: ReplyTo, utcOffset: Int32
    ) async throws -> OpenDraft {
        lock.withLock {
            _replyCalls.append(ReplyCall(messageID: messageId, to: to, utcOffset: utcOffset))
        }
        await onReply()
        return try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            guard var begun = try replies[messageId]?.get() else { throw EngineError.NotFound }
            begun.id = id
            _begun[[mailboxId, id]] = begun
            return begun
        }
    }

    /// What a forward of each Message of the first Mailbox begins with, and what each of its files
    /// holds. The ID is the app's.
    public var forwards: [Uuid: Result<OpenDraft, EngineError>] = [:]
    /// The Messages asked to be forwarded, in order.
    public var forwardCalls: [Uuid] { lock.withLock { _forwardCalls } }
    private var _forwardCalls: [Uuid] = []
    /// The replies and forwards given up on, in order.
    public var cancelledBeginnings: [Uuid] { lock.withLock { _cancelledBeginnings } }
    private var _cancelledBeginnings: [Uuid] = []
    /// Those let go of with their windows, in order.
    public var forgotten: [Uuid] { lock.withLock { _forgotten } }
    private var _forgotten: [Uuid] = []
    /// How far the files of each that is about to begin have got.
    public var beginningDownloads: @Sendable ([Uuid]) -> [BeginningDownload] = { _ in [] }
    private var _beginning: [Uuid] = []

    public override func beginForward(
        mailboxId: Uuid, id: Uuid, messageId: Uuid, utcOffset: Int32
    ) async throws -> OpenDraft {
        lock.withLock {
            _forwardCalls.append(messageId)
            _beginning.append(id)
        }
        await onReply()
        return try lock.withLock {
            _beginning.removeAll { $0 == id }
            if _isStoreClosed { throw EngineError.SignedOut }
            if _cancelledBeginnings.contains(id) { throw EngineError.Cancelled }
            guard var begun = try forwards[messageId]?.get() else { throw EngineError.NotFound }
            begun.id = id
            let key = [mailboxId, id]
            _begun[key] = begun
            _files[key] = begun.files
            for file in begun.files { _held[file.id] = Data(file.name.utf8) }
            return begun
        }
    }

    public override func cancelBeginning(id: Uuid) {
        lock.withLock { _cancelledBeginnings.append(id) }
    }

    public override func beginnings() -> [BeginningDownload] {
        beginningDownloads(lock.withLock { _beginning })
    }

    public override func canReplyToEveryone(mailboxId: Uuid, messageId: Uuid) throws -> Bool {
        answersEveryone.contains(messageId)
    }

    /// What was sent, in order, each as it was last written.
    public var sent: [DraftContent] { lock.withLock { _sent } }
    /// The names of the files that each of those went with.
    public var sentFiles: [[String]] { lock.withLock { _sentFiles } }
    private var _sentFiles: [[String]] = []
    private var _sent: [DraftContent] = []
    /// What sending a draft fails with.
    public var sendError: EngineError?
    /// Whether the server has a draft at once as it is sent, so the store forgets that.
    public var sendsSettleAtOnce = false
    /// Runs before each draft is sent.
    public var onSend: @Sendable () async -> Void = {}

    /// Whether each draft's message went already, so that sending one asks first.
    public var wasSentAlready = false

    public override func sendDraft(mailboxId: Uuid, id: Uuid) async throws {
        if wasSentAlready { throw EngineError.SendRefused(refusal: .alreadySent) }
        try await sendNow(mailboxId: mailboxId, id: id)
    }

    public override func sendDraftAgain(mailboxId: Uuid, id: Uuid) async throws {
        try await sendNow(mailboxId: mailboxId, id: id)
    }

    private func sendNow(mailboxId: Uuid, id: Uuid) async throws {
        await onSend()
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            if let sendError { throw sendError }
            let key = [mailboxId, id]
            _draftCalls.append("send")
            guard let content = _drafts[key] ?? _begun[key]?.content else {
                throw EngineError.SendRefused(refusal: .nobodyNamed)
            }
            _sent.append(content)
            _sentFiles.append((_files[key] ?? []).map(\.name))
            dropped.removeAll { $0.unsent?.draft?.draft.id == id }
            _draftStates[key]?.place = .waiting
            _draftStates[key]?.isListed = true
            if sendsSettleAtOnce { (_draftStates[key], _drafts[key]) = (nil, nil) }
        }
    }

    /// Only whether there is anyone, and an `@` in each. The engine's own tests cover its rules.
    public override func sendRefusal(content: DraftContent) -> SendRefusal? {
        var count = 0
        for (field, list) in [
            (RecipientField.to, content.to), (.cc, content.cc), (.bcc, content.bcc),
        ] {
            for text in list.split(whereSeparator: { $0 == "," || $0.isNewline }) {
                let text = text.trimmingCharacters(in: .whitespaces)
                if text.isEmpty { continue }
                if !text.contains("@") { return .badRecipient(field: field, text: text) }
                count += 1
            }
        }
        if count > 1000 { return .tooManyRecipients(count: UInt32(count)) }
        return count == 0 ? .nobodyNamed : nil
    }

    /// What was last written here is what opens, unless another Device has replaced it. Nothing in
    /// Trash does.
    public override func openDraft(mailboxId: Uuid, messageId: Uuid) async throws -> OpenDraft {
        let kept = try lock.withLock { () -> OpenDraft? in
            if _isStoreClosed { throw EngineError.SignedOut }
            if isInTrash(messageId, in: mailboxId) { throw EngineError.NotFound }
            guard let id = written(as: messageId, in: mailboxId),
                _draftStates[[mailboxId, id]]?.place != .replaced
            else { return nil }
            let files = _files[[mailboxId, id]] ?? []
            let quote = _begun[[mailboxId, id]]?.quote
            return _drafts[[mailboxId, id]].map {
                OpenDraft(id: id, content: $0, files: files, quote: quote)
            }
        }
        if let kept { return kept }
        await onOpenDraft()
        return try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            guard let draft = openable[[mailboxId, messageId]],
                !isInTrash(messageId, in: mailboxId)
            else { throw EngineError.NotFound }
            var opened = try draft.get()
            if let old = written(as: messageId, in: mailboxId) {
                _draftStates[[mailboxId, old]] = nil
                // What another Device made of it is called something else.
                if opened.id == old { opened.id = UUID() }
            }
            _drafts[[mailboxId, opened.id]] = opened.content
            _files[[mailboxId, opened.id]] = opened.files
            _draftStates[[mailboxId, opened.id]] = DraftState(
                messageId: messageId, place: .server, isListed: true, inTrash: false)
            return opened
        }
    }

    public override func draftOf(mailboxId: Uuid, messageId: Uuid) throws -> Uuid? {
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            return written(as: messageId, in: mailboxId)
        }
    }

    /// What the draft that is this Message now is called. With the lock held.
    private func written(as messageID: Uuid, in mailboxID: Uuid) -> Uuid? {
        _draftStates.first { $0.key[0] == mailboxID && $0.value.messageId == messageID }?.key[1]
    }

    /// One whose Message `threadMessages` holds is in Trash if that is.
    public override func draftState(mailboxId: Uuid, id: Uuid) throws -> DraftState? {
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            if failDraftStates { throw EngineError.Bug(reason: "the store is busy") }
            guard var state = _draftStates[[mailboxId, id]] else { return nil }
            state.inTrash = isInTrash(state.messageId, in: mailboxId)
            state.isReplaced = isReplaced(state)
            (state.length, state.isTooLarge, state.room) = (length, isTooLarge, room)
            return state
        }
    }

    /// What the Message's Labels say, or what a test has said of a draft with none. With the lock
    /// held.
    private func isInTrash(_ messageID: Uuid, in mailboxID: Uuid) -> Bool {
        let message = _threads.lazy.filter { $0.key[0] == mailboxID }.flatMap(\.value)
            .first { $0.id == messageID }
        if let message { return trash(in: mailboxID).map(message.isIn) ?? false }
        let id = written(as: messageID, in: mailboxID)
        return id.flatMap { _draftStates[[mailboxID, $0]]?.inTrash } ?? false
    }

    private func trash(in mailboxID: Uuid) -> Uuid? {
        let labels =
            mailboxID == mailbox.id
            ? moreLabels : moreMailboxes.first { $0.0.id == mailboxID }?.1 ?? []
        return labels.first { $0.role == .trash }?.id
    }

    /// The drafts that show nowhere.
    public var stranded: [StrandedDraft] = []

    public override func strandedDrafts() throws -> [StrandedDraft] { stranded }

    /// A test need say only where the text is.
    private func isReplaced(_ state: DraftState) -> Bool {
        state.isReplaced || state.place == .replaced
    }

    /// It saves what was typed first, unless that is too large. Then one that is replaced stays.
    /// Text given up goes with the move, and nothing moves if the draft says anything else by now.
    public override func trashDraft(
        mailboxId: Uuid, id: Uuid, givingUp: GivenUp? = nil
    ) async throws -> LabelsDone {
        let key = [mailboxId, id]
        let message = try lock.withLock { () -> Uuid? in
            if _isStoreClosed { throw EngineError.SignedOut }
            _draftCalls.append(givingUp == nil ? "trash" : "trash without the latest")
            if let givingUp,
                _draftStates[key] == nil || _drafts[key] != givingUp.content
                    || (_files[key] ?? []).map(\.id) != givingUp.files
            {
                return nil
            }
            do { try save(key) } catch EngineError.DraftTooLarge {}
            return _draftStates[key].flatMap { isReplaced($0) ? nil : $0.messageId }
        }
        guard let message, let trash = trash(in: mailboxId) else {
            return LabelsDone(changes: [], at: nil)
        }
        let change = LabelChange(messageIds: [message], add: [trash], remove: [])
        let done = try await changeLabels(mailboxId: mailboxId, changes: [change])
        if givingUp != nil, done.at != nil { lock.withLock { _draftStates[key] = nil } }
        return done
    }

    /// Forgets it, and takes its Message out of `threadMessages`, unless another Device has
    /// replaced it or it is in Trash.
    public override func deleteEmptiedDraft(mailboxId: Uuid, id: Uuid) async throws {
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            _draftCalls.append("delete emptied")
            let key = [mailboxId, id]
            guard let state = _draftStates.removeValue(forKey: key), !isReplaced(state) else {
                return
            }
            let trash = trash(in: mailboxId)
            for key in _threads.keys where key[0] == mailboxId {
                _threads[key]?.removeAll { $0.id == state.messageId && !$0.isIn(trash) }
            }
        }
    }

    /// Runs before a draft is forgotten.
    public var onDiscard: @Sendable () async -> Void = {}

    public override func discardDraft(mailboxId: Uuid, id: Uuid) async throws {
        await onDiscard()
        try lock.withLock {
            if _isStoreClosed { throw EngineError.SignedOut }
            _draftCalls.append("discard")
            _draftStates[[mailboxId, id]] = nil
            _files[[mailboxId, id]] = nil
        }
    }

    // MARK: Reading

    /// The first Mailbox's Threads, each with its Messages, oldest first, by Thread ID.
    public var threadMessages: [Uuid: [Message]] {
        get { lock.withLock { ofFirst(_threads) } }
        set { lock.withLock { setFirst(&_threads, to: newValue) } }
    }
    /// Every Mailbox's, by Mailbox and Thread.
    private var _threads: [[Uuid]: [Message]] = [:]

    /// What is the first Mailbox's, of what is kept by Mailbox and ID.
    private func ofFirst<Kept>(_ all: [[Uuid]: Kept]) -> [Uuid: Kept] {
        let first = all.filter { $0.key[0] == mailbox.id }
        return Dictionary(uniqueKeysWithValues: first.map { ($0.key[1], $0.value) })
    }

    private func setFirst<Kept>(_ all: inout [[Uuid]: Kept], to new: [Uuid: Kept]) {
        all = all.filter { $0.key[0] != mailbox.id }
        for (id, kept) in new { all[[mailbox.id, id]] = kept }
    }

    /// Each Message's body. One with none can't be downloaded: `Offline`.
    public var bodies: [Uuid: Body] = [:]
    /// The bodies asked for, in order, with whether remote content was
    /// allowed.
    public var bodyRequests: [(mailboxID: Uuid, messageID: Uuid, allowRemote: Bool)] {
        lock.withLock { _bodyRequests }
    }
    private var _bodyRequests: [(mailboxID: Uuid, messageID: Uuid, allowRemote: Bool)] = []
    /// `body` runs off the main actor, so two can run at once.
    private let lock = NSLock()
    /// Runs before each body is given, once it has been read, as a slow download would.
    public var onBody: @Sendable () async -> Void = {}
    /// The parts `part` serves, by Message ID and part number.
    public var parts: [Uuid: [String: Part]] = [:]

    /// What each attachment holds, by Message and part. One with none here is `NotFound`.
    public var attachmentsHeld: [Uuid: [String: Data]] {
        get { lock.withLock { _attachmentsHeld } }
        set { lock.withLock { _attachmentsHeld = newValue } }
    }
    private var _attachmentsHeld: [Uuid: [String: Data]] = [:]
    /// Those that are on this Device, by Message. One that is asked for joins them.
    public var partsHere: [Uuid: Set<String>] {
        get { lock.withLock { _partsHere } }
        set { lock.withLock { _partsHere = newValue } }
    }
    private var _partsHere: [Uuid: Set<String>] = [:]
    public var downloading: [AttachmentDownload] = []
    /// What asking for one that isn't here fails with.
    public var downloadError: EngineError? {
        get { lock.withLock { _downloadError } }
        set { lock.withLock { _downloadError = newValue } }
    }
    private var _downloadError: EngineError?
    /// Runs before each that isn't here is given, as its download does.
    public var onDownload: @Sendable () async -> Void = {}
    /// The parts asked for that weren't here, and those cancelled, in order.
    public var downloaded: [String] { lock.withLock { _downloaded } }
    private var _downloaded: [String] = []
    public var cancelled: [String] { lock.withLock { _cancelled } }
    private var _cancelled: [String] = []

    public override func attachmentsHere(
        mailboxId: Uuid, messageId: Uuid, raw: String
    ) throws -> [String] {
        Array(partsHere[messageId] ?? [])
    }

    public override func attachmentDownloads() -> [AttachmentDownload] { downloading }

    public override func copyAttachment(
        mailboxId: Uuid, messageId: Uuid, raw: String, part: String, to: String
    ) async throws {
        if partsHere[messageId]?.contains(part) != true {
            lock.withLock { _downloaded.append(part) }
            await onDownload()
            if lock.withLock({ _cancelled.contains(part) }) { throw EngineError.Cancelled }
            if let downloadError { throw downloadError }
        }
        guard let holds = attachmentsHeld[messageId]?[part] else { throw EngineError.NotFound }
        guard !FileManager.default.fileExists(atPath: to) else {
            throw EngineError.Bug(reason: "there is a file there")
        }
        try holds.write(to: URL(filePath: to))
        lock.withLock { _ = _partsHere[messageId, default: []].insert(part) }
    }

    public override func cancelAttachment(
        mailboxId: Uuid, messageId: Uuid, raw: String, part: String
    ) {
        lock.withLock { _cancelled.append(part) }
    }

    public override func thread(mailboxId: Uuid, threadId: Uuid) throws -> [Message] {
        lock.withLock { _threads[[mailboxId, threadId]] ?? [] }
    }

    public override func body(
        mailboxId: Uuid, messageId: Uuid, allowRemote: Bool
    ) async throws -> Body {
        lock.withLock { _bodyRequests.append((mailboxId, messageId, allowRemote)) }
        let found = mailboxId == mailbox.id ? bodies[messageId] : moreBodies[[mailboxId, messageId]]
        await onBody()
        guard let body = found else { throw EngineError.Offline }
        return body
    }

    public override func part(
        mailboxId: Uuid, messageId: Uuid, part: String
    ) async throws -> Part {
        guard mailboxId == mailbox.id, let found = parts[messageId]?[part] else {
            throw EngineError.NotFound
        }
        return found
    }
}

/// A second Workspace's Mailbox, with the usual Labels and its first sync done.
public struct SecondMailbox {
    public let mailbox: Mailbox
    public let inbox = aLabel("Inbox", .inbox)
    public let archive = aLabel("Archive", .archive)
    public let sent = aLabel("Sent", .sent)
    public let drafts = aLabel("Drafts", .drafts)
    public let junk = aLabel("Junk", .junk)
    public let trash = aLabel("Trash", .trash)

    public init(_ address: String = "hello@posthouse.example") {
        mailbox = Mailbox(id: UUID(), workspaceId: UUID(), primaryAddress: address, version: 1)
    }

    public func view(of label: MailLabel) -> MailView {
        MailView(mailboxId: mailbox.id, labelId: label.id)
    }

    /// As once the engine has it. `more` are Labels that the person made.
    public func join(_ engine: FakeEngine, more: [MailLabel] = []) {
        engine.moreMailboxes = [
            (mailbox, [inbox, archive, sent, drafts, junk, trash] + more)
        ]
        engine.syncedMailboxes = [mailbox.id]
    }
}

/// The second a body must be on screen, which ends when the test says.
public final class ReadingTime: @unchecked Sendable {
    private let lock = NSLock()
    private var waiting: [Int: CheckedContinuation<Void, any Error>] = [:]
    private var _begun = 0
    /// The last wait that had begun by the time the second was up.
    private var ended = 0
    private var _cancelled = 0

    public init() {}

    /// How many waits have begun, and how many were cancelled.
    public var begun: Int { lock.withLock { _begun } }
    public var cancelled: Int { lock.withLock { _cancelled } }

    public func wait() async throws {
        let id = lock.withLock { () -> Int in
            _begun += 1
            return _begun
        }
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation {
                (continuation: CheckedContinuation<Void, any Error>) in
                lock.withLock { () -> Void in
                    if Task.isCancelled {
                        _cancelled += 1
                        continuation.resume(throwing: CancellationError())
                    } else if id <= ended {
                        // The test saw it begin, and ended it before it got here.
                        continuation.resume()
                    } else {
                        waiting[id] = continuation
                    }
                }
            }
        } onCancel: {
            lock.withLock { () -> Void in
                guard let continuation = waiting.removeValue(forKey: id) else { return }
                _cancelled += 1
                continuation.resume(throwing: CancellationError())
            }
        }
    }

    /// The second is up for every wait that has begun.
    public func end() {
        lock.withLock {
            ended = _begun
            for continuation in waiting.values { continuation.resume() }
            waiting = [:]
        }
    }
}

/// A pause that lasts until the test ends it.
public final class ManualPause: @unchecked Sendable {
    private let lock = NSLock()
    private var waiting: [UUID: CheckedContinuation<Void, any Error>] = [:]

    public init() {}

    /// How many are waiting now.
    public var count: Int { lock.withLock { waiting.count } }

    public func wait() async throws {
        let id = UUID()
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                lock.withLock { waiting[id] = continuation }
                if Task.isCancelled { end(id) }
            }
        } onCancel: {
            end(id)
        }
    }

    private func end(_ id: UUID) {
        lock.withLock { waiting.removeValue(forKey: id) }?.resume(throwing: CancellationError())
    }

    /// Ends every wait.
    public func end() {
        let all = lock.withLock {
            defer { waiting = [:] }
            return waiting.values
        }
        for continuation in all { continuation.resume() }
    }
}

/// A Label, one that a person made unless it is given a role.
public func aLabel(_ name: String, _ role: LabelRole? = nil) -> MailLabel {
    MailLabel(id: UUID(), version: 1, name: name, role: role)
}

/// A Message from Ada to joel@example.com, `FakeEngine`'s primary address.
public func aMessage(
    threadID: Uuid = UUID(),
    receivedAt: Date = .now,
    from: Person = Person(name: "Ada Lovelace", address: "ada@example.org"),
    subject: String = "Hello",
    raw: String = "one",
    labels: [Uuid] = [],
    flags: [Flag] = [],
    attachments: [Attachment] = []
) -> Message {
    Message(
        id: UUID(), threadId: threadID, version: 1, raw: raw, size: 100, receivedAt: receivedAt,
        date: receivedAt, from: [from], to: [Person(name: nil, address: "joel@example.com")],
        cc: [], replyTo: [], subject: subject, messageId: nil, snippet: "Hi there",
        attachments: attachments, labels: labels, flags: flags)
}

/// A reply to Ada, with what she wrote under it.
public func aReply(
    to: String = "Ada Lovelace <ada@example.org>", subject: String = "Re: Hello",
    html: String = "<p>Shall we say one o’clock?</p>", hasRemoteContent: Bool = false,
    isShortened: Bool = false
) -> OpenDraft {
    OpenDraft(
        id: UUID(),
        content: DraftContent(to: to, cc: "", bcc: "", subject: subject, text: ""),
        quote: Quote(
            attribution: "On 28 Dec 2026 at 10:04, Ada Lovelace <ada@example.org> wrote:",
            html: "<!DOCTYPE html><html><body>\(html)</body></html>",
            hasRemoteContent: hasRemoteContent, isShortened: isShortened))
}

/// What Ada wrote, forwarded with these files.
public func aForward(
    files: [String] = ["Plans.pdf", "Notes.txt"], leftOut: [LeftOutFile] = [],
    html: String = "<p>Shall we say one o’clock?</p>"
) -> OpenDraft {
    OpenDraft(
        id: UUID(),
        content: DraftContent(to: "", cc: "", bcc: "", subject: "Fwd: Hello", text: ""),
        files: files.map {
            AttachedFile(
                id: UUID(), name: $0, contentType: "application/octet-stream", size: 2_400_000)
        },
        quote: Quote(
            attribution: """
                ---------- Forwarded message ----------
                From: Ada Lovelace <ada@example.org>
                Date: 28 Dec 2026 at 10:04
                Subject: Hello
                To: Joel <joel@example.com>
                """,
            html: "<!DOCTYPE html><html><body>\(html)</body></html>", hasRemoteContent: false,
            isShortened: false),
        leftOut: leftOut)
}

/// A Session signed in to a `FakeEngine`, with its tokens in an in-memory
/// Keychain, so a test never touches the real one.
@MainActor
public func aSignedInSession(engines: FakeEngines = FakeEngines()) throws -> (
    Session, FakeEngine, AsyncStream<EngineEvent>.Continuation
) {
    let keychain = TokenKeychain(accessGroup: "TEAMID.group", items: InMemorySecItems())
    try keychain.save(
        TokenPair(
            deviceId: UUID(), accessToken: "made-up-access",
            accessExpiresAt: "2026-12-05T12:00:00Z", refreshToken: "made-up-refresh",
            refreshExpiresAt: "2027-01-05T12:00:00Z"))
    let session = Session(
        settings: Session.Settings(
            dataDirectory: URL(fileURLWithPath: "/nonexistent/Engine"),
            serverURL: "https://posthouse.invalid",
            app: AppVersion(platform: .mac, version: "0.1.0", build: "1")
        ),
        keychain: keychain,
        report: { _, _ in },
        makeAuth: { _, _ in FakeAuth() },
        open: engines.open
    )
    session.restore()
    guard let opened = engines.opened else { fatalError("a saved pair opens the engine") }
    return (session, opened.engine, opened.events)
}

/// The Keychain's item calls, holding one item in memory.
final class InMemorySecItems: SecItems, @unchecked Sendable {
    private let lock = NSLock()
    private var stored: Data?

    func copyMatching(_ query: [String: Any]) -> (OSStatus, Data?) {
        lock.withLock { stored.map { (errSecSuccess, $0) } ?? (errSecItemNotFound, nil) }
    }

    func update(_ query: [String: Any], _ attributes: [String: Any]) -> OSStatus {
        lock.withLock {
            guard stored != nil else { return errSecItemNotFound }
            stored = attributes[kSecValueData as String] as? Data
            return errSecSuccess
        }
    }

    func add(_ attributes: [String: Any]) -> OSStatus {
        lock.withLock {
            guard stored == nil else { return errSecDuplicateItem }
            stored = attributes[kSecValueData as String] as? Data
            return errSecSuccess
        }
    }

    func delete(_ query: [String: Any]) -> OSStatus {
        lock.withLock {
            guard stored != nil else { return errSecItemNotFound }
            stored = nil
            return errSecSuccess
        }
    }
}
