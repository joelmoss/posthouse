import AppKit
import PosthouseShared

/// The signed-in window: the sidebar, the Thread list and the reader, in an
/// `NSSplitViewController` whose pane sizes and collapsed sidebar are
/// remembered.
@MainActor
final class MainWindowController: NSWindowController, NSToolbarDelegate {
    let sidebarController: SidebarViewController
    let listController: ThreadListViewController

    init(session: Session) {
        let split = NSSplitViewController()
        split.splitView.isVertical = true
        split.splitView.dividerStyle = .thin
        split.splitView.autosaveName = "Main"

        // One list, shown by the Thread list and picked from the sidebar.
        let threadList = ThreadList(session: session)
        sidebarController = SidebarViewController(session: session, list: threadList)
        listController = ThreadListViewController(list: threadList)
        let sidebar = NSSplitViewItem(sidebarWithViewController: sidebarController)
        sidebar.minimumThickness = 180
        sidebar.maximumThickness = 320
        sidebar.canCollapse = true

        // The reader (#73) fills the last pane.
        let list = NSSplitViewItem(contentListWithViewController: listController)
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

        // Tab moves between the sidebar and the Thread list; the reader
        // (#73) joins the loop when it has something to focus.
        _ = sidebarController.view
        _ = listController.view
        window.autorecalculatesKeyViewLoop = false
        sidebarController.outlineView.nextKeyView = listController.tableView
        listController.tableView.nextKeyView = sidebarController.outlineView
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
