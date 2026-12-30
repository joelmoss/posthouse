#if canImport(AppKit)
import AppKit
#endif
import Foundation
import Network
import Observation

/// Whether the app is signed in, and the engine it runs while it is.
///
/// It keeps the token pair in the Keychain, opens and starts the engine with
/// it, and returns to sign-in when the engine signs out. Mail an earlier
/// sign-in left is opened only for a User known to be the same one, and a
/// sign-in deletes it only once the person says so. The app shows `state` and
/// `status`, and reports what `report` gets.
@MainActor
@Observable
public final class Session {
    /// What the engine needs besides the tokens.
    public struct Settings: Sendable {
        /// The engine's own directory, deleted on sign-out.
        public var dataDirectory: URL
        /// Such as `https://posthouse.email`.
        public var serverURL: String
        public var app: AppVersion

        public init(dataDirectory: URL, serverURL: String, app: AppVersion) {
            self.dataDirectory = dataDirectory
            self.serverURL = serverURL
            self.app = app
        }

        /// One server's settings, with its engine in its own folder under
        /// `applicationSupport/Engine`, so builds that use different servers
        /// never share mail.
        public init(serverURL: String, app: AppVersion, applicationSupport: URL) {
            self.init(
                dataDirectory: applicationSupport
                    .appending(path: "Engine", directoryHint: .isDirectory)
                    .appending(path: Posthouse.host(of: serverURL), directoryHint: .isDirectory),
                serverURL: serverURL,
                app: app
            )
        }
    }

    public enum State: Equatable, Sendable {
        /// Show sign-in, with a line saying why when there is one.
        case signedOut(SignedOutNotice?)
        case signedIn
        /// A newer Posthouse has used the mail kept here, which this version
        /// can't open. The mail and the tokens are kept for when the app is
        /// updated, so nothing here can sign out.
        case needsUpdate
        /// The mail kept here wouldn't open at launch. It and the tokens are
        /// kept until it opens, or the person has it deleted: `mailProblem`
        /// says what went wrong last.
        case mailWontOpen
    }

    /// Opens an engine, as `Engine.open` does. Tests open a fake.
    public typealias OpenEngine = @Sendable (
        EngineConfig,
        TokenPair,
        @escaping @Sendable (TokenPair) throws -> Void,
        @escaping @Sendable (LogLevel, String) -> Void
    ) throws -> (Engine, AsyncStream<EngineEvent>)

    /// Makes an `Auth`, as its own `init` does. Tests make a fake.
    public typealias MakeAuth = @Sendable (_ serverURL: String, AppVersion) throws -> Auth

    public private(set) var state: State = .signedOut(nil)
    public private(set) var status: SyncStatus = .idle
    /// The Views the engine last said changed. Each change is numbered, so
    /// the same Views changing again is still a change.
    public private(set) var viewsChange = ViewsChange(serial: 0, views: [])
    /// Goes up each time a large upload has got further.
    public private(set) var uploadsChange = 0
    /// Goes up each time the download of an attachment has begun, got further or ended.
    public private(set) var downloadsChange = 0
    /// The running engine, while signed in.
    public private(set) var engine: Engine?
    /// The changes the engine gave up that the person hasn't been told of, oldest first.
    public private(set) var droppedActions: [DroppedAction] = []
    /// The last of them the person has dismissed, which the store may not have forgotten yet.
    @ObservationIgnored private var dismissedUpTo: Int64 = 0
    /// A sign-out is on its way, so another can't start, and no change is taken, since it could be
    /// deleted without a warning.
    public private(set) var isSigningOut = false
    /// Someone has signed in where mail is kept that isn't known to be
    /// theirs. Set until `deleteKeptMailAndSignIn()` or `cancelSignIn()`
    /// answers.
    public private(set) var keptMail: KeptMail?
    /// What went wrong last, in `mailWontOpen`.
    public private(set) var mailProblem = MailProblem.wontOpen
    /// What is being tried now, in `mailWontOpen`, so nothing else can start.
    public private(set) var mailRepair: MailRepair?
    /// When the person's last try failed, in `mailWontOpen`. Each is a new
    /// time, so the same failure again still shows.
    public private(set) var lastFailedTry: Date?

    /// What the person does to mail.
    @ObservationIgnored public private(set) lazy var actions = MailActions(session: self)

    @ObservationIgnored public let settings: Settings
    @ObservationIgnored private let keychain: TokenKeychain
    @ObservationIgnored public let report: @Sendable (LogLevel, String) -> Void
    @ObservationIgnored private let openEngine: OpenEngine
    @ObservationIgnored private let newAuth: MakeAuth
    /// The sign-in `keptMail` holds up. Not in the Keychain, so the next
    /// launch can't open the kept mail with it.
    @ObservationIgnored private var heldSignIn: SignIn?

    /// A sign-in that has no engine yet, and the User and History the server
    /// says it is in, for the store the engine opens.
    private struct SignIn {
        var tokens: TokenPair
        var signedIn: SignedIn
    }
    /// The pair a launch couldn't open the mail with, in `mailWontOpen`.
    @ObservationIgnored private var unopened: TokenPair?
    /// The launch clearing what earlier deletes left. A delete waits for it, so the two never work
    /// on the same files.
    @ObservationIgnored private var cleanUp: Task<Void, Never>?
    /// Where a delete left mail that would neither go nor go back.
    @ObservationIgnored private var movedAside: URL?
    /// Deletes a store's file. Tests make it fail.
    @ObservationIgnored var removeStore = DataDirectory.removeStore
    /// Watches the network while the engine runs.
    @ObservationIgnored private var network: NWPathMonitor?
    /// Whether the monitor has said how the network is yet.
    @ObservationIgnored private var networkSeen = false
    /// The interfaces the network last used, or nil while it is down. A
    /// set, since the same interfaces in a new order aren't a new network.
    @ObservationIgnored private var networkInterfaces: Set<String>?
    /// The sign-in ended before a change the person made could join the outbox, so the engine's
    /// count hasn't got it.
    @ObservationIgnored private var missedChange = false
    /// The engine started with a loss still kept: this launch has the tokens of the sign-in that
    /// lost it, or the app quit as someone signed in again, before it could forget it.
    @ObservationIgnored private var startedWithLoss = false
    /// How many changes the person agreed to lose by signing out, or nil if nobody could tell.
    @ObservationIgnored private var agreedToLose: Int? = 0
    /// The sign-in ended as the person was signing out, and they had agreed to lose changes that
    /// nobody could count, so one that finishes later is no news.
    @ObservationIgnored private var agreedToLoseAny = false
    /// Where the Mac says it woke from sleep.
    @ObservationIgnored private let wakes: NotificationCenter
    /// Listens on `wakes` while the engine runs.
    @ObservationIgnored private var wakeObserver: NSObjectProtocol?

    public init(
        settings: Settings,
        keychain: TokenKeychain,
        report: @escaping @Sendable (LogLevel, String) -> Void,
        wakes: NotificationCenter = Session.systemWakes,
        makeAuth: @escaping MakeAuth = { url, app in try Auth(serverUrl: url, app: app) },
        open: @escaping OpenEngine = { config, tokens, saveTokens, log in
            try Engine.open(config: config, tokens: tokens, saveTokens: saveTokens, log: log)
        }
    ) {
        self.settings = settings
        self.keychain = keychain
        self.report = report
        self.wakes = wakes
        self.openEngine = open
        self.newAuth = makeAuth
    }

    /// The center the system posts its wake from sleep to.
    public static var systemWakes: NotificationCenter {
        #if canImport(AppKit)
        NSWorkspace.shared.notificationCenter
        #else
        NotificationCenter.default
        #endif
    }

    /// At launch: opens the engine with the saved pair, or shows sign-in
    /// when there is none.
    public func restore() {
        let directory = settings.dataDirectory
        cleanUp = Task.detached(priority: .utility) { [report] in
            DataDirectory.finishDeleting(directory, report: report)
        }
        let tokens: TokenPair?
        do {
            tokens = try keychain.read()
        } catch {
            report(.error, String(describing: error))
            state = .signedOut(.keychainFailed)
            return
        }
        guard let tokens else {
            state = .signedOut(keptLoss.map { .deviceRevoked(lost: $0.count.map(Int.init)) })
            return
        }
        openAtLaunch(with: tokens)
    }

    /// After `Auth` signs in: opens the engine, keeps the pair, then starts
    /// the engine. Mail kept here that isn't known to be this User's holds the
    /// sign-in up, in `keptMail`, until the person says what to do. Nothing is
    /// deleted before that, whatever fails.
    ///
    /// Throws, and stays signed out, when the server can't say who signed in,
    /// or when the Keychain won't let an older pair go or keep the new one:
    /// without it the next launch couldn't sign in.
    public func signIn(with tokens: TokenPair) async throws {
        // The engine tells the store this sign-in's History. An older pair left in the Keychain is
        // from before it: if the new pair then weren't kept, the next launch would use the old one,
        // be told its Device was revoked, and delete the store.
        do {
            try keychain.delete()
        } catch {
            report(.error, String(describing: error))
            abandon(tokens)
            throw error
        }
        let kept: KeptStore
        do {
            try putMailBack(device: nil)
            kept = try await makeAuth().keptStore(
                dataDir: settings.dataDirectory.path, tokens: tokens)
        } catch {
            abandon(tokens)
            if case EngineError.StoreTooNew = error {
                needUpdate()
                return
            }
            throw error
        }
        switch kept {
        case .usable(let signedIn):
            let signIn = SignIn(tokens: tokens, signedIn: signedIn)
            do {
                try openAndKeep(signIn)
            } catch EngineError.StoreNotConfirmed {
                // It changed, or stopped reading, since it was checked.
                hold(signIn, for: .unreadable)
            } catch {
                abandon(tokens)
                throw error
            }
        case .someoneElses(let signedIn, let addresses):
            hold(
                SignIn(tokens: tokens, signedIn: signedIn),
                for: .someoneElses(addresses: addresses))
        case .unreadable(let signedIn):
            hold(SignIn(tokens: tokens, signedIn: signedIn), for: .unreadable)
        }
    }

    /// Deletes the kept mail, as the person agreed to, then finishes the
    /// sign-in it held up. Throws, keeping that mail, when it won't delete.
    ///
    /// It tries to open the mail once more first, as `deleteMailAndSyncAgain` does. A newer version
    /// may have used it since the person was asked, and then nothing is deleted.
    public func deleteKeptMailAndSignIn() async throws {
        guard let signIn = releaseHeldSignIn() else { return }
        do {
            await cleanUp?.value
            // Another copy of the app moved it. What is back may not be what the person was asked
            // about, so signing in again asks.
            if try putMailBack(device: nil) { throw DataDirectory.MovedAside() }
            var opened: (Engine, AsyncStream<EngineEvent>)?
            do {
                opened = try await openAway(config(for: signIn.signedIn), signIn.tokens)
            } catch EngineError.StoreTooNew {
                abandon(signIn.tokens)
                needUpdate()
                return
            } catch {
                report(.warn, "still couldn't open the mail kept here for a sign-in: \(error)")
            }
            if let opened {
                try keep(opened, signIn.tokens)
                return
            }
            try await deleteDataDirectory(device: nil)
            // The notice may have said the mail was kept. It is gone now, whatever comes next.
            state = .signedOut(nil)
            try openAndKeep(signIn)
        } catch {
            abandon(signIn.tokens)
            throw error
        }
    }

    /// Keeps the kept mail, and gives up the sign-in it held up. Signing in
    /// again looks at the mail again.
    public func cancelSignIn() {
        guard let signIn = releaseHeldSignIn() else { return }
        abandon(signIn.tokens)
    }

    /// Deletes the data directory away from the main actor, once the launch's clean-up is done.
    private func deleteDataDirectory(device: UUID?) async throws {
        await cleanUp?.value
        let directory = settings.dataDirectory
        do {
            try await Task.detached { [removeStore, report] in
                try DataDirectory.delete(
                    directory, device: device, removeStore: removeStore, report: report)
            }.value
        } catch let error as DataDirectory.NotPutBack {
            movedAside = error.aside
            report(.error, "couldn't delete the mail kept here, nor put it back: \(error.code)")
            throw error
        } catch let error as DataDirectory.MovedAside {
            report(.warn, "another copy of the app moved the mail kept here, so it is left")
            throw error
        } catch {
            report(.error, "couldn't delete the mail kept here: \((error as NSError).code)")
            throw error
        }
    }

    /// Puts back mail that a delete moved aside and couldn't delete, and says whether there was any.
    /// Before that nothing may open the engine, which would make a new store in its place.
    ///
    /// `device` is whose tokens will open it without the server saying whose it is. Only mail that
    /// was beside them goes back. With `nil`, for a sign-in, any does.
    @discardableResult
    private func putMailBack(device: UUID?) throws(DataDirectory.NotPutBack) -> Bool {
        do {
            let isBack = try DataDirectory.putBack(
                settings.dataDirectory, device: device, known: movedAside, report: report)
            movedAside = nil
            return isBack
        } catch {
            movedAside = error.aside
            report(.error, "couldn't put the mail kept here back: \(error.code)")
            throw error
        }
    }

    private func hold(_ signIn: SignIn, for mail: KeptMail) {
        heldSignIn = signIn
        keptMail = mail
    }

    private func releaseHeldSignIn() -> SignIn? {
        defer {
            heldSignIn = nil
            keptMail = nil
        }
        return heldSignIn
    }

    /// Signs out a Device whose engine never started, so it isn't left on the
    /// website's list. If that fails, it drops off once its tokens expire.
    private func abandon(_ tokens: TokenPair) {
        guard let auth = try? makeAuth() else { return }
        Task { try? await auth.signOut(tokens: tokens) }
    }

    /// Opens the engine only if the store is this User's or new, and keeps
    /// the pair only once it has.
    private func openAndKeep(_ signIn: SignIn) throws {
        let opened: (Engine, AsyncStream<EngineEvent>)
        do {
            opened = try openEngine(
                config(for: signIn.signedIn), signIn.tokens, saveTokens, report)
        } catch EngineError.StoreTooNew {
            abandon(signIn.tokens)
            needUpdate()
            return
        } catch {
            report(.error, "couldn't open the engine for a sign-in: \(error)")
            throw error
        }
        try keep(opened, signIn.tokens)
    }

    /// Keeps the pair of a sign-in whose engine has opened, then starts the engine.
    private func keep(
        _ opened: (Engine, AsyncStream<EngineEvent>), _ tokens: TokenPair
    ) throws {
        do {
            try keychain.save(tokens)
        } catch {
            report(.error, String(describing: error))
            throw error
        }
        // Only now has someone signed in again. A launch hasn't, though it may open the engine with
        // the tokens of a sign-in that has ended.
        keepLoss(nil)
        run(opened)
    }

    private func needUpdate() {
        report(.warn, "a newer version has used the store, so it is left until an update")
        state = .needsUpdate
    }

    /// How many changes haven't reached the server, which signing out would lose, or nil if the
    /// store couldn't say.
    public var unsentActions: Int? {
        guard let engine else { return 0 }
        do {
            return Int(try engine.unsentActions())
        } catch EngineError.SignedOut {
            // The store has gone, so there is nothing left to lose.
            return 0
        } catch {
            report(.error, "couldn't count the changes waiting: \(error)")
            return nil
        }
    }

    /// Whether a message waits to be sent. If the store can't say, one may.
    public var hasMessageWaiting: Bool {
        guard let engine else { return false }
        do {
            return try engine.mailboxes().contains { mailbox in
                guard let drafts = try engine.systemLabels(of: mailbox.id).drafts else {
                    return false
                }
                let view = MailView(mailboxId: mailbox.id, labelId: drafts)
                let count = try engine.rowCount(view: view)
                return try engine.rows(view: view, offset: 0, limit: count)
                    .contains(where: \.isSending)
            }
        } catch EngineError.SignedOut {
            // The store has gone, and the message with it.
            return false
        } catch {
            report(.error, "couldn't see whether a message waits to be sent: \(error)")
            return true
        }
    }

    /// The person has read why each change was given up.
    public func dismissDroppedActions() {
        guard let engine, let last = droppedActions.last else { return }
        dismissedUpTo = last.position
        droppedActions = []
        Task {
            do {
                try await engine.forgetDroppedActions(position: last.position)
            } catch EngineError.SignedOut {
                // They went with the rest.
            } catch {
                report(.error, "couldn't forget the changes given up: \(error)")
            }
        }
    }

    /// Reads them again, as once a message that wasn't sent has been sent after all.
    func reviewDroppedActions() {
        if !droppedActions.isEmpty, let engine { readDroppedActions(from: engine) }
    }

    private func readDroppedActions(from engine: Engine) {
        do {
            droppedActions = try engine.droppedActions().filter { $0.position > dismissedUpTo }
        } catch {
            report(.error, "couldn't read the changes given up: \(error)")
        }
    }

    /// Each Mailbox's primary address, for a line that has to say which one it is about. None while
    /// there is only one.
    public var addressesToTellApart: [Uuid: String] {
        guard let mailboxes = try? engine?.mailboxes(), mailboxes.count > 1 else { return [:] }
        return Dictionary(uniqueKeysWithValues: mailboxes.compactMap { mailbox in
            mailbox.primaryAddress.map { (mailbox.id, $0) }
        })
    }

    /// Whether there is a sign-in to end, and no sign-out on its way.
    public var canSignOut: Bool { engine != nil && !isSigningOut }

    /// Whether a change to mail would be kept.
    public var takesChanges: Bool { engine != nil && !isSigningOut }

    /// Signs this Device out. The engine deletes its data, then its
    /// `signedOut` event returns the app to sign-in and deletes the tokens.
    /// Throws `Offline` when the server can't be reached, keeping everything,
    /// so the person can try again.
    ///
    /// `warnedOf` is how many unsent changes the person agreed to lose, or nil
    /// if they were told that nobody could tell. With more to lose now, it
    /// does nothing and returns false: ask again.
    public func signOut(warnedOf: Int?) async throws -> Bool {
        guard let engine, canSignOut else { return true }
        // From here on no change is taken, so the count is the last word.
        isSigningOut = true
        agreedToLose = warnedOf
        await actions.finish()
        guard !Self.mustAskAgain(warnedOf: warnedOf, now: unsentActions) else {
            isSigningOut = false
            return false
        }
        do {
            try await engine.signOut()
            // Still signing out, until the engine's event says that it has.
            return true
        } catch EngineError.SignedOut {
            // Signed out already, by the server. The same event says so.
            throw EngineError.SignedOut
        } catch {
            isSigningOut = false
            if case EngineError.Bug = error {
                report(.error, "couldn't sign out: \(error)")
            }
            throw error
        }
    }

    /// Whether there is more to lose now than the person was warned of. One told that nobody can
    /// tell has been warned of anything.
    static func mustAskAgain(warnedOf: Int?, now: Int?) -> Bool {
        guard let warnedOf else { return false }
        guard let now else { return true }
        return now > warnedOf
    }

    /// A web view for an open Message's body, while signed in.
    public func makeMessageWebView(
        for messageID: Uuid, in mailboxID: Uuid, openURL: @escaping @MainActor (URL) -> Void
    ) -> MessageWebView? {
        guard let engine else { return nil }
        return MessageWebView(
            mailboxID: mailboxID, messageID: messageID, engine: engine, report: report,
            openURL: openURL)
    }

    /// A web view for the message that a draft quotes, given what the engine calls the draft.
    public func makeQuoteWebView(for draftID: Uuid, in mailboxID: Uuid) -> MessageWebView? {
        guard let engine else { return nil }
        return MessageWebView(quotedBy: draftID, in: mailboxID, engine: engine, report: report)
    }

    /// An `Auth` for this session's server, to sign in with.
    public func makeAuth() throws -> Auth {
        try newAuth(settings.serverURL, settings.app)
    }

    /// `signedIn` is who has just signed in, or `nil` at launch.
    private func config(for signedIn: SignedIn?) -> EngineConfig {
        EngineConfig(
            dataDir: settings.dataDirectory.path,
            serverUrl: settings.serverURL,
            app: settings.app,
            signedIn: signedIn
        )
    }

    /// Keeps each refreshed pair before the engine uses it. A save the
    /// Keychain refuses is an error, not only the engine's warning: with this
    /// class it means something is misconfigured (ADR 0023).
    private var saveTokens: @Sendable (TokenPair) throws -> Void {
        { [keychain, report] pair in
            do {
                try keychain.save(pair)
            } catch {
                report(.error, String(describing: error))
                throw error
            }
        }
    }

    /// Opens the engine with the pair kept beside the store. One that won't
    /// open is kept, whatever the reason: it may pass, and the store may hold
    /// what the server doesn't.
    private func openAtLaunch(with tokens: TokenPair) {
        do {
            try putMailBack(device: tokens.deviceId)
            run(try openEngine(config(for: nil), tokens, saveTokens, report))
        } catch EngineError.StoreTooNew {
            needUpdate()
        } catch {
            if error is DataDirectory.NotPutBack {
                mailProblem = .wontPutBack
            } else {
                report(.error, "couldn't open the mail kept here, so it is left: \(error)")
            }
            unopened = tokens
            state = .mailWontOpen
        }
    }

    /// Tries again to open the mail that wouldn't at launch.
    public func openMailAgain() async {
        guard let tokens = unopened, mailRepair == nil else { return }
        let afresh = mailProblem == .wontStartAfresh
        let what = afresh ? "a new store" : "the mail kept here"
        await repair(.tryingAgain) {
            do {
                if !afresh { try self.putMailBack(device: tokens.deviceId) }
                try await self.openAgain(with: tokens)
                return nil
            } catch is DataDirectory.NotPutBack {
                return .wontPutBack
            } catch {
                self.report(.warn, "still couldn't open \(what): \(error)")
                return afresh ? .wontStartAfresh : .wontOpen
            }
        }
    }

    /// Deletes the mail that wouldn't open, as the person agreed to, then
    /// syncs afresh with the same tokens. Mail that won't delete is all kept.
    ///
    /// It tries to open the mail once more first. What stopped it may have passed, and then
    /// nothing is deleted. Nor is it when a newer version turns out to have used it.
    public func deleteMailAndSyncAgain() async {
        guard let tokens = unopened, mailRepair == nil else { return }
        await repair(.deleting) {
            do {
                try self.putMailBack(device: tokens.deviceId)
                try await self.openAgain(with: tokens)
                return nil
            } catch is DataDirectory.NotPutBack {
                return .wontPutBack
            } catch {
                self.report(.warn, "still couldn't open the mail kept here: \(error)")
            }
            do {
                try await self.deleteDataDirectory(device: tokens.deviceId)
            } catch {
                return error is DataDirectory.NotPutBack ? .wontPutBack : .wontDelete
            }
            // Nothing goes back in its place, here or in a later try: that would be other mail.
            do {
                try await self.openAgain(with: tokens)
                return nil
            } catch {
                self.report(
                    .error, "deleted the mail kept here, then couldn't open a new store: \(error)")
                return .wontStartAfresh
            }
        }
    }

    /// Runs `work`, and shows what it says went wrong, if anything did. A
    /// failure waits for a moment, or a quick one would look like nothing
    /// had been tried.
    private func repair(_ what: MailRepair, _ work: () async -> MailProblem?) async {
        mailRepair = what
        let began = ContinuousClock.now
        if let problem = await work() {
            try? await Task.sleep(until: began + .milliseconds(600))
            mailProblem = problem
            lastFailedTry = .now
        }
        mailRepair = nil
    }

    /// Opens the engine away from the main actor, since a locked store is waited for.
    private func openAway(
        _ config: EngineConfig, _ tokens: TokenPair
    ) async throws -> (Engine, AsyncStream<EngineEvent>) {
        try await Task.detached { [openEngine, saveTokens, report] in
            try openEngine(config, tokens, saveTokens, report)
        }.value
    }

    /// Throws if the engine won't open. A newer version's store asks for an update instead.
    private func openAgain(with tokens: TokenPair) async throws {
        do {
            run(try await openAway(config(for: nil), tokens))
        } catch EngineError.StoreTooNew {
            needUpdate()
        }
        unopened = nil
    }

    private func run(_ opened: (Engine, AsyncStream<EngineEvent>)) {
        let (engine, events) = opened
        self.engine = engine
        // Until the engine says otherwise: nothing has synced yet.
        status = .syncing
        // Each store counts its own.
        dismissedUpTo = 0
        missedChange = false
        startedWithLoss = keptLoss != nil
        readDroppedActions(from: engine)
        listen(to: events, from: engine)
        watchNetwork(for: engine)
        watchWakes(for: engine)
        engine.start()
        state = .signedIn
    }

    /// Hears the engine until it signs out. The loop holds the engine, so it
    /// ends there, letting the engine go as `signedOut` requires. An event
    /// from an engine that is no longer the session's is ignored.
    private func listen(to events: AsyncStream<EngineEvent>, from engine: Engine) {
        Task { [weak self] in
            for await event in events {
                guard let self, self.engine === engine else { return }
                self.handle(event)
                if case .signedOut = event { return }
            }
        }
    }

    /// When the network comes back, or moves, as from Wi-Fi to Ethernet,
    /// the engine syncs and reconnects at once, rather than after its
    /// backoff, which can be up to 5 minutes.
    private func watchNetwork(for engine: Engine) {
        network?.cancel()
        networkSeen = false
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            let interfaces: Set<String>? =
                path.status == .satisfied ? Set(path.availableInterfaces.map(\.name)) : nil
            Task { @MainActor in
                guard let self, self.engine === engine else { return }
                // The first update only says how the network is at the start.
                if self.networkSeen, let interfaces, interfaces != self.networkInterfaces {
                    engine.networkChanged()
                }
                self.networkSeen = true
                self.networkInterfaces = interfaces
            }
        }
        monitor.start(queue: DispatchQueue(label: "email.posthouse.network"))
        network = monitor
    }

    /// The engine's waits don't count time asleep, so after a sleep it
    /// checks the clock: a retry whose time passed happens at once.
    private func watchWakes(for engine: Engine) {
        stopWatchingWakes()
        #if canImport(AppKit)
        wakeObserver = wakes.addObserver(
            forName: NSWorkspace.didWakeNotification, object: nil, queue: .main
        ) { [weak self, weak engine] _ in
            // Weak, so an observer left behind holds nothing alive.
            MainActor.assumeIsolated {
                guard let self, let engine, self.engine === engine else { return }
                engine.woke()
            }
        }
        #endif
    }

    private func stopWatchingWakes() {
        if let wakeObserver { wakes.removeObserver(wakeObserver) }
        wakeObserver = nil
    }

    private func handle(_ event: EngineEvent) {
        switch event {
        case .viewsChanged(let views):
            viewsChange = ViewsChange(serial: viewsChange.serial + 1, views: views)
        case .status(let status):
            self.status = status
            // The server took the tokens, so they are from after the loss. Only the first time: a
            // later loss may be on the disk before this hears of it.
            if startedWithLoss, status == .idle || status == .connecting {
                startedWithLoss = false
                keepLoss(nil)
            }
        case .uploadsChanged: uploadsChange += 1
        case .downloadsChanged: downloadsChange += 1
        case .actionsDropped:
            if let engine { readDroppedActions(from: engine) }
        case .signedOut(let reason):
            let notice = notice(for: reason)
            // The tokens go, so the next launch shows sign-in. The engine
            // has deleted its data, or kept it for the next sign-in.
            do {
                try keychain.delete()
            } catch {
                report(.error, String(describing: error))
            }
            engine = nil
            isSigningOut = false
            droppedActions = []
            network?.cancel()
            network = nil
            stopWatchingWakes()
            status = .idle
            state = .signedOut(notice)
        }
    }

    // MARK: - Changes lost with a sign-in

    /// What to say of the sign-in's end. Whatever the engine's reason, a loss nobody has been told
    /// of is said, such as one an earlier launch didn't get to.
    private func notice(for reason: SignedOutReason) -> SignedOutNotice? {
        let kept = keptLoss
        var loss = kept
        if case .deviceRevoked(let lost) = reason {
            // The engine kept this too, if it could.
            if loss == nil, lost != 0 { loss = LostChanges(count: lost) }
            if missedChange { loss = LostChanges(count: nil) }
        }
        agreedToLoseAny = isSigningOut && agreedToLose == nil
        // The person was signing out, and knew of these.
        if isSigningOut, let known = loss,
            !Self.mustAskAgain(warnedOf: agreedToLose, now: known.count.map(Int.init))
        {
            loss = nil
        }
        if loss != kept { keepLoss(loss) }

        if let loss { return .deviceRevoked(lost: loss.count.map(Int.init)) }
        switch reason {
        case .signedOut: return nil
        case .deviceRevoked: return .deviceRevoked(lost: 0)
        case .signInAgain: return .signInAgain
        }
    }

    /// A change the person made was refused because the sign-in has ended.
    func changeMissed() {
        missedChange = true
        if case .signedOut(.deviceRevoked) = state, !agreedToLoseAny {
            keepLoss(LostChanges(count: nil))
            state = .signedOut(.deviceRevoked(lost: nil))
        }
    }

    /// What was lost since the last sign-in, which the engine keeps beside the data directory.
    private var keptLoss: LostChanges? {
        PosthouseEngine.lostChanges(dataDir: settings.dataDirectory.path)
    }

    /// Keeps it for the next launch, or forgets it when it is nil.
    private func keepLoss(_ loss: LostChanges?) {
        let directory = settings.dataDirectory.path
        do {
            if let loss {
                try keepLostChanges(dataDir: directory, lost: loss)
            } else {
                try forgetLostChanges(dataDir: directory)
            }
        } catch {
            report(.error, "couldn't keep how many changes were lost: \(error)")
        }
    }
}

/// Views whose rows changed: new rows, or rows that changed or went.
public struct ViewsChange: Equatable, Sendable {
    /// One more than the change before.
    public var serial: Int
    public var views: [MailView]
}

/// Mail kept on this device that isn't known to be the User's signing in.
public enum KeptMail: Equatable, Sendable {
    /// Another User's, with its Mailboxes' primary addresses.
    case someoneElses(addresses: [String])
    /// It can't be read, or doesn't say whose it is. It may be anyone's.
    case unreadable
}

/// What went wrong last with mail that wouldn't open at launch.
public enum MailProblem: Equatable, Sendable {
    /// It won't open. All of it is still there.
    case wontOpen
    /// The person had it deleted, and it wouldn't go. All of it is still
    /// there.
    case wontDelete
    /// The person had it deleted, and it would neither go nor go back where
    /// it was. All of it is still there, and the next try or launch puts it back.
    case wontPutBack
    /// It was deleted, and the engine couldn't start afresh.
    case wontStartAfresh
}

/// What is being done about mail that wouldn't open at launch.
public enum MailRepair: Equatable, Sendable {
    case tryingAgain, deleting
}

/// Why the app is back at sign-in, for what it says there.
public enum SignedOutNotice: Equatable, Sendable {
    /// The website revoked this Device, or its sign-in ran out. `lost` is how many changes made
    /// here went with the store before the server said that it had them, or nil if some may have.
    case deviceRevoked(lost: Int?)
    /// The server no longer knows this sign-in, as after a restore from a
    /// backup. The mail kept here is still there.
    case signInAgain
    /// The Keychain couldn't read or keep the sign-in.
    case keychainFailed
}
