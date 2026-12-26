import Foundation
import Observation

/// The sidebar's Mailboxes, each with its Labels in the order the sidebar
/// lists them: the System labels Inbox, Archive, Sent, Drafts, Junk and
/// Trash, then the rest A–Z, each with those nested under it.
///
/// A sync that changes a Mailbox ends with a status, so each status and each change to a View reads
/// the Mailboxes and Labels again.
@MainActor
public final class Sidebar {
    public struct Section: Equatable, Sendable {
        public let mailbox: Mailbox
        /// The Mailbox's primary address, or "Mailbox" without one.
        public let title: String
        public let labels: [LabelNode]

        /// The View of one of this Mailbox's Labels.
        public func view(of label: MailLabel) -> MailView {
            MailView(mailboxId: mailbox.id, labelId: label.id)
        }
    }

    public private(set) var sections: [Section] = []
    /// Called after a reload that changed the sections.
    public var onReload: (() -> Void)?

    private let session: Session

    public init(session: Session) {
        self.session = session
        sections = read()
        observe()
    }

    private func observe() {
        withObservationTracking {
            _ = session.viewsChange
            _ = session.status
        } onChange: { [weak self] in
            Task { @MainActor in self?.sessionChanged() }
        }
    }

    private func sessionChanged() {
        defer { observe() }
        let read = read()
        guard read != sections else { return }
        sections = read
        onReload?()
    }

    private func read() -> [Section] {
        guard let engine = session.engine else { return [] }
        do {
            return try engine.mailboxes().map { mailbox in
                Section(
                    mailbox: mailbox,
                    title: mailbox.primaryAddress ?? "Mailbox",
                    labels: LabelNode.tree(of: try engine.labels(mailboxId: mailbox.id)))
            }
        } catch EngineError.SignedOut {
            return []
        } catch {
            session.report(.error, "couldn't read the sidebar: \(error)")
            return sections
        }
    }
}
