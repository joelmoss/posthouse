import AppKit
import PosthouseShared
import UniformTypeIdentifiers

/// One attachment of a Message that is on show.
struct ReceivedFile: Equatable {
    let id: AttachmentID
    let name: AttachmentName
}

/// What the person does with the attachments of Messages: opens them, looks at them, saves them and
/// drags them out. Each is downloaded first if it isn't here, and whatever goes wrong is said beside
/// it, where it can be tried again.
@MainActor
final class ReceivedFiles {
    /// Work on one of them, and what went wrong with that. It is said beside it by then.
    typealias Trying = Task<(any Error)?, Never>

    let attachments: MessageAttachments
    /// Opens a copy of a file in its own app, and says whether there is one.
    var openCopy: @MainActor (URL) async -> Bool = { url in
        let opened = try? await NSWorkspace.shared.open(url, configuration: .init())
        return opened != nil
    }
    /// Asks where to save a file of this name. Tests give an answer.
    var chooseFile: @MainActor (AttachmentName, NSWindow) async -> URL? = { name, window in
        let panel = NSSavePanel()
        panel.nameFieldStringValue = name.text
        panel.isExtensionHidden = false
        panel.canSelectHiddenExtension = false
        return await panel.beginSheetModal(for: window) == .OK ? panel.url : nil
    }
    /// Asks which folder to save this many in.
    var chooseFolder: @MainActor (Int, NSWindow) async -> URL? = { count, window in
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.canCreateDirectories = true
        panel.prompt = "Save"
        panel.message = "Choose a folder for the \(count) attachments."
        return await panel.beginSheetModal(for: window) == .OK ? panel.url : nil
    }
    /// Says a line through VoiceOver.
    var announce: (String) -> Void = { VoiceOver.say($0, quietly: false) }
    /// The copy each has been opened as, or is about to be.
    private var copies: [AttachmentID: Task<URL, any Error>] = [:]
    /// What was asked of each that something went wrong with, to be asked again.
    private var retries: [AttachmentID: () -> Void] = [:]

    init(attachments: MessageAttachments) {
        self.attachments = attachments
    }

    /// Downloads it, for later.
    @discardableResult
    func download(_ file: ReceivedFile) -> Trying {
        begin(file, again: { [weak self] in self?.download(file) }) { _ in }
    }

    @discardableResult
    func open(_ file: ReceivedFile) -> Trying {
        begin(file, again: { [weak self] in self?.open(file) }) { [openCopy] copy in
            guard await openCopy(copy) else { throw AttachmentProblem.cantOpen }
        }
    }

    /// A copy for Quick Look, or `nil` if there is none to be had.
    func preview(_ file: ReceivedFile) async -> URL? {
        var copy: URL?
        _ = await begin(file, again: { [weak self] in self?.download(file) }) { copy = $0 }.value
        return copy
    }

    /// Asks where to save them, then does.
    @discardableResult
    func save(_ files: [ReceivedFile], on window: NSWindow) -> Task<Void, Never> {
        Task {
            if files.count == 1, let file = files.first {
                guard let url = await chooseFile(file.name, window) else { return }
                _ = await save(file, at: url).value
            } else if !files.isEmpty {
                guard let folder = await chooseFolder(files.count, window) else { return }
                var saved = 0
                // One after another, so that a slow line isn't shared between them.
                for file in files where await save(file, in: folder).value == nil { saved += 1 }
                announce(
                    saved == files.count
                        ? "\(saved) files saved" : "\(saved) of \(files.count) files saved")
            }
        }
    }

    @discardableResult
    private func save(_ file: ReceivedFile, at url: URL) -> Trying {
        begin(file, again: { [weak self] in self?.save(file, at: url) }) { [announce] copy in
            try await Self.saving { try await SavedFiles.put(copy, at: url) }
            announce("\(file.name.text) saved")
        }
    }

    @discardableResult
    private func save(_ file: ReceivedFile, in folder: URL) -> Trying {
        begin(file, again: { [weak self] in self?.save(file, in: folder) }) { copy in
            try await Self.saving {
                try await SavedFiles.put(copy, in: folder, called: file.name)
            }
        }
    }

    /// What is dragged out for it, which downloads it only once it is dropped.
    func promise(_ file: ReceivedFile) -> NSFilePromiseProvider {
        let promised = PromisedAttachment(name: file.name.text) { [weak self] url in
            guard let self else { throw CancellationError() }
            // Whatever has come to have that name by now stays.
            let name = AttachmentName(url.lastPathComponent, contentType: "")
            let again: () -> Void = { [weak self] in self?.download(file) }
            let writing = begin(file, again: again) { copy in
                try await Self.saving {
                    try await SavedFiles.put(
                        copy, in: url.deletingLastPathComponent(), called: name)
                }
            }
            if let error = await writing.value { throw error }
        }
        // An app may take pictures alone.
        let kind = file.name.kind
        let isKnown = !kind.isDynamic && kind.conforms(to: .data)
        return promised.provider(of: (isKnown ? kind : .data).identifier)
    }

    func cancel(_ file: ReceivedFile) { attachments.cancel(file.id) }

    /// Does again what went wrong.
    func retry(_ file: ReceivedFile) {
        if let again = retries[file.id] { again() } else { download(file) }
    }

    /// Gets a copy, and does this with it. What goes wrong is said beside the attachment, and by
    /// VoiceOver, since the person may be elsewhere by then.
    private func begin(
        _ file: ReceivedFile, again: @escaping () -> Void,
        then use: @escaping @MainActor (URL) async throws -> Void
    ) -> Trying {
        Task {
            attachments.note(nil, for: file.id)
            retries[file.id] = nil
            do {
                try await use(copy(of: file))
                return nil
            } catch let problem as AttachmentProblem {
                retries[file.id] = again
                attachments.note(problem, for: file.id)
                announce("\(file.name.text). \(problem.text)")
                return problem
            } catch {
                // It was cancelled.
                return error
            }
        }
    }

    /// A copy of it, made once. Nothing done to that changes what the engine keeps.
    private func copy(of file: ReceivedFile) async throws -> URL {
        if let making = copies[file.id] {
            let copy = try await making.value
            // Another app can have moved it since.
            if (try? copy.checkResourceIsReachable()) == true { return copy }
        }
        let (id, attachments) = (file.id, attachments)
        let making = Task {
            do {
                return try await OpenedCopies.make(called: file.name) {
                    try await attachments.get(id, to: $0)
                }
            } catch let error as CocoaError {
                throw error.code == .fileWriteOutOfSpace
                    ? AttachmentProblem.diskFull : AttachmentProblem.broken
            }
        }
        copies[id] = making
        do {
            return try await making.value
        } catch {
            copies[id] = nil
            throw error
        }
    }

    /// Runs what writes a file outside, whose own errors say its path.
    private static func saving(_ write: () async throws -> Void) async throws {
        do {
            try await write()
        } catch CocoaError.fileWriteOutOfSpace {
            throw AttachmentProblem.diskFull
        } catch {
            throw AttachmentProblem.cantSave
        }
    }
}
