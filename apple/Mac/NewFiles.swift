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
    /// An alias of a file that macOS lets the app open only if it is chosen itself.
    case closedOriginal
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
        let shown = names.prefix(2).map { "“\($0.shortenedInside(to: 40))”" }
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
        case .closedOriginal:
            return one
                ? "\(wasnt) It’s an alias. Add the original instead."
                : "\(wasnt) They’re aliases. Add the originals instead."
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
        if file != url, (try? FileHandle(forReadingFrom: file).close()) == nil {
            throw NotAttached.closedOriginal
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
    private let isDropped: Bool

    static let pastedTypes: [NSPasteboard.PasteboardType] = [.fileURL, .png, .tiff]
    static let droppedTypes =
        pastedTypes
        + NSFilePromiseReceiver.readableDraggedTypes.map { NSPasteboard.PasteboardType($0) }

    /// `nil` if there is nothing to attach. Text is pasted as text, whatever else comes with it: a
    /// browser or a spreadsheet gives a picture of it too. But a file comes with its name, and a
    /// picture with its address, or with HTML that only says where it is from.
    init?(_ pasteboard: NSPasteboard, isDropped: Bool = false) {
        self.pasteboard = pasteboard
        self.isDropped = isDropped
        guard !hasFiles, !hasPromises else { return }
        guard hasPicture, !hasText else { return nil }
    }

    private var hasText: Bool {
        // A picture in rich text is this character.
        let nothing = CharacterSet.whitespacesAndNewlines.union(.init(charactersIn: "\u{FFFC}"))
        let text = pasteboard.string(forType: .string) ?? ""
        return !text.trimmingCharacters(in: nothing).isEmpty
    }

    private var hasFiles: Bool {
        pasteboard.canReadObject(
            forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true])
    }

    /// Only what is dropped can be asked for.
    private var hasPromises: Bool {
        isDropped && pasteboard.canReadObject(forClasses: [NSFilePromiseReceiver.self])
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
        guard !hasFiles, hasPromises else { return [] }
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

/// Files that another app has yet to write, as AppKit gives them.
@MainActor
protocol PromisedFiles {
    /// Empty until they have been asked for.
    var fileNames: [String] { get }
    func receivePromisedFiles(
        atDestination destinationDir: URL, options: [AnyHashable: Any],
        operationQueue: OperationQueue, reader: @escaping (URL, (any Error)?) -> Void)
}

extension NSFilePromiseReceiver: PromisedFiles {}

/// Has another app write the files it promised, all in `folder`, as AppKit asks for those of one
/// drag. It must be called as they are dropped, or AppKit throws. What it returns waits for them,
/// each for no longer than `pause` after the one before: an app that never writes one mustn't keep
/// the window from closing.
@MainActor
func receive(
    _ promises: [any PromisedFiles], in folder: URL,
    pause: @escaping @Sendable () async throws -> Void
) -> @MainActor () async -> [Result<URL, any Error>] {
    let (files, continuation) = AsyncStream.makeStream(of: Result<URL, any Error>.self)
    let queue = OperationQueue()
    var count = 0
    try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    for promise in promises {
        // It is called on the queue.
        promise.receivePromisedFiles(atDestination: folder, options: [:], operationQueue: queue) {
            @Sendable url, error in
            continuation.yield(error.map { .failure($0) } ?? .success(url))
        }
        // One promise can be of several files.
        count += max(promise.fileNames.count, 1)
    }
    return {
        var received: [Result<URL, any Error>] = []
        var waiting = files.makeAsyncIterator()
        while received.count < count {
            let limit = Task {
                try await pause()
                continuation.finish()
            }
            let file = await waiting.next()
            limit.cancel()
            guard let file else { break }
            received.append(file)
        }
        let missing = count - received.count
        return withoutReplaced(received)
            + Array(repeating: .failure(NotAttached.unreadable), count: missing)
    }
}

/// AppKit gives the second of two files with one name another. If an app doesn't, one has replaced
/// the other, which counts as not received.
private func withoutReplaced(
    _ received: [Result<URL, any Error>]
) -> [Result<URL, any Error>] {
    var seen: Set<NSObject> = []
    return received.map { file in
        guard case .success(var url) = file else { return file }
        url.removeAllCachedResourceValues()
        // Not its path, since names that differ only in case can be one file.
        let values = try? url.resourceValues(forKeys: [.fileResourceIdentifierKey])
        guard let own = values?.fileResourceIdentifier as? NSObject, seen.insert(own).inserted
        else { return .failure(NotAttached.unreadable) }
        return file
    }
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
