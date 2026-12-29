import PosthouseShared

/// What a message can be answered with. Each begins a draft that quotes it.
enum Answer: CaseIterable {
    case reply, replyAll, forward

    /// What a menu or the toolbar calls it.
    var title: String {
        switch self {
        case .reply: "Reply"
        case .replyAll: "Reply All"
        case .forward: "Forward"
        }
    }

    var symbol: String {
        switch self {
        case .reply: "arrowshape.turn.up.left"
        case .replyAll: "arrowshape.turn.up.left.2"
        case .forward: "arrowshape.turn.up.right"
        }
    }
}
