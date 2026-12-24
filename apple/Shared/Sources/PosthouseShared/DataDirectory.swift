import Foundation

/// Deletes the engine's data directory, once the person has agreed to it.
enum DataDirectory {
    /// Deletes it all, or throws and keeps it all. Nothing there counts as deleted. A large folder
    /// takes a while.
    ///
    /// It is renamed first, so the app quitting part-way never leaves half a store where the engine
    /// looks for one: `finishDeleting` does the rest at the next launch. Then the store goes, since
    /// only it can hold what the server doesn't. If it won't, everything is put back.
    static func delete(
        _ directory: URL, report: @Sendable (LogLevel, String) -> Void
    ) throws {
        let files = FileManager.default
        let leftover = leftover(of: directory)
        do {
            try? files.removeItem(at: leftover)
            try files.moveItem(at: directory, to: leftover)
        } catch CocoaError.fileNoSuchFile {
            return
        }
        do {
            // The name the engine gives it (docs/engine.md, "Opening the engine").
            try files.removeItem(at: leftover.appending(path: "store.sqlite"))
        } catch CocoaError.fileNoSuchFile {
            // Only bodies, which the server has.
        } catch {
            try files.moveItem(at: leftover, to: directory)
            throw error
        }
        finishDeleting(directory, report: report)
    }

    /// Deletes what an earlier `delete` left.
    static func finishDeleting(
        _ directory: URL, report: @Sendable (LogLevel, String) -> Void
    ) {
        do {
            try FileManager.default.removeItem(at: leftover(of: directory))
        } catch CocoaError.fileNoSuchFile {
        } catch {
            report(.error, "couldn't delete what is left of a store: \((error as NSError).code)")
        }
    }

    private static func leftover(of directory: URL) -> URL {
        directory.appendingPathExtension("deleting")
    }
}
