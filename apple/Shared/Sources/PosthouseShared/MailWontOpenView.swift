import SwiftUI

/// Shown when the mail kept on this device wouldn't open at launch. It is kept
/// until it opens, or the person has it deleted.
public struct MailWontOpenView: View {
    private let session: Session
    /// Quits the app, where an app can.
    private let quit: (() -> Void)?

    @State private var askingToDelete = false

    public init(session: Session, quit: (() -> Void)? = nil) {
        self.session = session
        self.quit = quit
    }

    public var body: some View {
        SmallScreen(
            icon: "exclamationmark.circle.fill", title: "Posthouse Can’t Open Your Mail"
        ) {
            Text(session.mailProblem.text)
                .fixedSize(horizontal: false, vertical: true)
            // It says that the mail is still there, which stops being so during a delete.
            Text(session.mailProblem.whatIsLeft)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .opacity(session.mailRepair == .deleting ? 0 : 1)
                .accessibilityHidden(session.mailRepair == .deleting)
            buttons
                .controlSize(.large)
                .padding(.top, 18)
            // Always there, so the window keeps its size.
            Text(line ?? " ")
                .foregroundStyle(session.mailRepair == nil ? .red : .secondary)
                .frame(maxWidth: .infinity, minHeight: 36, alignment: .top)
                .padding(.top, 4)
                .accessibilityHidden(line == nil)
        }
        .onChange(of: line) { _, line in
            if let line { AccessibilityNotification.Announcement(line).post() }
        }
        .alert("Delete the mail kept on this \(Posthouse.device)?", isPresented: $askingToDelete) {
            Button("Delete and Sync Again", role: .destructive) {
                Task { await session.deleteMailAndSyncAgain() }
            }
            // Return's button, so pressing it twice deletes nothing.
            Button("Cancel", role: .cancel) {}
                .keyboardShortcut(.defaultAction)
        } message: {
            Text(
                "Changes and drafts that haven’t been sent from this \(Posthouse.device) yet are "
                    + "lost for good. Mail on the server is safe, and Posthouse downloads it again."
            )
        }
    }

    private var buttons: some View {
        VStack(spacing: 10) {
            Group {
                Button {
                    Task { await session.openMailAgain() }
                } label: {
                    label("Try Again", working: session.mailRepair == .tryingAgain)
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
                if session.mailProblem.canDelete {
                    Button {
                        askingToDelete = true
                    } label: {
                        label("Delete and Sync Again…", working: session.mailRepair == .deleting)
                    }
                }
            }
            .disabled(session.mailRepair != nil)
            // Always on: quitting part-way through a delete is safe.
            if let quit {
                Button(action: quit) { label("Quit Posthouse", working: false) }
            }
        }
    }

    private func label(_ title: String, working: Bool) -> some View {
        HStack(spacing: 8) {
            if working { ProgressView().controlSize(.small) }
            Text(title)
        }
        .frame(maxWidth: .infinity)
    }

    /// What is happening, or how the last try went. VoiceOver says each new one.
    private var line: String? {
        switch session.mailRepair {
        case .tryingAgain: return "Opening your mail…"
        case .deleting: return "Deleting the mail kept on this \(Posthouse.device)…"
        case nil: break
        }
        // To the second, so another failure never looks like the last one.
        return session.lastFailedTry.map { time in
            "Tried at \(time.formatted(date: .omitted, time: .standard)). "
                + session.mailProblem.outcome
        }
    }
}

extension MailProblem {
    /// Whether there is mail where the engine looks for it.
    fileprivate var canDelete: Bool {
        switch self {
        case .wontOpen, .wontDelete: return true
        case .wontPutBack, .wontStartAfresh: return false
        }
    }

    var text: String {
        switch self {
        case .wontOpen:
            return "The mail kept on this \(Posthouse.device) couldn’t be opened. "
                + "This may pass, so try again first."
        case .wontDelete:
            return "The mail kept on this \(Posthouse.device) couldn’t be opened, "
                + "and it couldn’t be deleted."
        case .wontPutBack:
            return "The mail kept on this \(Posthouse.device) couldn’t be deleted, "
                + "and Posthouse couldn’t put it back where it was."
        case .wontStartAfresh:
            return "The mail kept on this \(Posthouse.device) was deleted, "
                + "but Posthouse couldn’t start afresh."
        }
    }

    var whatIsLeft: String {
        switch self {
        case .wontOpen, .wontDelete:
            return "Nothing has been deleted."
        case .wontPutBack:
            return "The mail is still on this \(Posthouse.device). To put it back, try again, "
                + "or quit and open Posthouse again."
        case .wontStartAfresh:
            return "Mail on the server is safe. Once Posthouse opens, it downloads it again."
        }
    }

    /// How the last try went.
    fileprivate var outcome: String {
        switch self {
        case .wontOpen: return "It still won’t open."
        case .wontDelete: return "It wouldn’t delete."
        case .wontPutBack: return "It couldn’t be put back."
        case .wontStartAfresh: return "Posthouse couldn’t start afresh."
        }
    }
}
