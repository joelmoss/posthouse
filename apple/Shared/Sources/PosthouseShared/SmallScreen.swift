import SwiftUI

/// The layout of a screen the app shows in place of the mail, when it has one
/// thing to say: an icon, a title, then what it says and what can be done.
struct SmallScreen<Content: View>: View {
    let icon: String
    let title: String
    @ViewBuilder let content: Content

    var body: some View {
        VStack(spacing: 10) {
            Image(systemName: icon)
                .font(.system(size: 40, weight: .regular))
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            Text(title)
                .font(.title2.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityAddTraits(.isHeader)
            content
        }
        .font(.callout)
        .multilineTextAlignment(.center)
        .frame(width: 320)
        .padding(.horizontal, 48)
        .padding(.vertical, 36)
    }
}
