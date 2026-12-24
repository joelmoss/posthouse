import Foundation

/// Deletes the engine's data directory, once the person has agreed to it.
///
/// The directory is first moved aside, to a name of its own that ends in `.deleting` and an ID, so
/// the app quitting part-way never leaves half a store where the engine looks for one. Then the
/// store goes, since only it can hold what the server doesn't, and then the rest. So a folder that
/// was moved aside and still has a store was never deleted, whatever stopped it: `putBack` returns
/// it, and nothing here ever removes it. One with no store is only what is left of a delete.
///
/// A store moved aside may be anyone's. A launch opens a store without asking the server whose it
/// is, so the name also says which Device's tokens were beside it, and a launch puts back only its
/// own. A sign-in puts back any, since it has the engine confirm the User before it opens one.
enum DataDirectory {
    /// The mail is all kept, and isn't where the engine looks for it.
    struct NotPutBack: Error, CustomStringConvertible {
        let code: Int
        /// Where it is.
        let aside: URL
        var description: String { "a store that was moved aside won't go back: \(code)" }
    }

    /// There was nothing to delete, and a store that another copy of the app moved aside. The person
    /// may have agreed to delete that one, or not, so it is kept.
    struct MovedAside: Error {}

    /// Deletes it all, or throws and keeps it all. Nothing there counts as deleted. A large folder
    /// takes a while. Throws `NotPutBack` if it is kept, but not where it was.
    ///
    /// `device` is whose tokens are beside the store, or `nil` in a sign-in, which has none.
    static func delete(
        _ directory: URL, device: UUID?, removeStore: (URL) throws -> Void = removeStore,
        report: (LogLevel, String) -> Void
    ) throws {
        if hasStore(directory) == false, storeAside(from: directory, device, report) != nil {
            throw MovedAside()
        }
        let aside = asideName(for: directory, device: device)
        do {
            try move(directory, to: aside)
        } catch POSIXError.ENOENT {
            return
        }
        do {
            try removeStore(storeFile(in: aside))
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
    /// it, and says whether it did. If there is another there now, the one moved aside is left alone.
    ///
    /// With `device`, only a store that was beside that Device's tokens goes back. `known` is one
    /// this run of the app moved aside: it needn't be looked for.
    static func putBack(
        _ directory: URL, device: UUID?, known: URL?, report: (LogLevel, String) -> Void
    ) throws(NotPutBack) -> Bool {
        let inPlace = hasStore(directory)
        if inPlace != true, let known, belongs(known, to: device), hasStore(known) != false {
            try putBack(known, as: directory)
            return true
        }
        guard inPlace == false, let kept = storeAside(from: directory, device, report) else {
            return false
        }
        try putBack(kept, as: directory)
        return true
    }

    private static func putBack(_ aside: URL, as directory: URL) throws(NotPutBack) {
        // With no store in it, what is there now is empty, or only bodies.
        if hasStore(directory) == false {
            try? move(directory, to: asideName(for: directory, device: nil))
        }
        do {
            try move(aside, to: directory)
        } catch {
            throw NotPutBack(code: (error as NSError).code, aside: aside)
        }
    }

    /// A store moved aside, if there is one: any, or one that was beside this Device's tokens. If
    /// the folder it would be in can't be listed, nothing says that there ever was one.
    private static func storeAside(
        from directory: URL, _ device: UUID?, _ report: (LogLevel, String) -> Void
    ) -> URL? {
        do {
            return try setAside(from: directory).first {
                belongs($0, to: device) && hasStore($0) != false
            }
        } catch {
            report(
                .error, "couldn't look for a store that was moved aside: \((error as NSError).code)")
            return nil
        }
    }

    private static func belongs(_ aside: URL, to device: UUID?) -> Bool {
        guard let device else { return true }
        return aside.lastPathComponent.contains(device.uuidString)
    }

    /// Deletes what earlier deletes left, but never a store.
    static func finishDeleting(_ directory: URL, report: (LogLevel, String) -> Void) {
        do {
            for leftover in try setAside(from: directory) where hasStore(leftover) == false {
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

    /// The file that has to go for a store to be deleted: the database, by the name the engine gives
    /// it (docs/engine.md, "Opening the engine"), or its WAL when that is all there is.
    private static func storeFile(in directory: URL) -> URL {
        let onlyWAL =
            directory.lastPathComponent.contains(asideWAL) || hasOnlyWAL(directory)
        return directory.appending(path: onlyWAL ? "store.sqlite-wal" : "store.sqlite")
    }

    /// Whether the folder has a store, or `nil` if it can't be looked in.
    ///
    /// Where the engine looks, a WAL with changes in it and no database is one too: the engine won't
    /// open it, and the person hasn't agreed to lose it. In a folder moved aside it is only what is
    /// left of a delete, unless the name says that there was no database to begin with.
    private static func hasStore(_ directory: URL) -> Bool? {
        guard let size = size(of: storeFile(in: directory)) else { return nil }
        return size >= 0
    }

    private static func hasOnlyWAL(_ directory: URL) -> Bool {
        guard !directory.lastPathComponent.contains(asideMark),
            let database = size(of: directory.appending(path: "store.sqlite")),
            let wal = size(of: directory.appending(path: "store.sqlite-wal"))
        else { return false }
        return database <= 0 && wal > 0
    }

    /// The file's size, -1 if there is none, or `nil` if it can't be looked at.
    private static func size(of file: URL) -> Int64? {
        var info = stat()
        if lstat(file.path, &info) == 0 { return info.st_size }
        return errno == ENOENT ? -1 : nil
    }

    private static let asideMark = ".deleting"
    /// Marks a folder whose store was only a WAL as it was moved aside.
    private static let asideWAL = ".deleting-wal-"

    private static func asideName(for directory: URL, device: UUID?) -> URL {
        var name = directory.lastPathComponent
        name += hasOnlyWAL(directory) ? asideWAL : asideMark + "-"
        if let device { name += device.uuidString + "-" }
        return directory.deletingLastPathComponent()
            .appending(path: name + UUID().uuidString, directoryHint: .isDirectory)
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
        let prefix = directory.lastPathComponent + asideMark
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
