import Foundation

/// A row of the sidebar under its Mailbox: a Label, or a name that others are nested under and no
/// Label has, as `Work` when there is only `Work/Clients`.
public struct LabelNode: Equatable, Sendable {
    /// The last part of its name, such as `Clients`.
    public let name: String
    /// All of it, such as `Work/Clients`.
    public let path: String
    /// Nil for a name that no Label has.
    public let label: MailLabel?
    /// System labels in their fixed order, then the rest A–Z.
    public let children: [LabelNode]

    /// The rows for a Mailbox's Labels. Names that differ only in case are one place.
    static func tree(of labels: [MailLabel]) -> [LabelNode] {
        let root = Branch(name: "", path: "")
        // System labels first, so one that shares a name with a place takes it.
        for label in labels.filter({ $0.role != nil }) + labels.filter({ $0.role == nil }) {
            let parts = label.name.split(separator: "/").map(String.init)
            var place = root
            for part in parts.isEmpty ? [label.name] : parts { place = place.child(part) }
            place.labels.append(label)
        }
        return root.nodes
    }

    private static let systemOrder: [LabelRole] = [
        .inbox, .archive, .sent, .drafts, .junk, .trash,
    ]

    /// Where the Label comes among those beside it: a System label's place in their fixed order, or
    /// after them all.
    private static func rank(_ label: MailLabel?) -> Int {
        label?.role.flatMap(systemOrder.firstIndex) ?? systemOrder.count
    }

    private final class Branch {
        let name: String
        let path: String
        /// More than one only for as long as the server has yet to refuse a name taken elsewhere.
        var labels: [MailLabel] = []
        private var children: [String: Branch] = [:]

        init(name: String, path: String) {
            self.name = name
            self.path = path
        }

        func child(_ name: String) -> Branch {
            let key = labelNameKey(name: name)
            if let child = children[key] { return child }
            let child = Branch(name: name, path: path.isEmpty ? name : "\(path)/\(name)")
            children[key] = child
            return child
        }

        var nodes: [LabelNode] {
            children.values.flatMap(\.own).sorted {
                let (rankA, rankB) = (rank($0.label), rank($1.label))
                if rankA != rankB { return rankA < rankB }
                return $0.name.localizedStandardCompare($1.name) == .orderedAscending
            }
        }

        /// One for each Label here, the first with what is nested under them.
        private var own: [LabelNode] {
            let children = nodes
            guard let first = labels.first else {
                return [LabelNode(name: name, path: path, label: nil, children: children)]
            }
            return [node(for: first, children)] + labels.dropFirst().map { node(for: $0, []) }
        }

        private func node(for label: MailLabel, _ children: [LabelNode]) -> LabelNode {
            let name = label.name.split(separator: "/").last.map(String.init) ?? label.name
            return LabelNode(name: name, path: label.name, label: label, children: children)
        }
    }
}

extension LabelRefusal {
    /// What to say to the person, or nil while they have typed nothing.
    public var explanation: String? {
        switch self {
        case .empty: nil
        case .tooLong: "That’s too long. A label’s name has up to 255 characters."
        case .taken(let name): "There’s already a label called “\(name)”."
        case .system: "This label can’t be renamed or deleted."
        case .gone: "This label has been deleted."
        case .tooManyNested: "Too many labels are nested under this one to rename them all at once."
        }
    }
}

/// A Label that a person made, and whether a Thread has it.
public struct LabelChoice: Equatable, Sendable {
    public enum Carried: Sendable {
        /// Each of the Messages it would be put on.
        case all
        case some
        case none
    }

    public let label: MailLabel
    public let carried: Carried

    public init(label: MailLabel, carried: Carried) {
        self.label = label
        self.carried = carried
    }

    /// The move that choosing it makes: off a Thread whose every Message has it, or else onto those
    /// that don't.
    public var move: MailMove {
        .label(label.id, name: label.name, on: carried != .all)
    }
}

extension [LabelChoice] {
    /// Those whose names hold each word typed, whatever its case or accents. One called just that
    /// is first, then one that is but for its accents, then those with a part that begins so.
    public func matching(_ typed: String) -> [LabelChoice] {
        let typed = typed.trimmingCharacters(in: .whitespacesAndNewlines)
        let words = typed.split(whereSeparator: \.isWhitespace)
        guard !words.isEmpty else { return self }
        let key = labelNameKey(name: typed.precomposedStringWithCanonicalMapping)
        func rank(_ choice: LabelChoice) -> Int {
            let name = choice.label.name
            let options: String.CompareOptions = [.caseInsensitive, .diacriticInsensitive]
            if labelNameKey(name: name) == key { return 0 }
            if name.compare(typed, options: options) == .orderedSame { return 1 }
            let parts = name.split(separator: "/") + [name[...]]
            let begins = parts.contains {
                $0.range(of: typed, options: options.union(.anchored)) != nil
            }
            return begins ? 2 : 3
        }
        let found = filter { choice in
            words.allSatisfy { choice.label.name.localizedStandardContains($0) }
        }
        let ranked = found.map { (choice: $0, rank: rank($0)) }
        return (0...3).flatMap { rank in ranked.filter { $0.rank == rank }.map(\.choice) }
    }
}
