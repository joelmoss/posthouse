import AppKit
import PosthouseShared

/// The menu bar. The app has no nib, so it is built here.
@MainActor
enum MainMenu {
    static func make() -> NSMenu {
        let menu = NSMenu()
        menu.addItem(submenu(appMenu()))
        menu.addItem(submenu(fileMenu()))
        menu.addItem(submenu(editMenu()))
        menu.addItem(submenu(viewMenu()))
        menu.addItem(submenu(mailboxMenu()))
        menu.addItem(submenu(messageMenu()))
        let window = windowMenu()
        menu.addItem(submenu(window))
        NSApp.windowsMenu = window
        #if DEBUG
            menu.addItem(submenu(debugMenu()))
        #endif
        let help = NSMenu(title: "Help")
        menu.addItem(submenu(help))
        NSApp.helpMenu = help
        return menu
    }

    private static func appMenu() -> NSMenu {
        let name = ProcessInfo.processInfo.processName
        let menu = NSMenu(title: name)
        menu.addItem(
            withTitle: "About \(name)",
            action: #selector(NSApplication.orderFrontStandardAboutPanel(_:)), keyEquivalent: "")
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Sign Out…", action: #selector(AppDelegate.signOut(_:)), keyEquivalent: "")
        menu.addItem(.separator())
        let services = NSMenu(title: "Services")
        menu.addItem(withTitle: "Services", action: nil, keyEquivalent: "").submenu = services
        NSApp.servicesMenu = services
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Hide \(name)", action: #selector(NSApplication.hide(_:)),
            keyEquivalent: "h")
        menu.addItem(
            withTitle: "Hide Others",
            action: #selector(NSApplication.hideOtherApplications(_:)), keyEquivalent: "h"
        ).keyEquivalentModifierMask = [.command, .option]
        menu.addItem(
            withTitle: "Show All", action: #selector(NSApplication.unhideAllApplications(_:)),
            keyEquivalent: "")
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Quit \(name)", action: #selector(NSApplication.terminate(_:)),
            keyEquivalent: "q")
        return menu
    }

    #if DEBUG
        /// Checks that reports reach Sentry. Never in Release builds.
        private static func debugMenu() -> NSMenu {
            let menu = NSMenu(title: "Debug")
            menu.addItem(
                withTitle: "Report a Test Error",
                action: #selector(AppDelegate.reportTestError(_:)), keyEquivalent: "")
            menu.addItem(
                withTitle: "Crash", action: #selector(AppDelegate.crashForTest(_:)),
                keyEquivalent: "")
            return menu
        }
    #endif

    private static func fileMenu() -> NSMenu {
        let menu = NSMenu(title: "File")
        // In any window, or with none, when the app delegate takes them.
        menu.addItem(
            withTitle: "New Message", action: #selector(AppDelegate.newMessage(_:)),
            keyEquivalent: "n")
        menu.addItem(
            withTitle: "Edit Draft", action: #selector(MainWindowController.openDraft(_:)),
            keyEquivalent: "o")
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Close", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
        menu.addItem(
            withTitle: "Save", action: #selector(ComposerWindowController.saveDraft(_:)),
            keyEquivalent: "s")
        menu.addItem(.separator())
        // As in Mail.
        menu.addItem(
            withTitle: "Attach Files…", action: #selector(ComposerWindowController.attachFiles(_:)),
            keyEquivalent: "a"
        ).keyEquivalentModifierMask = [.command, .shift]
        menu.addItem(.separator())
        // Of the Message being read. Return, Space and the menu on each do the same.
        menu.addItem(
            withTitle: "Open Attachment",
            action: #selector(MainWindowController.openAttachment(_:)), keyEquivalent: "")
        // As in Finder.
        menu.addItem(
            withTitle: "Quick Look Attachment",
            action: #selector(MainWindowController.quickLookAttachment(_:)), keyEquivalent: "y")
        menu.addItem(
            withTitle: "Save Attachment…",
            action: #selector(MainWindowController.saveAttachment(_:)), keyEquivalent: "")
        menu.addItem(
            withTitle: "Save All Attachments…",
            action: #selector(MainWindowController.saveAllAttachments(_:)), keyEquivalent: "")
        return menu
    }

    /// The sign-in fields need cut, copy, paste and undo, and a draft the rest.
    private static func editMenu() -> NSMenu {
        let menu = NSMenu(title: "Edit")
        menu.addItem(withTitle: "Undo", action: Selector(("undo:")), keyEquivalent: "z")
        menu.addItem(withTitle: "Redo", action: Selector(("redo:")), keyEquivalent: "Z")
        menu.addItem(.separator())
        menu.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
        menu.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        menu.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        menu.addItem(
            withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        menu.addItem(.separator())
        menu.addItem(submenu(findMenu()))
        menu.addItem(submenu(spellingMenu()))
        return menu
    }

    private static func findMenu() -> NSMenu {
        let menu = NSMenu(title: "Find")
        for (title, key, action) in [
            ("Find…", "f", NSTextFinder.Action.showFindInterface),
            ("Find Next", "g", .nextMatch), ("Find Previous", "G", .previousMatch),
        ] {
            menu.addItem(
                withTitle: title, action: #selector(NSResponder.performTextFinderAction(_:)),
                keyEquivalent: key
            ).tag = action.rawValue
        }
        return menu
    }

    /// As in every Mac app that edits text.
    private static func spellingMenu() -> NSMenu {
        let menu = NSMenu(title: "Spelling and Grammar")
        menu.addItem(
            withTitle: "Show Spelling and Grammar",
            action: #selector(NSText.showGuessPanel(_:)), keyEquivalent: ":")
        menu.addItem(
            withTitle: "Check Document Now", action: #selector(NSText.checkSpelling(_:)),
            keyEquivalent: ";")
        menu.addItem(.separator())
        for (title, action) in [
            (
                "Check Spelling While Typing",
                #selector(NSTextView.toggleContinuousSpellChecking(_:))
            ),
            ("Check Grammar With Spelling", #selector(NSTextView.toggleGrammarChecking(_:))),
            (
                "Correct Spelling Automatically",
                #selector(NSTextView.toggleAutomaticSpellingCorrection(_:))
            ),
        ] {
            menu.addItem(withTitle: title, action: action, keyEquivalent: "")
        }
        return menu
    }

    private static func viewMenu() -> NSMenu {
        let menu = NSMenu(title: "View")
        menu.addItem(
            withTitle: "Show Sidebar",
            action: #selector(NSSplitViewController.toggleSidebar(_:)), keyEquivalent: "s"
        ).keyEquivalentModifierMask = [.command, .control]
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Enter Full Screen", action: #selector(NSWindow.toggleFullScreen(_:)),
            keyEquivalent: "f"
        ).keyEquivalentModifierMask = [.command, .control]
        return menu
    }

    private static func mailboxMenu() -> NSMenu {
        let menu = NSMenu(title: "Mailbox")
        // ⇧⌘N, as Mail's Get All New Mail, which leaves ⌘R for Reply.
        menu.addItem(
            withTitle: "Sync Now", action: #selector(AppDelegate.syncNow(_:)), keyEquivalent: "n"
        ).keyEquivalentModifierMask = [.command, .shift]
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "New Label…", action: #selector(MainWindowController.newLabel(_:)),
            keyEquivalent: "")
        // For the Label whose View is on show. The sidebar's own menu does the same for any.
        menu.addItem(
            withTitle: "Rename Label…", action: #selector(MainWindowController.renameLabel(_:)),
            keyEquivalent: "")
        menu.addItem(
            withTitle: "Delete Label…", action: #selector(MainWindowController.deleteLabel(_:)),
            keyEquivalent: "")
        return menu
    }

    private static let labels = LabelsMenu()

    /// The window says which of each pair applies to the Thread it acts on, or the Message. `e`,
    /// `#`, `!`, `l`, `u`, `s`, `r`, `a` and `f` do the same in the Thread list and the reader.
    private static func messageMenu() -> NSMenu {
        let menu = NSMenu(title: "Message")
        // As in Mail, and in a draft's window alone.
        menu.addItem(
            withTitle: "Send", action: #selector(ComposerWindowController.sendDraft(_:)),
            keyEquivalent: "d"
        ).keyEquivalentModifierMask = [.command, .shift]
        menu.addItem(.separator())
        // As in Mail. The Message is the one with the keyboard in the reader, or the newest.
        menu.addItem(
            withTitle: Answer.reply.title, action: #selector(MainWindowController.reply(_:)),
            keyEquivalent: "r")
        menu.addItem(
            withTitle: Answer.replyAll.title,
            action: #selector(MainWindowController.replyAll(_:)), keyEquivalent: "r"
        ).keyEquivalentModifierMask = [.command, .shift]
        menu.addItem(
            withTitle: Answer.forward.title, action: #selector(MainWindowController.forward(_:)),
            keyEquivalent: "f"
        ).keyEquivalentModifierMask = [.command, .shift]
        menu.addItem(.separator())
        // As Mail's Archive, Mark as Unread and Flag.
        menu.addItem(
            withTitle: "Archive", action: #selector(MainWindowController.archiveThread(_:)),
            keyEquivalent: "a"
        ).keyEquivalentModifierMask = [.command, .control]
        // Not ⌘⌫, which a menu keeps from text fields even while its item is off.
        menu.addItem(
            withTitle: "Delete", action: #selector(MainWindowController.trashThread(_:)),
            keyEquivalent: "\u{8}"
        ).keyEquivalentModifierMask = [.command, .control]
        menu.addItem(
            withTitle: "Delete Message", action: #selector(MainWindowController.trashMessage(_:)),
            keyEquivalent: "\u{8}"
        ).keyEquivalentModifierMask = [.command, .control, .option]
        // With no keys, as they can't be undone. `#` asks the first in the Trash View.
        menu.addItem(
            withTitle: DeleteForeverAlert.title(),
            action: #selector(MainWindowController.deleteForever(_:)), keyEquivalent: "")
        menu.addItem(
            withTitle: DeleteForeverAlert.title(oneMessage: true),
            action: #selector(MainWindowController.deleteMessageForever(_:)), keyEquivalent: "")
        // As Mail's Move to Junk.
        menu.addItem(
            withTitle: "Mark as Junk", action: #selector(MainWindowController.junkMessage(_:)),
            keyEquivalent: "j"
        ).keyEquivalentModifierMask = [.command, .shift]
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Add or Remove Label…",
            action: #selector(MainWindowController.chooseLabel(_:)), keyEquivalent: "l"
        ).keyEquivalentModifierMask = [.command, .control]
        let labelsMenu = NSMenu(title: "Labels")
        labelsMenu.delegate = labels
        menu.addItem(submenu(labelsMenu))
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Mark as Read", action: #selector(MainWindowController.markRead(_:)),
            keyEquivalent: "u"
        ).keyEquivalentModifierMask = [.command, .shift]
        menu.addItem(
            withTitle: "Star", action: #selector(MainWindowController.markStarred(_:)),
            keyEquivalent: "l"
        ).keyEquivalentModifierMask = [.command, .shift]
        return menu
    }

    private static func windowMenu() -> NSMenu {
        let menu = NSMenu(title: "Window")
        menu.addItem(
            withTitle: "Minimize", action: #selector(NSWindow.performMiniaturize(_:)),
            keyEquivalent: "m")
        menu.addItem(
            withTitle: "Zoom", action: #selector(NSWindow.performZoom(_:)), keyEquivalent: "")
        menu.addItem(.separator())
        // The way back to it, once it is closed and a draft's window isn't.
        menu.addItem(
            withTitle: "Mail", action: #selector(AppDelegate.showMail(_:)), keyEquivalent: "0")
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Bring All to Front", action: #selector(NSApplication.arrangeInFront(_:)),
            keyEquivalent: "")
        return menu
    }

    private static func submenu(_ menu: NSMenu) -> NSMenuItem {
        let item = NSMenuItem(title: menu.title, action: nil, keyEquivalent: "")
        item.submenu = menu
        return item
    }
}
