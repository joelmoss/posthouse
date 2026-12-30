import AppKit
import Observation
import PosthouseShared

/// Quitting and signing out, which end the windows drafts are written in.
///
/// Each is an attempt. It holds the windows still, keeps what is typed in them, and asks about what
/// can't be. What the person agrees to lose, they agree to for that attempt alone, and it ends with
/// it.
@MainActor
final class Leaving {
    /// Asks whether to sign out, given how many changes that would lose, or nil if nobody can tell.
    var askToSignOut: @MainActor (Int?) async -> Bool = { _ in false }
    /// Asks whether to lose this many files that are still being saved, to quit or to sign out.
    var askToLoseFiles: @MainActor (Int, FilesAlert.Reason) async -> Bool = { _, _ in true }
    /// Says that signing out failed.
    var onFailure: @MainActor (any Error) async -> Void = { _ in }

    private let session: Session
    private let composers: Composers
    /// How long the last changes have to reach the server as the person signs out.
    var patience = Duration.seconds(3)
    private(set) var isQuitting = false
    private var isSigningOut = false

    init(session: Session, composers: Composers) {
        self.session = session
        self.composers = composers
    }

    /// The windows an attempt holds, and those whose loss was agreed to.
    @MainActor
    private final class Attempt {
        private(set) var windows: [ComposerWindowController] = []
        private var agreed: Set<ObjectIdentifier> = []
        /// How many `failures` each had as it was held. One can fail while another is waited for.
        private var failures: [ObjectIdentifier: Int] = [:]

        /// Those with a file that couldn't be added since they were held, which say so.
        private var refused: [ComposerWindowController] {
            windows.filter { $0.failures != failures[ObjectIdentifier($0)] }
        }

        /// Holds these too, and keeps what is typed in all of them. If files that were still being
        /// added couldn't be, it returns their windows, and nothing may go.
        func finish(_ open: [ComposerWindowController]) async -> [ComposerWindowController] {
            for window in open where !windows.contains(where: { $0 === window }) {
                window.hold()
                failures[ObjectIdentifier(window)] = window.failures
                windows.append(window)
            }
            for window in windows { await window.keeper.addAll() }
            guard refused.isEmpty else { return refused }
            for window in windows { await window.keeper.finishToLeave() }
            return refused
        }

        /// Whether losing this window's draft would lose nothing, or has been agreed to.
        func agrees(to window: ComposerWindowController) -> Bool {
            window.loss == .nothing || agreed.contains(ObjectIdentifier(window))
        }

        /// Whether it holds all of these, and nothing would be lost with them that wasn't agreed
        /// to, or that nobody has read of.
        func covers(_ open: [ComposerWindowController]) -> Bool {
            refused.isEmpty
                && open.allSatisfy { window in
                    windows.contains { $0 === window } && agrees(to: window)
                }
        }

        /// Asks about each of these losses not agreed to yet. Returns whether the person agrees to
        /// them all.
        func ask(about losses: Set<DraftKeeper.Loss>) async -> Bool {
            for window in windows where losses.contains(window.loss) && !agrees(to: window) {
                guard await window.agreesToLoss() else { return false }
                agreed.insert(ObjectIdentifier(window))
            }
            return true
        }

        /// Forgets the drafts that nobody could find again, of those that the person agreed to
        /// lose. Any other is still in the store, and its window opens again at the next launch.
        func forgetWhatWasAgreed() async {
            for window in windows where agreed.contains(ObjectIdentifier(window)) {
                await window.forgetIfUnreachable()
            }
        }

        func end() {
            for window in windows { window.release() }
            (windows, failures) = ([], [:])
        }
    }

    // MARK: - Quitting

    /// Keeps and saves all that is open, asks about what can't be, and ends the engine's work.
    /// Returns whether the app may quit. If the person would rather not, writing goes on.
    func quit() async -> Bool {
        isQuitting = true
        let attempt = Attempt()
        let quits = await finishToQuit(attempt)
        if !quits {
            attempt.end()
            composers.isStopped = false
            isQuitting = false
        }
        return quits
    }

    /// Returns whether the person agrees to lose what can't be kept, if anything can't.
    private func finishToQuit(_ attempt: Attempt) async -> Bool {
        repeat {
            guard showNone(of: await attempt.finish(composers.windows)) else { return false }
            // A draft that couldn't be opened again counts too.
            guard await attempt.ask(about: [.text, .wayBack]) else { return false }
            // The last saves get a moment to reach the server.
            await session.engine?.finishSaves()
            guard await filesMayGo(to: .quit) else { return false }
            // Another draft may have been opened meanwhile, or the sign-in may have ended.
        } while !attempt.covers(composers.windows)
        composers.isStopped = true
        await attempt.forgetWhatWasAgreed()
        // So that no request is cut off halfway, and every change is kept.
        await session.engine?.stop()
        await session.actions.finish()
        // Only a sign-in that has ended meanwhile, and taken the store with it, leaves more to ask.
        return await attempt.ask(about: [.text])
    }

    /// Gives the files being saved a moment to get there, then asks about any that haven't. Returns
    /// whether the person agrees to lose them, and stops them then. So it never waits long for a
    /// slow line, or for a disk that doesn't answer.
    private func filesMayGo(to reason: FilesAlert.Reason) async -> Bool {
        let files = composers.files
        await files.finish(within: patience)
        guard files.count > 0 else { return true }
        guard await askToLoseFiles(files.count, reason) else { return false }
        files.cancel()
        // One that is being written gets to its end, or half of it would be left there.
        await files.finish(within: patience)
        return true
    }

    /// Brings these forward, the first in front. Returns whether there were none.
    private func showNone(of refused: [ComposerWindowController]) -> Bool {
        for window in refused.reversed() { composers.show(window) }
        return refused.isEmpty
    }

    // MARK: - Signing out

    /// Signs out, once the person has agreed to what that loses. Then the windows close, but for
    /// any with text that nobody agreed to lose, as when the server ended the sign-in first: that
    /// can still be copied.
    func signOut() async {
        guard session.canSignOut, !isSigningOut else { return }
        isSigningOut = true
        let attempt = Attempt()
        defer {
            isSigningOut = false
            attempt.end()
        }
        guard showNone(of: await attempt.finish(composers.windows)) else { return }
        let agreed = await agreeAndSignOut(attempt)
        while session.isSigningOut, session.engine != nil { await sessionChange() }
        guard session.engine == nil else { return }
        for window in attempt.windows where agreed || attempt.agrees(to: window) {
            await window.window?.closeFromRunLoop()
        }
    }

    /// Returns whether the person agreed to sign out and lose what they were told of.
    private func agreeAndSignOut(_ attempt: Attempt) async -> Bool {
        while session.engine != nil {
            await sendLastChanges()
            let unsent = session.unsentActions
            // Text that was never kept isn't in that count. Nor is anything once the server has
            // ended the sign-in, which closes the store some time before the app hears. So this is
            // asked after the count: between them, the two questions tell of all that would be
            // lost.
            guard await attempt.ask(about: [.text]), session.engine != nil,
                await askToSignOut(unsent), await filesMayGo(to: .signOut)
            else { return false }
            do {
                // A change made while the question was up, as when a body became Read, is asked
                // about.
                if try await session.signOut(warnedOf: unsent) { return true }
            } catch EngineError.SignedOut {
                // The server ended the sign-in meanwhile.
                return true
            } catch {
                await onFailure(error)
                return false
            }
        }
        return false
    }

    /// Gives the last saves a moment to reach the server, and so any other change, such as the
    /// delete of a draft that was emptied, so that they aren't warned of. It waits for nothing if
    /// the server can't be reached.
    private func sendLastChanges() async {
        let end = ContinuousClock.now + patience
        await session.actions.finish()
        await session.engine?.finishSaves()
        while ContinuousClock.now < end, [.idle, .syncing, .connecting].contains(session.status),
            let unsent = session.unsentActions, unsent > 0
        {
            try? await Task.sleep(for: .milliseconds(50))
        }
    }

    private func sessionChange() async {
        await withCheckedContinuation { continuation in
            withObservationTracking {
                _ = session.engine
                _ = session.isSigningOut
            } onChange: {
                // The change shows once this returns.
                Task { @MainActor in continuation.resume() }
            }
        }
    }
}
