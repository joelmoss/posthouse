import Foundation
// The bindings' names don't clash with SwiftUI's, Foundation's or os's, so
// an app file needs only `import PosthouseShared`.
@_exported import PosthouseEngine

/// What the engine reports in the background: the `Observer`'s calls, as
/// values on a stream.
public enum EngineEvent: Sendable, Equatable {
    /// These Views have new rows, or rows that changed or went.
    case viewsChanged([MailView])
    case status(SyncStatus)
    /// A large upload has begun, got further or ended. `Engine.uploads()` says how far each is.
    case uploadsChanged
    /// The download of an attachment has begun, got further or ended.
    /// `Engine.attachmentDownloads()` says how far each is.
    case downloadsChanged
    /// The outbox gave up an Action. `Engine.droppedActions()` says which.
    case actionsDropped
    /// The sign-in has ended, and the engine has deleted its data, unless the
    /// reason is `signInAgain`. Delete the tokens and show the sign-in
    /// screen.
    case signedOut(SignedOutReason)
}

extension Engine {
    /// Opens the engine, with closures for the tokens and the logs, and its
    /// events as a stream, which ends once the engine is released.
    ///
    /// It throws an `EngineError`. `saveTokens` must keep each pair, in the
    /// Keychain, before it returns, or throw, such as while the Keychain is
    /// locked. After a throw the engine still uses the pair, the only one
    /// the server now accepts, and offers it again until it is kept. The
    /// error's description is logged, so it must not hold the tokens.
    public static func open(
        config: EngineConfig,
        tokens: TokenPair,
        saveTokens: @escaping @Sendable (TokenPair) throws -> Void,
        log: @escaping @Sendable (LogLevel, String) -> Void
    ) throws -> (Engine, AsyncStream<EngineEvent>) {
        let (events, continuation) = AsyncStream.makeStream(of: EngineEvent.self)
        let engine = try Engine.open(
            config: config,
            tokens: tokens,
            tokenStore: SavesTokens(saveTokens),
            observer: StreamsEvents(continuation),
            logger: Logs(log)
        )
        return (engine, events)
    }
}

private final class SavesTokens: TokenStore {
    let saveTokens: @Sendable (TokenPair) throws -> Void

    init(_ saveTokens: @escaping @Sendable (TokenPair) throws -> Void) {
        self.saveTokens = saveTokens
    }

    func save(tokens: TokenPair) throws(TokenSaveError) {
        do {
            try saveTokens(tokens)
        } catch let error as TokenSaveError {
            throw error
        } catch {
            throw .Failed(reason: String(describing: error))
        }
    }
}

private final class Logs: EngineLogger {
    let write: @Sendable (LogLevel, String) -> Void

    init(_ write: @escaping @Sendable (LogLevel, String) -> Void) {
        self.write = write
    }

    func log(level: LogLevel, message: String) {
        write(level, message)
    }
}

/// Yields each call to the stream, and ends it when the engine lets go.
private final class StreamsEvents: Observer {
    let continuation: AsyncStream<EngineEvent>.Continuation

    init(_ continuation: AsyncStream<EngineEvent>.Continuation) {
        self.continuation = continuation
    }

    deinit {
        continuation.finish()
    }

    func viewsChanged(views: [MailView]) {
        continuation.yield(.viewsChanged(views))
    }

    func status(status: SyncStatus) {
        continuation.yield(.status(status))
    }

    func uploadsChanged() {
        continuation.yield(.uploadsChanged)
    }

    func downloadsChanged() {
        continuation.yield(.downloadsChanged)
    }

    func actionsDropped() {
        continuation.yield(.actionsDropped)
    }

    func signedOut(reason: SignedOutReason) {
        continuation.yield(.signedOut(reason))
    }
}
