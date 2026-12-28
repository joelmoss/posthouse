import Foundation

/// The files on their way out of the app, to where the person saved or dropped them. The app stays
/// until they are there: nobody would find out that one never came.
@MainActor
final class FilesUnderWay {
    /// How many each piece of work still has, and what stops it.
    private var work: [UUID: (files: () -> Int, cancel: () -> Void)] = [:]
    /// Called when one couldn't be put there, which has been said beside its attachment.
    var onFailure: () -> Void = {}

    var count: Int { work.values.reduce(0) { $0 + $1.files() } }

    /// Counts this many files, as there are by then, while `write` puts them there. `cancel` stops their downloads, and
    /// `write` returns soon after.
    func count<Result>(
        _ files: @escaping @autoclosure () -> Int = 1, cancel: @escaping () -> Void,
        during write: @MainActor () async -> Result
    ) async -> Result {
        let id = UUID()
        work[id] = (files, cancel)
        defer { work[id] = nil }
        return await write()
    }

    func cancel() {
        for one in work.values { one.cancel() }
    }

    /// Returns once there are none, or after this long.
    func finish(within patience: Duration) async {
        let end = ContinuousClock.now + patience
        while count > 0, ContinuousClock.now < end {
            try? await Task.sleep(for: .milliseconds(50))
        }
    }
}
