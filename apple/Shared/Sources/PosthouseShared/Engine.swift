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
    /// The engine has deleted its data. Delete the tokens and show the
    /// sign-in screen.
    case signedOut(SignedOutReason)
}

extension Engine {
    /// Opens the engine, with closures for the tokens and the logs, and its
    /// events as a stream, which ends once the engine is released.
    ///
    /// It throws an `EngineError`. `saveTokens` must keep each pair, in the
    /// Keychain, before it returns: the engine uses the pair only once it
    /// has.
    public static func open(
        config: EngineConfig,
        tokens: TokenPair,
        saveTokens: @escaping @Sendable (TokenPair) -> Void,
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
    let saveTokens: @Sendable (TokenPair) -> Void

    init(_ saveTokens: @escaping @Sendable (TokenPair) -> Void) {
        self.saveTokens = saveTokens
    }

    func save(tokens: TokenPair) {
        saveTokens(tokens)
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

    func signedOut(reason: SignedOutReason) {
        continuation.yield(.signedOut(reason))
    }
}
