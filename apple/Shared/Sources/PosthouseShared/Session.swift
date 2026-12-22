#if canImport(AppKit)
import AppKit
#endif
import Foundation
import Network
import Observation

/// Whether the app is signed in, and the engine it runs while it is.
///
/// It keeps the token pair in the Keychain, opens and starts the engine with
/// it, and returns to sign-in when the engine signs out. The app shows
/// `state` and `status`, and reports what `report` gets.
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
    }

    /// Opens an engine, as `Engine.open` does. Tests open a fake.
    public typealias OpenEngine = @Sendable (
        EngineConfig,
        TokenPair,
        @escaping @Sendable (TokenPair) throws -> Void,
        @escaping @Sendable (LogLevel, String) -> Void
    ) throws -> (Engine, AsyncStream<EngineEvent>)

    public private(set) var state: State = .signedOut(nil)
    public private(set) var status: SyncStatus = .idle
    /// The Views the engine last said changed. Each change is numbered, so
    /// the same Views changing again is still a change.
    public private(set) var viewsChange = ViewsChange(serial: 0, views: [])
    /// The running engine, while signed in.
    public private(set) var engine: Engine?
    /// A sign-out is on its way, so another can't start.
    public private(set) var isSigningOut = false

    @ObservationIgnored public let settings: Settings
    @ObservationIgnored private let keychain: TokenKeychain
    @ObservationIgnored let report: @Sendable (LogLevel, String) -> Void
    @ObservationIgnored private let openEngine: OpenEngine
    /// Watches the network while the engine runs.
    @ObservationIgnored private var network: NWPathMonitor?
    /// Whether the monitor has said how the network is yet.
    @ObservationIgnored private var networkSeen = false
    /// The interfaces the network last used, or nil while it is down. A
    /// set, since the same interfaces in a new order aren't a new network.
    @ObservationIgnored private var networkInterfaces: Set<String>?
    /// Where the Mac says it woke from sleep.
    @ObservationIgnored private let wakes: NotificationCenter
    /// Listens on `wakes` while the engine runs.
    @ObservationIgnored private var wakeObserver: NSObjectProtocol?

    public init(
        settings: Settings,
        keychain: TokenKeychain,
        report: @escaping @Sendable (LogLevel, String) -> Void,
        wakes: NotificationCenter = Session.systemWakes,
        open: @escaping OpenEngine = { config, tokens, saveTokens, log in
            try Engine.open(config: config, tokens: tokens, saveTokens: saveTokens, log: log)
        }
    ) {
        self.settings = settings
        self.keychain = keychain
        self.report = report
        self.wakes = wakes
        self.openEngine = open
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
        let tokens: TokenPair?
        do {
            tokens = try keychain.read()
        } catch {
            report(.error, String(describing: error))
            state = .signedOut(.keychainFailed)
            return
        }
        guard let tokens else {
            state = .signedOut(nil)
            return
        }
        open(with: tokens)
    }

    /// After `Auth` signs in: keeps the pair, then opens the engine with it.
    /// Throws when the Keychain won't keep it, after reporting that, and
    /// stays signed out: without the pair the next launch couldn't sign in.
    public func signIn(with tokens: TokenPair) throws(TokenKeychainError) {
        do {
            try keychain.save(tokens)
        } catch {
            report(.error, String(describing: error))
            throw error
        }
        open(with: tokens)
    }

    /// Whether there is a sign-in to end, and no sign-out on its way.
    public var canSignOut: Bool { engine != nil && !isSigningOut }

    /// Signs this Device out. The engine deletes its data, then its
    /// `signedOut` event returns the app to sign-in and deletes the tokens.
    /// Throws `Offline` when the server can't be reached, keeping everything,
    /// so the person can try again.
    public func signOut() async throws {
        guard let engine, canSignOut else { return }
        isSigningOut = true
        defer { isSigningOut = false }
        do {
            try await engine.signOut()
        } catch let error as EngineError {
            if case .Bug = error {
                report(.error, "couldn't sign out: \(error)")
            }
            throw error
        }
    }

    /// A web view for an open Message's body, while signed in.
    public func makeMessageWebView(
        for messageID: Uuid, openURL: @escaping @MainActor (URL) -> Void
    ) -> MessageWebView? {
        guard let engine else { return nil }
        return MessageWebView(
            messageID: messageID, engine: engine, report: report, openURL: openURL)
    }

    /// An `Auth` for this session's server, to sign in with.
    public func makeAuth() throws -> Auth {
        try Auth(serverUrl: settings.serverURL, app: settings.app)
    }

    private func open(with tokens: TokenPair) {
        let config = EngineConfig(
            dataDir: settings.dataDirectory.path,
            serverUrl: settings.serverURL,
            app: settings.app
        )
        // Each refreshed pair is kept before the engine uses it. A save the
        // Keychain refuses is an error, not only the engine's warning: with
        // this class it means something is misconfigured (ADR 0023).
        let saveTokens: @Sendable (TokenPair) throws -> Void = {
            [keychain, report] pair in
            do {
                try keychain.save(pair)
            } catch {
                report(.error, String(describing: error))
                throw error
            }
        }
        let opened: (Engine, AsyncStream<EngineEvent>)
        do {
            opened = try openEngine(config, tokens, saveTokens, report)
        } catch EngineError.StoreTooNew {
            report(.warn, "a newer version has used the store, so it is left until an update")
            state = .needsUpdate
            return
        } catch {
            // The folder is only a copy of what the server holds, so a store
            // that won't open is deleted and the engine starts afresh once.
            // Otherwise every launch and sign-in would fail the same way.
            report(.error, "couldn't open the engine, so its data is deleted: \(error)")
            try? FileManager.default.removeItem(at: settings.dataDirectory)
            do {
                opened = try openEngine(config, tokens, saveTokens, report)
            } catch {
                report(.error, "couldn't open the engine on fresh data: \(error)")
                state = .signedOut(.engineFailed)
                return
            }
        }
        let (engine, events) = opened
        self.engine = engine
        // Until the engine says otherwise: nothing has synced yet.
        status = .syncing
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
        case .signedOut(let reason):
            // The engine has deleted its data. The tokens go too, so the
            // next launch shows sign-in.
            do {
                try keychain.delete()
            } catch {
                report(.error, String(describing: error))
            }
            engine = nil
            network?.cancel()
            network = nil
            stopWatchingWakes()
            status = .idle
            state = .signedOut(reason == .deviceRevoked ? .deviceRevoked : nil)
        }
    }
}

/// Views whose rows changed: new rows, or rows that changed or went.
public struct ViewsChange: Equatable, Sendable {
    /// One more than the change before.
    public var serial: Int
    public var views: [MailView]
}

/// Why the app is back at sign-in, for the one line it shows there.
public enum SignedOutNotice: Equatable, Sendable {
    /// The website revoked this Device, or its sign-in ran out.
    case deviceRevoked
    /// The Keychain couldn't read or keep the sign-in.
    case keychainFailed
    /// The engine couldn't open its data.
    case engineFailed
}
