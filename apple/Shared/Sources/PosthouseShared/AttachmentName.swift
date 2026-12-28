import Foundation
import UniformTypeIdentifiers

/// What an attachment is called on this Device, and what it opens as.
///
/// Whoever sent it chose its name and its type. So nothing in the name can hide the end of it, which
/// says what opens the file, and what it opens as goes by that end and not by the type they gave.
public struct AttachmentName: Equatable, Sendable {
    /// A name that any disk takes, with nothing in it that can't be seen.
    public let text: String
    /// What the system opens a file of this name as.
    public let kind: UTType

    /// The longest, in UTF-8. A disk takes 255 bytes, and a number may be added.
    private static let mostBytes = 200
    /// The longest ending that counts as one, in UTF-8.
    private static let mostEndingBytes = 32

    /// `name` is as it came, if it had one. `contentType` names a file that has no ending, or no
    /// name at all.
    public init(_ name: String?, contentType: String) {
        let mimeType = contentType.prefix { $0 != ";" }.trimmingCharacters(in: .whitespaces)
        let claimed = UTType(mimeType: mimeType.lowercased())
        var text = Self.cleaned(name ?? "")
        let isNamed = !text.isEmpty
        if !isNamed { text = "Attachment" }
        // Anything can be sent as plain text or as nothing in particular, such as a file whose
        // name is all there is to say of it.
        let isTelling = claimed != .data && !(isNamed && claimed == .plainText)
        if Self.ending(of: text).isEmpty, isTelling,
            let ending = claimed?.preferredFilenameExtension
        {
            text += ".\(ending)"
        }
        self.text = Self.cut(text)
        let ending = Self.ending(of: self.text)
        kind = ending.isEmpty ? .data : UTType(filenameExtension: ending) ?? .data
    }

    /// What its kind is called, such as "PDF document".
    public var kindText: String {
        if let known = kind.localizedDescription, !kind.isDynamic, kind != .data { return known }
        let ending = Self.ending(of: text)
        return ending.isEmpty ? "File" : "\(ending.uppercased()) file"
    }

    /// The same with a number before its ending, for beside a file that has this name.
    public func numbered(_ number: Int) -> String {
        let ending = Self.ending(of: text)
        guard !ending.isEmpty else { return "\(text) \(number)" }
        return "\(text.dropLast(ending.count + 1)) \(number).\(ending)"
    }

    private static func ending(of name: String) -> String {
        (name as NSString).pathExtension
    }

    /// Takes out what can't be seen or turns the text round, and what has a meaning in a path.
    /// Spaces, which could push the ending out of sight, become one.
    private static func cleaned(_ name: String) -> String {
        var scalars = String.UnicodeScalarView()
        for scalar in name.precomposedStringWithCanonicalMapping.unicodeScalars {
            switch scalar {
            case "/", ":", "\\": scalars.append("_")
            // Joiners, which some scripts and emoji need, and what says how an emoji looks.
            case "\u{200C}", "\u{200D}", "\u{FE0E}", "\u{FE0F}": scalars.append(scalar)
            // A blank that isn't a space.
            case "\u{2800}": scalars.append(" ")
            default:
                let about = scalar.properties
                switch about.generalCategory {
                case .spaceSeparator, .lineSeparator, .paragraphSeparator: scalars.append(" ")
                case .control: if about.isWhitespace { scalars.append(" ") }
                case .format: break
                default: if !about.isDefaultIgnorableCodePoint { scalars.append(scalar) }
                }
            }
        }
        let words = String(scalars).split(separator: " ").joined(separator: " ")
        // A dot in front hides a file, and one at the end hides that it has no ending.
        return words.trimmingCharacters(in: CharacterSet(charactersIn: ". "))
    }

    /// Cuts a long one before its ending.
    private static func cut(_ name: String) -> String {
        guard name.utf8.count > mostBytes else { return name }
        let ending = ending(of: name)
        let isEnding = !ending.isEmpty && ending.utf8.count <= mostEndingBytes
        let tail = isEnding ? ".\(ending)" : ""
        var stem = isEnding ? String(name.dropLast(ending.count + 1)) : name
        while stem.utf8.count + tail.utf8.count > mostBytes { stem.removeLast() }
        return stem.trimmingCharacters(in: CharacterSet(charactersIn: ". ")) + tail
    }
}
