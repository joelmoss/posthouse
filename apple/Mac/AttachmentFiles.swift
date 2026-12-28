import AppKit
import PosthouseShared

/// Says that a file came by mail, so that macOS warns of an app or a script before it opens one, as
/// it does of a download.
private func quarantine(_ url: URL) throws {
    var url = url
    var values = URLResourceValues()
    values.quarantineProperties = [
        kLSQuarantineTypeKey as String: kLSQuarantineTypeEmailAttachment as String,
        kLSQuarantineAgentNameKey as String: "Posthouse",
    ]
    try url.setResourceValues(values)
}

/// The copies that files are opened as, in other apps or Quick Look.
enum OpenedCopies {
    static let folder = FileManager.default.temporaryDirectory
        .appending(path: "Opened Attachments", directoryHint: .isDirectory)

    /// Has `write` make a file in a folder of its own, under the name the person knows. The copy is
    /// locked, so that an app says so before anything is changed in it, which the message would
    /// never see. It is in quarantine, whoever it came from.
    @concurrent
    static func make(
        called name: AttachmentName, _ write: @Sendable (URL) async throws -> Void
    ) async throws -> URL {
        let own = folder.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        let files = FileManager.default
        try files.createDirectory(at: own, withIntermediateDirectories: true)
        let copy = own.appending(path: name.text, directoryHint: .notDirectory)
        do {
            try await write(copy)
            try quarantine(copy)
            try files.setAttributes(
                [.posixPermissions: 0o444], ofItemAtPath: copy.path(percentEncoded: false))
        } catch {
            try? files.removeItem(at: own)
            throw error
        }
        return copy
    }

    /// A copy of what is at `path`.
    static func make(of path: String, called name: AttachmentName) async throws -> URL {
        try await make(called: name) {
            try FileManager.default.copyItem(at: URL(filePath: path), to: $0)
        }
    }

    /// Those of the last run or the last sign-in.
    static func clear() {
        try? FileManager.default.removeItem(at: folder)
    }
}

/// The files the person saves, or drags out. Each is theirs to change, and in quarantine from the
/// moment it is there, as the copy it is made from is.
enum SavedFiles {
    /// Puts it in the folder under its name, or with a number if there is a file of that name. It
    /// never replaces one.
    @concurrent
    @discardableResult
    static func put(_ copy: URL, in folder: URL, called name: AttachmentName) async throws -> URL {
        for number in 1...10_000 {
            let own = number == 1 ? name.text : name.numbered(number)
            let url = folder.appending(path: own, directoryHint: .notDirectory)
            do {
                // It fails if anything is there.
                try FileManager.default.copyItem(at: copy, to: url)
                try unlock(url)
                return url
            } catch CocoaError.fileWriteFileExists {
                continue
            }
        }
        throw CocoaError(.fileWriteFileExists)
    }

    /// A file at a place the person chose, which they agreed to replace. Another that comes there
    /// later, such as by a second save, isn't this one.
    struct Replaced: Equatable, Sendable {
        private let number: Int?
        private let size: Int?
        private let modified: Date?

        /// What is there now, if anything is.
        init?(at url: URL) {
            let path = url.path(percentEncoded: false)
            guard let about = try? FileManager.default.attributesOfItem(atPath: path)
            else { return nil }
            number = about[.systemFileNumber] as? Int
            size = about[.size] as? Int
            modified = about[.modificationDate] as? Date
        }
    }

    /// Puts it where the person chose, in place of `replaced` if that is there still. It throws
    /// `nameTaken` rather than replace anything else.
    @concurrent
    static func put(_ copy: URL, at url: URL, replacing replaced: Replaced?) async throws {
        let files = FileManager.default
        guard let there = Replaced(at: url) else {
            do {
                // It fails if anything is there.
                try files.copyItem(at: copy, to: url)
            } catch CocoaError.fileWriteFileExists {
                throw AttachmentProblem.nameTaken
            }
            return try unlock(url)
        }
        guard there == replaced else { throw AttachmentProblem.nameTaken }
        // Beside it first, or a full disk would cost them the old one.
        let folder = try files.url(
            for: .itemReplacementDirectory, in: .userDomainMask, appropriateFor: url, create: true)
        defer { try? files.removeItem(at: folder) }
        let new = folder.appending(path: url.lastPathComponent, directoryHint: .notDirectory)
        try files.copyItem(at: copy, to: new)
        try unlock(new)
        _ = try files.replaceItemAt(url, withItemAt: new, options: .usingNewMetadataOnly)
        try quarantine(url)
    }

    private static func unlock(_ url: URL) throws {
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o644], ofItemAtPath: url.path(percentEncoded: false))
        try quarantine(url)
    }
}

/// A file that is dragged out, and written only once it is dropped.
final class PromisedAttachment: NSObject, NSFilePromiseProviderDelegate {
    private let name: String
    private let write: @MainActor (URL) async throws -> Void
    private static let queue = OperationQueue()

    init(name: String, write: @escaping @MainActor (URL) async throws -> Void) {
        self.name = name
        self.write = write
    }

    /// What goes on the pasteboard. It keeps this for as long as it is there itself.
    @MainActor
    func provider(of kind: String) -> NSFilePromiseProvider {
        let provider = NSFilePromiseProvider(fileType: kind, delegate: self)
        provider.userInfo = self
        return provider
    }

    func filePromiseProvider(
        _ filePromiseProvider: NSFilePromiseProvider, fileNameForType fileType: String
    ) -> String { name }

    func operationQueue(for filePromiseProvider: NSFilePromiseProvider) -> OperationQueue {
        Self.queue
    }

    func filePromiseProvider(
        _ filePromiseProvider: NSFilePromiseProvider, writePromiseTo url: URL,
        completionHandler: @escaping ((any Error)?) -> Void
    ) {
        // AppKit takes the answer on any thread, though it doesn't say so.
        nonisolated(unsafe) let completionHandler = completionHandler
        Task { @MainActor [write] in
            do {
                try await write(url)
                completionHandler(nil)
            } catch {
                completionHandler(error)
            }
        }
    }
}
