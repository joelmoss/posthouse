import AppKit
import PosthouseShared
import UniformTypeIdentifiers

/// Something the person dropped, pasted or chose, to be attached to a draft.
struct NewFile: Sendable {
    let name: String
    let contentType: String
    let source: FileSource
}

/// Why something wasn't attached, in plain words.
enum NotAttached: Error, Equatable {
    case folder
    /// A folder that Finder shows as one file.
    case package
    /// An alias whose file has gone.
    case lostOriginal
    /// It is in iCloud, and not on this Mac yet.
    case inICloud
    case unreadable
    /// The draft has this very file already.
    case already
    case tooLarge(room: UInt64)
    case diskFull
    /// The sign-in has ended, or something went wrong here.
    case failed

    init(_ error: any Error) {
        switch error {
        case let known as NotAttached: self = known
        case EngineError.FileRefused(.tooLarge(let room)): self = .tooLarge(room: room)
        case EngineError.FileRefused(.unreadable): self = .unreadable
        case EngineError.FileRefused(.diskFull): self = .diskFull
        default: self = .failed
        }
    }

    /// What the window says of these files, which weren't attached for this reason.
    func text(of names: [String]) -> String {
        let shown = names.prefix(2).map { "“\($0.shortened(to: 40))”" }
        let more = names.count - shown.count
        let list = shown + (more > 0 ? [more == 1 ? "1 other" : "\(more) others"] : [])
        let one = names.count == 1
        let all = list.formatted(.list(type: .and))
        let wasnt = "\(all) \(one ? "wasn’t" : "weren’t") added."
        switch self {
        case .folder:
            return "\(wasnt) To send a folder, compress it in Finder and add that."
        case .package:
            return "\(wasnt) Compress \(one ? "it" : "them") in Finder first, and add that."
        case .lostOriginal:
            return one
                ? "\(wasnt) It’s an alias, and its original can’t be found."
                : "\(wasnt) They’re aliases, and their originals can’t be found."
        case .inICloud:
            return "\(wasnt) \(one ? "It’s" : "They’re") still downloading from iCloud. Try again "
                + "in a moment."
        case .unreadable:
            return "\(wasnt) Posthouse can’t open \(one ? "it" : "them")."
        case .already:
            return "\(all) \(one ? "is" : "are") attached already."
        case .tooLarge(let room):
            let most = "A message can be up to 25 MB"
            return room < 1000
                ? "\(wasnt) \(most), and this one is full."
                : "\(wasnt) \(most), and this one has room for \(Self.size(room, down: true)) more."
        case .diskFull:
            return "\(wasnt) There isn’t enough space on this Mac."
        case .failed:
            return "\(wasnt) Something went wrong. Try again."
        }
    }

    /// How large a file is, as Finder says it. Room is never said to be more than there is.
    static func size(_ bytes: UInt64, down: Bool = false) -> String {
        if bytes == 0 { return "Empty" }
        // To the tenth of a megabyte, or the kilobyte.
        let step: UInt64 = bytes >= 1_000_000 ? 100_000 : 1000
        let bytes = down ? bytes / step * step : bytes
        // Unlike `formatted`, it writes KB as Finder does.
        return ByteCountFormatter.string(fromByteCount: Int64(clamping: bytes), countStyle: .file)
    }
}

extension NewFile {
    /// Looks at a file the person chose, away from the main thread: it may be on a slow disk.
    @concurrent
    static func read(_ url: URL) async throws -> NewFile {
        let keys: Set<URLResourceKey> = [
            .isAliasFileKey, .isDirectoryKey, .isPackageKey, .contentTypeKey,
            .ubiquitousItemDownloadingStatusKey, .isRegularFileKey,
        ]
        guard var values = try? url.resourceValues(forKeys: keys) else {
            throw NotAttached.unreadable
        }
        var file = url
        // What an alias is of goes, under its own name. A symbolic link is one too.
        if values.isAliasFile == true {
            guard
                let original = try? URL(
                    resolvingAliasFileAt: url, options: [.withoutUI, .withoutMounting]),
                let found = try? original.resourceValues(forKeys: keys)
            else { throw NotAttached.lostOriginal }
            (file, values) = (original, found)
        }
        if values.isPackage == true { throw NotAttached.package }
        if values.isDirectory == true { throw NotAttached.folder }
        guard values.isRegularFile == true else { throw NotAttached.unreadable }
        if let status = values.ubiquitousItemDownloadingStatus, status == .notDownloaded {
            // Reading it would wait for as long as that takes.
            try? FileManager.default.startDownloadingUbiquitousItem(at: file)
            throw NotAttached.inICloud
        }
        return NewFile(
            // As other systems write an accent.
            name: file.lastPathComponent.precomposedStringWithCanonicalMapping,
            contentType: values.contentType?.preferredMIMEType ?? "application/octet-stream",
            source: .path(path: file.path(percentEncoded: false)))
    }

    /// Whether what is kept at `path` is this very file.
    @concurrent
    func holdsSame(as path: String) async -> Bool {
        switch source {
        case .path(let own): FileManager.default.contentsEqual(atPath: own, andPath: path)
        case .bytes(let bytes): (try? Data(contentsOf: URL(filePath: path))) == bytes
        }
    }
}

/// What is on a pasteboard that a draft can have attached.
@MainActor
struct Attachable {
    private let pasteboard: NSPasteboard

    static let types: [NSPasteboard.PasteboardType] =
        [.fileURL, .png, .tiff]
        + NSFilePromiseReceiver.readableDraggedTypes.map { NSPasteboard.PasteboardType($0) }

    /// `nil` if there is nothing to attach. Text is pasted as text, whatever else comes with it: a
    /// browser or a spreadsheet gives a picture of it too. But a file comes with its name.
    init?(_ pasteboard: NSPasteboard) {
        self.pasteboard = pasteboard
        guard !hasFiles else { return }
        let hasText = pasteboard.availableType(from: [.string, .rtf, .html, .URL]) != nil
        guard hasPromises || !hasText && hasPicture else { return nil }
    }

    private var hasFiles: Bool {
        pasteboard.canReadObject(
            forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true])
    }

    private var hasPromises: Bool {
        pasteboard.canReadObject(forClasses: [NSFilePromiseReceiver.self])
    }

    private var hasPicture: Bool { pasteboard.availableType(from: [.png, .tiff]) != nil }

    /// The files' places, if it has files.
    var urls: [URL] {
        let read = pasteboard.readObjects(
            forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true])
        return read as? [URL] ?? []
    }

    /// Those that another app has yet to write, such as a photo dragged from Photos.
    var promises: [NSFilePromiseReceiver] {
        guard !hasFiles else { return [] }
        return pasteboard.readObjects(forClasses: [NSFilePromiseReceiver.self])
            as? [NSFilePromiseReceiver] ?? []
    }

    /// The picture as a PNG, if it has no files.
    var picture: Data? {
        guard !hasFiles, !hasPromises else { return nil }
        if let png = pasteboard.data(forType: .png) { return png }
        let tiff = pasteboard.data(forType: .tiff)
        return tiff.flatMap(NSBitmapImageRep.init)?.representation(using: .png, properties: [:])
    }

    /// What a pasted picture is called: the first of these names that no file has.
    static func pictureName(besides names: [String]) -> String {
        let first = "Pasted Image.png"
        guard names.contains(first) else { return first }
        var number = 2
        while names.contains("Pasted Image \(number).png") { number += 1 }
        return "Pasted Image \(number).png"
    }
}

/// Has another app write the files it promised, each to `folder`.
@MainActor
func receive(
    _ promises: [NSFilePromiseReceiver], in folder: URL
) async -> [Result<URL, any Error>] {
    var received: [Result<URL, any Error>] = []
    for promise in promises {
        let count = max(promise.fileTypes.count, 1)
        let (files, continuation) = AsyncStream.makeStream(of: Result<URL, any Error>.self)
        promise.receivePromisedFiles(
            atDestination: folder, options: [:], operationQueue: OperationQueue()
        ) { url, error in
            continuation.yield(error.map { .failure($0) } ?? .success(url))
        }
        var left = count
        for await file in files {
            received.append(file)
            left -= 1
            if left == 0 { break }
        }
    }
    return received
}

/// The copies that files are opened as, in other apps or Quick Look.
enum OpenedCopies {
    static let folder = FileManager.default.temporaryDirectory
        .appending(path: "Opened Attachments", directoryHint: .isDirectory)

    /// Copies what is at `path` to a folder of its own, under the name the person knows. The copy
    /// is locked, so that an app says so before anything is changed in it, which the draft would
    /// never see. It is in quarantine, as a download is, since it may have come from another
    /// Device.
    @concurrent
    static func make(of path: String, called name: String) async throws -> URL {
        let own = folder.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        let files = FileManager.default
        try files.createDirectory(at: own, withIntermediateDirectories: true)
        var copy = own.appending(path: fileName(name), directoryHint: .notDirectory)
        try files.copyItem(at: URL(filePath: path), to: copy)
        var values = URLResourceValues()
        values.quarantineProperties = [
            kLSQuarantineTypeKey as String: kLSQuarantineTypeEmailAttachment as String,
            kLSQuarantineAgentNameKey as String: "Posthouse",
        ]
        try copy.setResourceValues(values)
        try files.setAttributes(
            [.posixPermissions: 0o444], ofItemAtPath: copy.path(percentEncoded: false))
        return copy
    }

    /// A name this Mac can have on disk: not hidden, and no longer than it takes.
    static func fileName(_ name: String) -> String {
        var name = name.replacing("/", with: ":")
        if name.hasPrefix(".") { name = "_" + name }
        let kind = (name as NSString).pathExtension
        var stem = (name as NSString).deletingPathExtension
        while stem.utf8.count + kind.utf8.count > 240, !stem.isEmpty { stem.removeLast() }
        return kind.isEmpty ? stem : "\(stem).\(kind)"
    }

    /// Those of the last run, which nothing has open by now.
    static func clear() {
        try? FileManager.default.removeItem(at: folder)
    }
}
