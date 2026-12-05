import AppKit
import PosthouseShared
import SwiftUI

/// The signed-in window: the sidebar, the Thread list and the reader, in an
/// `NSSplitViewController` whose pane sizes and collapsed sidebar are
/// remembered.
@MainActor
final class MainWindowController: NSWindowController, NSToolbarDelegate {
    init(session: Session) {
        let split = NSSplitViewController()
        split.splitView.isVertical = true
        split.splitView.dividerStyle = .thin
        split.splitView.autosaveName = "Main"

        let sidebar = NSSplitViewItem(
            sidebarWithViewController: SidebarViewController(session: session))
        sidebar.minimumThickness = 180
        sidebar.maximumThickness = 320
        sidebar.canCollapse = true

        // The Thread list (#71) and the reader (#73) fill these.
        let list = NSSplitViewItem(
            contentListWithViewController: EmptyPaneViewController(text: nil))
        list.minimumThickness = 280
        let reader = NSSplitViewItem(
            viewController: EmptyPaneViewController(text: "No Thread Selected"))
        reader.minimumThickness = 360

        split.splitViewItems = [sidebar, list, reader]

        let window = NSWindow(contentViewController: split)
        window.styleMask = [
            .titled, .closable, .miniaturizable, .resizable, .fullSizeContentView,
        ]
        window.title = Posthouse.name
        window.titleVisibility = .hidden
        window.toolbarStyle = .unified
        window.setContentSize(NSSize(width: 1100, height: 720))
        window.minSize = NSSize(width: 860, height: 480)
        super.init(window: window)

        let toolbar = NSToolbar(identifier: "Main")
        toolbar.delegate = self
        toolbar.displayMode = .iconOnly
        window.toolbar = toolbar

        window.center()
        window.setFrameAutosaveName("Main")
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    // MARK: - Toolbar

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [.toggleSidebar, .sidebarTrackingSeparator]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        toolbarDefaultItemIdentifiers(toolbar)
    }

    func toolbar(
        _ toolbar: NSToolbar, itemForItemIdentifier itemIdentifier: NSToolbarItem.Identifier,
        willBeInsertedIntoToolbar flag: Bool
    ) -> NSToolbarItem? {
        nil
    }
}

/// The sidebar: each Mailbox with its Labels (#72) above, and the sync
/// status at its foot.
@MainActor
final class SidebarViewController: NSViewController {
    private let session: Session

    init(session: Session) {
        self.session = session
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func loadView() {
        let view = NSView()
        let footer = NSHostingView(rootView: SyncStatusFooter(session: session))
        footer.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(footer)
        NSLayoutConstraint.activate([
            footer.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            footer.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            footer.bottomAnchor.constraint(equalTo: view.bottomAnchor),
        ])
        self.view = view
    }
}

/// One quiet line saying what syncing is doing. Never an alert.
struct SyncStatusFooter: View {
    let session: Session

    var body: some View {
        HStack(spacing: 6) {
            icon
                .frame(width: 14, height: 14)
            Text(session.status.label())
                .lineLimit(1)
                .truncationMode(.tail)
            Spacer(minLength: 0)
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .help(help)
        .accessibilityElement(children: .combine)
        .animation(.default, value: session.status)
    }

    @ViewBuilder private var icon: some View {
        switch session.status {
        case .idle:
            Image(systemName: "checkmark.circle")
        case .syncing:
            ProgressView().controlSize(.mini)
        case .offline:
            Image(systemName: "wifi.slash")
        case .upgradeRequired:
            Image(systemName: "arrow.down.circle")
        case .failing:
            Image(systemName: "exclamationmark.triangle")
        }
    }

    private var help: String {
        switch session.status {
        case .upgradeRequired:
            "This version of Posthouse is too old for the server."
        default:
            ""
        }
    }
}

/// A pane with nothing to show yet, with an optional centred line.
@MainActor
final class EmptyPaneViewController: NSViewController {
    private let text: String?

    init(text: String?) {
        self.text = text
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    override func loadView() {
        let view = NSView()
        if let text {
            let label = NSTextField(labelWithString: text)
            label.font = .preferredFont(forTextStyle: .title3)
            label.textColor = .tertiaryLabelColor
            label.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(label)
            NSLayoutConstraint.activate([
                label.centerXAnchor.constraint(equalTo: view.centerXAnchor),
                label.centerYAnchor.constraint(equalTo: view.centerYAnchor),
            ])
        }
        self.view = view
    }
}
