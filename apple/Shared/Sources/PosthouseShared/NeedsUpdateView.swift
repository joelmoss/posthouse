import SwiftUI

/// Shown when a newer Posthouse has used the mail kept on this device, which
/// this version can't open. It offers nothing that would delete that mail.
public struct NeedsUpdateView: View {
    /// Quits the app, where an app can.
    private let quit: (() -> Void)?

    public init(quit: (() -> Void)? = nil) {
        self.quit = quit
    }

    public var body: some View {
        VStack(spacing: 10) {
            Image(systemName: "arrow.up.circle.fill")
                .font(.system(size: 40, weight: .regular))
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            Text("Update Posthouse")
                .font(.title2.weight(.semibold))
                .accessibilityAddTraits(.isHeader)
            Text(
                "A newer version of Posthouse has used the mail kept on this "
                    + "\(Posthouse.device), and this version can’t open it."
            )
            .fixedSize(horizontal: false, vertical: true)
            Text("Install the latest version, then open Posthouse again. Nothing has been deleted.")
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if let quit {
                Button(action: quit) {
                    Text("Quit Posthouse").frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
                .keyboardShortcut(.defaultAction)
                .padding(.top, 18)
            }
        }
        .font(.callout)
        .multilineTextAlignment(.center)
        .frame(width: 320)
        .padding(.horizontal, 48)
        .padding(.vertical, 36)
    }
}
