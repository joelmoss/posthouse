import Foundation
import Observation

/// One attachment of a Message, as the raw message it had has it.
public struct AttachmentID: Hashable, Sendable {
    public let mailboxID: Uuid
    public let messageID: Uuid
    /// A draft gets another each time it is saved, and its attachments can be others.
    public let raw: String
    public let part: String

    public init(mailboxID: Uuid, message: Message, part: String) {
        self.mailboxID = mailboxID
        messageID = message.id
        raw = message.raw
        self.part = part
    }
}

/// How an attachment is getting on.
public enum AttachmentState: Equatable, Sendable {
    /// On this Device.
    case here
    /// On the server, which can't be reached now if `isOffline`.
    case notHere(isOffline: Bool)
    /// `isWaiting` if the connection was lost and it is about to go on.
    case downloading(received: UInt64, total: UInt64, isWaiting: Bool)
    case failed(AttachmentProblem)
}

/// Why nothing came of what was asked of an attachment.
public enum AttachmentProblem: Error, Equatable, Sendable {
    /// It isn't here, and the server can't be reached.
    case offline
    /// Its Message has gone from the server.
    case gone
    case diskFull
    /// Something else went wrong, and has been reported.
    case broken
    /// No app here opens it.
    case cantOpen
    /// It couldn't be written where the person chose.
    case cantSave
    /// The disk they chose is full.
    case noRoomThere
    /// A file they never agreed to replace has come to have the name they chose.
    case nameTaken

    /// What is said beside it.
    public var text: String {
        switch self {
        case .offline: "You’re offline, and it isn’t on this Mac yet."
        case .gone: "It’s no longer on the server."
        case .diskFull: "There isn’t enough space on this Mac."
        case .broken: "It couldn’t be downloaded."
        case .cantOpen: "No app on this Mac could open it."
        case .cantSave: "It couldn’t be saved there."
        case .noRoomThere: "There isn’t enough space there."
        case .nameTaken: "There’s another file of that name there now."
        }
    }

    /// Whether another try may work.
    public var canRetry: Bool { self != .gone }
}

/// The attachments of the Messages a reader shows: which are here, which are on their way, and what
/// went wrong with the rest. Nothing is downloaded until `get` is called for it.
@MainActor
public final class MessageAttachments {
    /// Called when any may have changed.
    public var onChange: (() -> Void)?
    private let session: Session
    private var problems: [AttachmentID: AttachmentProblem] = [:]

    init(session: Session) {
        self.session = session
        observe()
    }

    /// How each of the Message's attachments is getting on, by part.
    public func states(of message: Message, in mailboxID: Uuid) -> [String: AttachmentState] {
        guard !message.attachments.isEmpty, let engine = session.engine else { return [:] }
        let here = (try? engine.attachmentsHere(
            mailboxId: mailboxID, messageId: message.id, raw: message.raw)) ?? []
        let downloads = engine.attachmentDownloads().filter {
            $0.messageId == message.id && $0.mailboxId == mailboxID && $0.raw == message.raw
        }
        let isOffline = if case .offline = session.status { true } else { false }
        var states: [String: AttachmentState] = [:]
        for part in message.attachments.map(\.part) {
            let id = AttachmentID(mailboxID: mailboxID, message: message, part: part)
            if let download = downloads.first(where: { $0.part == part }) {
                states[part] = .downloading(
                    received: download.received, total: download.total,
                    isWaiting: download.isWaiting)
            } else if let problem = problems[id] {
                states[part] = .failed(problem)
            } else {
                states[part] = here.contains(part) ? .here : .notHere(isOffline: isOffline)
            }
        }
        return states
    }

    /// Writes what the attachment holds to a new file, downloading it first if it isn't here. It
    /// throws an `AttachmentProblem`, which is said beside it, or a `CancellationError` once
    /// `cancel` is called for it.
    public func get(_ id: AttachmentID, to url: URL) async throws {
        note(nil, for: id)
        guard let engine = session.engine else { throw CancellationError() }
        do {
            try await engine.copyAttachment(
                mailboxId: id.mailboxID, messageId: id.messageID, raw: id.raw, part: id.part,
                to: url.path(percentEncoded: false))
            onChange?()
        } catch {
            onChange?()
            throw problem(error)
        }
    }

    private func problem(_ error: any Error) -> any Error {
        switch error {
        case EngineError.Cancelled, EngineError.SignedOut: return CancellationError()
        case EngineError.Offline: return AttachmentProblem.offline
        case EngineError.NotFound: return AttachmentProblem.gone
        case EngineError.DiskFull: return AttachmentProblem.diskFull
        default:
            // An engine's error never says what the attachment is called.
            session.report(.error, "couldn't get an attachment: \(error)")
            return AttachmentProblem.broken
        }
    }

    /// Stops its download. What has come of it is kept.
    public func cancel(_ id: AttachmentID) {
        session.engine?.cancelAttachment(
            mailboxId: id.mailboxID, messageId: id.messageID, raw: id.raw, part: id.part)
        onChange?()
    }

    /// Notes what went wrong with it, or that nothing has.
    public func note(_ problem: AttachmentProblem?, for id: AttachmentID) {
        guard problems[id] != problem else { return }
        problems[id] = problem
        onChange?()
    }

    private func observe() {
        withObservationTracking {
            _ = session.downloadsChange
            _ = session.status
        } onChange: { [weak self] in
            Task { @MainActor in self?.sessionChanged() }
        }
    }

    private func sessionChanged() {
        defer { observe() }
        // Back online, so it can be had again.
        switch session.status {
        case .idle, .connecting, .draftsWaiting:
            problems = problems.filter { $0.value != .offline }
        case .syncing, .offline, .upgradeRequired, .failing: break
        }
        onChange?()
    }
}
