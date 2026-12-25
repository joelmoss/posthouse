import Foundation

/// How many unsent changes went with the store when a sign-in ended, kept until the next sign-in,
/// so the person is told even if the app quits first. It is a file beside the data directory with a
/// number in it, or "some" when nobody could count them, and nothing about the mail.
struct LostChanges {
    let file: URL

    init(beside dataDirectory: URL) {
        file = dataDirectory.deletingLastPathComponent()
            .appending(path: dataDirectory.lastPathComponent + ".lost-changes")
    }

    /// `lost` is nil when some may have been.
    func keep(_ lost: Int?) throws {
        try Data((lost.map(String.init) ?? "some").utf8).write(to: file, options: .atomic)
    }

    /// Why the last sign-in ended, if changes were lost with it.
    func read() throws -> SignedOutNotice? {
        let text: String
        do {
            text = try String(contentsOf: file, encoding: .utf8)
        } catch CocoaError.fileReadNoSuchFile {
            return nil
        }
        return .deviceRevoked(lost: Int(text))
    }

    func forget() throws {
        do {
            try FileManager.default.removeItem(at: file)
        } catch CocoaError.fileNoSuchFile {
            // There were none.
        }
    }
}
