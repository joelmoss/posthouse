import AppKit

extension NSWindow {
    /// Closes it from code, which is always to be done with this. It ends any question on it first,
    /// which counts as a no: AppKit never answers for a sheet whose window has gone, and whoever
    /// asked would wait for ever.
    func closeWithItsSheets() {
        endSheets()
        close()
    }

    private func endSheets() {
        // From the last, since ending the first would only show the next.
        for sheet in sheets.reversed() {
            sheet.endSheets()
            endSheet(sheet)
        }
    }

    /// Closes it from the run loop. The last one to close quits the app, which waits for its own work
    /// to finish, and none would run while a task still held the main actor. Returns whether it closed,
    /// which it does only if `mayClose` still says so by then.
    @discardableResult
    func closeFromRunLoop(if mayClose: @escaping @MainActor () -> Bool = { true }) async -> Bool {
        await withCheckedContinuation { continuation in
            RunLoop.main.perform(inModes: [.common]) {
                let closes = MainActor.assumeIsolated {
                    guard mayClose() else { return false }
                    self.closeWithItsSheets()
                    return true
                }
                continuation.resume(returning: closes)
            }
        }
    }
}
