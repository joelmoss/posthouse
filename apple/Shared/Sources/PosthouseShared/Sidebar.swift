import Foundation
import Observation

/// The sidebar's Mailboxes, each with its Labels in the order the sidebar
/// lists them: the System labels Inbox, Sent, Drafts, Junk and Trash, then
/// the rest A–Z.
///
/// The engine says nothing when only a Label changes, but a sync that
/// changes one ends with a status, so each status and each change to a View
/// reads the Mailboxes and Labels again.
@MainActor
public final class Sidebar {
    public struct Section: Equatable, Sendable {
        public let mailbox: Mailbox
        /// The Mailbox's primary address, or "Mailbox" without one.
        public let title: String
        public let labels: [MailLabel]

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

    /// The section and Label a View shows, if the sidebar lists it.
    public func label(of view: MailView) -> (Section, MailLabel)? {
        guard let section = sections.first(where: { $0.mailbox.id == view.mailboxId }),
            let label = section.labels.first(where: { $0.id == view.labelId })
        else { return nil }
        return (section, label)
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
                    labels: try engine.labels(mailboxId: mailbox.id).sorted(by: Self.listsBefore))
            }
        } catch EngineError.SignedOut {
            return []
        } catch {
            session.report(.error, "couldn't read the sidebar: \(error)")
            return sections
        }
    }

    private static let systemOrder: [LabelRole] = [.inbox, .sent, .drafts, .junk, .trash]

    /// System labels first, in their fixed order, then the rest by name as
    /// Finder sorts them.
    private static func listsBefore(_ a: MailLabel, _ b: MailLabel) -> Bool {
        let rankA = a.role.flatMap(systemOrder.firstIndex) ?? systemOrder.count
        let rankB = b.role.flatMap(systemOrder.firstIndex) ?? systemOrder.count
        if rankA != rankB { return rankA < rankB }
        return a.name.localizedStandardCompare(b.name) == .orderedAscending
    }
}
