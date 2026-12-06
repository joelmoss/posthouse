import Foundation

/// A `posthouse-part:` URL, such as `posthouse-part://<message>/1.2`, which
/// the sanitiser writes for a `cid:` image and the web view serves from the
/// engine.
public struct PartURL: Equatable, Sendable {
    public static let scheme = "posthouse-part"

    public var messageID: Uuid
    /// The MIME part number, such as `1.2`.
    public var part: String

    public init(messageID: Uuid, part: String) {
        self.messageID = messageID
        self.part = part
    }

    /// Reads the URL, or nil for any other.
    public init?(_ url: URL) {
        guard url.scheme?.lowercased() == Self.scheme,
            let host = url.host(), let messageID = UUID(uuidString: host)
        else { return nil }
        let path = url.path(percentEncoded: true)
        guard path.hasPrefix("/") else { return nil }
        let part = String(path.dropFirst())
        let numbers = part.split(separator: ".", omittingEmptySubsequences: false)
        guard !numbers.isEmpty,
            numbers.allSatisfy({
                !$0.isEmpty && $0.allSatisfy(\.isASCII) && $0.allSatisfy(\.isNumber)
            })
        else { return nil }
        self.init(messageID: messageID, part: part)
    }
}

/// What a link clicked in a body does. The web view never navigates.
public enum LinkAction: Equatable, Sendable {
    /// A web link, which the default browser opens.
    case openInBrowser(URL)
    /// Anything else. `mailto:` waits for the composer, in M2.
    case ignore

    public init(_ url: URL) {
        switch url.scheme?.lowercased() {
        case "http", "https": self = .openInBrowser(url)
        default: self = .ignore
        }
    }
}
