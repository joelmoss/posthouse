import Foundation

/// Deletes the engine's data directory, once the person has agreed to it.
///
/// The directory is first moved aside, to a name of its own that ends in `.deleting` and an ID, so
/// the app quitting part-way never leaves half a store where the engine looks for one. Then the
/// store goes, since only it can hold what the server doesn't, and then the rest. So a folder that
/// was moved aside and still has a store was never deleted, whatever stopped it: `putBack` returns
/// it, and nothing here ever removes it. One with no store is only what is left of a delete.
enum DataDirectory {
    /// The mail is all kept, and isn't where the engine looks for it.
    struct NotPutBack: Error, CustomStringConvertible {
        let code: Int
        var description: String { "a store that was moved aside won't go back: \(code)" }
    }

    /// Deletes it all, or throws and keeps it all. Nothing there counts as deleted. A large folder
    /// takes a while. Throws `NotPutBack` if it is kept, but not where it was.
    static func delete(
        _ directory: URL, removeStore: (URL) throws -> Void = removeStore,
        report: (LogLevel, String) -> Void
    ) throws {
        let aside = asideName(for: directory)
        do {
            try move(directory, to: aside)
        } catch POSIXError.ENOENT {
            return
        }
        do {
            try removeStore(store(in: aside))
        } catch CocoaError.fileNoSuchFile {
            // Only bodies, which the server has.
        } catch {
            try putBack(aside, as: directory)
            throw error
        }
        remove(aside, report: report)
    }

    static let removeStore: @Sendable (URL) throws -> Void = {
        try FileManager.default.removeItem(at: $0)
    }

    /// Puts a store that a `delete` moved aside and didn't delete back where the engine looks for
    /// it, unless there is another there now. Then the one moved aside is left alone.
    static func putBack(_ directory: URL) throws(NotPutBack) {
        guard !hasStore(directory) else { return }
        let kept: URL?
        do {
            kept = try setAside(from: directory).first(where: hasStore)
        } catch {
            throw NotPutBack(code: (error as NSError).code)
        }
        guard let kept else { return }
        // With no store in it, what is there now is empty, or only bodies.
        try? move(directory, to: asideName(for: directory))
        try putBack(kept, as: directory)
    }

    private static func putBack(_ aside: URL, as directory: URL) throws(NotPutBack) {
        do {
            try move(aside, to: directory)
        } catch {
            throw NotPutBack(code: (error as NSError).code)
        }
    }

    /// Deletes what earlier deletes left, but never a store.
    static func finishDeleting(_ directory: URL, report: (LogLevel, String) -> Void) {
        do {
            for leftover in try setAside(from: directory) where !hasStore(leftover) {
                remove(leftover, report: report)
            }
        } catch {
            report(.error, "couldn't look for what is left of a store: \((error as NSError).code)")
        }
    }

    private static func remove(_ leftover: URL, report: (LogLevel, String) -> Void) {
        do {
            try FileManager.default.removeItem(at: leftover)
        } catch CocoaError.fileNoSuchFile {
            // `putBack` has just moved it.
        } catch {
            report(.error, "couldn't delete what is left of a store: \((error as NSError).code)")
        }
    }

    /// The name the engine gives it (docs/engine.md, "Opening the engine").
    private static func store(in directory: URL) -> URL {
        directory.appending(path: "store.sqlite")
    }

    /// Whether the folder has a store, or may have: one that can't be looked in counts.
    private static func hasStore(_ directory: URL) -> Bool {
        var info = stat()
        return lstat(store(in: directory).path, &info) == 0 || errno != ENOENT
    }

    private static func asideName(for directory: URL) -> URL {
        directory.appendingPathExtension("deleting-\(UUID().uuidString)")
    }

    /// Every folder moved aside from `directory`.
    private static func setAside(from directory: URL) throws -> [URL] {
        let parent = directory.deletingLastPathComponent()
        let names: [String]
        do {
            names = try FileManager.default.contentsOfDirectory(atPath: parent.path)
        } catch CocoaError.fileReadNoSuchFile {
            return []
        }
        let prefix = directory.lastPathComponent + ".deleting"
        return names.filter { $0.hasPrefix(prefix) }.sorted().map {
            parent.appending(path: $0, directoryHint: .isDirectory)
        }
    }

    /// A rename, which happens whole or not at all. `FileManager` may copy instead.
    private static func move(_ from: URL, to: URL) throws {
        guard rename(from.path, to.path) == 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
    }
}
