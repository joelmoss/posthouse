import Foundation
import WebKit

#if os(macOS)
    import AppKit
#else
    import UIKit
#endif

/// One open Message's body: a web view made for it alone, as tall as its
/// content, which sits in the reader's own scroll view.
///
/// Scripts are off. The body's `posthouse-part:` images are served from the
/// engine, for this Message only. The page never navigates: a clicked web
/// link goes to `openURL`, and any other link does nothing. The page stays
/// white in dark mode, as mail is written for one.
///
/// A reply shows the message it quotes in one too, below its text. There a link does nothing at
/// all, since a click is as likely meant for the text.
@MainActor
public final class MessageWebView: WKWebView {
    /// Called with the content's height whenever it changes.
    public var onHeightChange: ((CGFloat) -> Void)?
    /// The content's height, once measured.
    public private(set) var contentHeight: CGFloat?
    /// Whether the content, once measured, takes no room, as when a message says nothing.
    public private(set) var isEmpty = false

    private let navigator: Navigator
    private var html: String?
    private var measuring = false
    private var measureAgain = false

    /// `openURL` opens a clicked web link, in the default browser, and
    /// `report` hears parts the engine failed to serve.
    public convenience init(
        mailboxID: Uuid, messageID: Uuid, engine: Engine,
        report: @escaping @Sendable (LogLevel, String) -> Void = { _, _ in },
        openURL: @escaping @MainActor (URL) -> Void
    ) {
        self.init(
            PartSchemeHandler(
                mailboxID: mailboxID, messageID: messageID, engine: engine, report: report),
            openURL: openURL)
        setAccessibilityLabel("Message")
    }

    /// For the message that a draft quotes, whose pictures the engine serves as the draft's own.
    public convenience init(
        quotedBy draftID: Uuid, in mailboxID: Uuid, engine: Engine,
        report: @escaping @Sendable (LogLevel, String) -> Void = { _, _ in }
    ) {
        self.init(
            PartSchemeHandler(
                mailboxID: mailboxID, messageID: draftID, engine: engine, report: report),
            openURL: nil)
        setAccessibilityLabel("Quoted message")
    }

    private init(_ parts: PartSchemeHandler, openURL: (@MainActor (URL) -> Void)?) {
        let config = WKWebViewConfiguration()
        config.defaultWebpagePreferences.allowsContentJavaScript = false
        // No cookies, storage or cache outlive the app.
        config.websiteDataStore = Self.dataStore
        config.setURLSchemeHandler(parts, forURLScheme: PartURL.scheme)
        config.userContentController.addUserScript(
            WKUserScript(
                source: Self.defaultStyleScript, injectionTime: .atDocumentStart,
                forMainFrameOnly: true, in: .defaultClient))
        config.mediaTypesRequiringUserActionForPlayback = .all
        navigator = Navigator(openURL: openURL)
        super.init(frame: .zero, configuration: config)
        navigationDelegate = navigator
        uiDelegate = navigator
        navigator.measure = { [weak self] in
            self?.hasLoaded = true
            self?.measure()
        }
        navigator.reload = { [weak self] in self?.reloadBody() }
        // A force click would preview the link's page.
        allowsLinkPreview = false
        allowsBackForwardNavigationGestures = false
        #if os(macOS)
            appearance = NSAppearance(named: .aqua)
            underPageBackgroundColor = .white
            // As when a mouse is plugged in.
            NotificationCenter.default.addObserver(
                self, selector: #selector(scrollersChanged(_:)),
                name: NSScroller.preferredScrollerStyleDidChangeNotification, object: nil)
        #else
            overrideUserInterfaceStyle = .light
            scrollView.isScrollEnabled = false
            scrollView.backgroundColor = .white
        #endif
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not from a nib")
    }

    /// Shows a body the engine sanitised.
    public func show(_ html: String) {
        guard html != self.html else { return }
        self.html = html
        reloadBody()
    }

    private func reloadBody() {
        guard let html else { return }
        navigator.expectedLoads += 1
        loadHTMLString(html, baseURL: nil)
    }

    // MARK: - Height

    #if os(macOS)
        public override func setFrameSize(_ newSize: NSSize) {
            let widthChanged = newSize.width != frame.width
            super.setFrameSize(newSize)
            if widthChanged && hasLoaded { measure() }
        }

        @objc private func scrollersChanged(_ notification: Notification) {
            if hasLoaded { measure() }
        }

        /// Scrolling up and down moves the reader, which holds every
        /// Message; scrolling sideways moves a body wider than the pane.
        public override func scrollWheel(with event: NSEvent) {
            if abs(event.scrollingDeltaY) >= abs(event.scrollingDeltaX) {
                nextResponder?.scrollWheel(with: event)
            } else {
                super.scrollWheel(with: event)
            }
        }

        /// WebKit would take these for itself, though there is nothing here for them to scroll. It
        /// is offered them as key equivalents first.
        private static func scrolls(_ event: NSEvent) -> Bool {
            let keys: [NSEvent.SpecialKey] = [.pageUp, .pageDown, .home, .end]
            return event.specialKey.map(keys.contains) ?? false
        }

        public override func performKeyEquivalent(with event: NSEvent) -> Bool {
            !Self.scrolls(event) && super.performKeyEquivalent(with: event)
        }

        public override func keyDown(with event: NSEvent) {
            if Self.scrolls(event) {
                nextResponder?.keyDown(with: event)
            } else {
                super.keyDown(with: event)
            }
        }

        /// Takes nothing that is dropped, which goes to whatever it is in: a draft attaches files.
        public override func registerForDraggedTypes(_ newTypes: [NSPasteboard.PasteboardType]) {}

        /// Leaves out of a quote's menu what would open or load something, and do nothing there.
        public override func willOpenMenu(_ menu: NSMenu, with event: NSEvent) {
            super.willOpenMenu(menu, with: event)
            guard navigator.openURL == nil else { return }
            menu.items.removeAll { item in
                let name = item.identifier?.rawValue ?? ""
                return ["Open", "Download", "Reload", "Go"].contains {
                    name.hasPrefix("WKMenuItemIdentifier\($0)")
                }
            }
        }
    #else
        public override func layoutSubviews() {
            let width = bounds.width
            super.layoutSubviews()
            if width != measuredWidth && hasLoaded { measure() }
        }
    #endif

    private var measuredWidth: CGFloat = 0
    /// A body has finished loading, so there is content to measure.
    private var hasLoaded = false

    /// Measures the content: the bottom of the body's contents, rather than
    /// the page's scroll height, which never shrinks below the view's own.
    private func measure() {
        guard !measuring else {
            measureAgain = true
            return
        }
        measuring = true
        measuredWidth = bounds.width
        Task {
            let result = try? await callAsyncJavaScript(
                Self.measureScript, arguments: ["scroller": Self.scrollerHeight],
                contentWorld: .defaultClient)
            measuring = false
            if let result = result as? [NSNumber], result.count == 2 {
                let height = CGFloat(result[0].doubleValue)
                isEmpty = result[1].doubleValue == 0
                if height != contentHeight {
                    contentHeight = height
                    onHeightChange?(height)
                }
            }
            if measureAgain {
                measureAgain = false
                measure()
            }
        }
    }

    /// The room that the scroller of a page wider than the view takes at its foot: none if it lies
    /// over the page. The page can't say while the view has no height, as before it is measured.
    private static var scrollerHeight: CGFloat {
        #if os(macOS)
            guard NSScroller.preferredScrollerStyle == .legacy else { return 0 }
            return NSScroller.scrollerWidth(for: .regular, scrollerStyle: .legacy)
        #else
            return 0
        #endif
    }

    // MARK: - Setup

    private static let dataStore = WKWebsiteDataStore.nonPersistent()

    private static let measureScript = """
        // Web fonts that arrive after the load event change the height.
        await document.fonts.ready;
        const body = document.body;
        if (!body) return [0, 0];
        const range = document.createRange();
        range.selectNodeContents(body);
        const style = getComputedStyle(body);
        const rect = range.getBoundingClientRect();
        const below = parseFloat(style.marginBottom) + parseFloat(style.paddingBottom);
        const page = document.scrollingElement || document.documentElement;
        const isWide = page.scrollWidth > page.clientWidth;
        const bottom = Math.ceil(rect.bottom + window.scrollY + below);
        return [bottom + (isWide ? scroller : 0), rect.height];
        """

    /// Defaults for mail that sets no style of its own, at no specificity,
    /// so any style the mail sets wins. But the page never scrolls up or down, whatever the mail
    /// says: the view is as tall as it is, and a scroller would stand beside the one it is in.
    private static let defaultStyleScript = """
        const style = document.createElement('style');
        style.textContent = `
          :root { overflow-x: auto !important; overflow-y: hidden !important; }
          :where(html) { background: #fff; color: #000; color-scheme: light only; }
          :where(body) {
            margin: 16px 20px;
            font: 14px/1.45 -apple-system, system-ui, sans-serif;
            overflow-wrap: break-word;
          }
        `;
        document.documentElement.prepend(style);
        """
}

/// Lets only the body's own load through, and sends clicked links away.
@MainActor
private final class Navigator: NSObject, WKNavigationDelegate, WKUIDelegate {
    /// Opens a clicked link, or nil if none does anything.
    let openURL: (@MainActor (URL) -> Void)?
    /// How many body loads are on their way, which are let through.
    var expectedLoads = 0
    var measure: () -> Void = {}
    var reload: () -> Void = {}

    init(openURL: (@MainActor (URL) -> Void)?) {
        self.openURL = openURL
    }

    func webView(
        _ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
        preferences: WKWebpagePreferences
    ) async -> (WKNavigationActionPolicy, WKWebpagePreferences) {
        if expectedLoads > 0, action.navigationType == .other,
            action.targetFrame?.isMainFrame == true
        {
            expectedLoads -= 1
            return (.allow, preferences)
        }
        if action.navigationType == .linkActivated, let url = action.request.url,
            case .openInBrowser(let url) = LinkAction(url)
        {
            openURL?(url)
        }
        return (.cancel, preferences)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        measure()
    }

    /// The page's process crashed or was ended: the body is shown again.
    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        reload()
    }

    /// A `target="_blank"` link never opens a window.
    func webView(
        _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
        for action: WKNavigationAction, windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
        nil
    }
}

/// Serves a Message's `posthouse-part:` URLs from the engine, and no other
/// Message's. For a quote, the draft stands for the Message.
@MainActor
final class PartSchemeHandler: NSObject, WKURLSchemeHandler {
    private let mailboxID: Uuid
    private let messageID: Uuid
    private weak var engine: Engine?
    private let report: @Sendable (LogLevel, String) -> Void
    /// The tasks being served, which a stop cancels.
    private var serving: [ObjectIdentifier: Task<Void, Never>] = [:]

    init(
        mailboxID: Uuid, messageID: Uuid, engine: Engine,
        report: @escaping @Sendable (LogLevel, String) -> Void = { _, _ in }
    ) {
        self.mailboxID = mailboxID
        self.messageID = messageID
        self.engine = engine
        self.report = report
    }

    func webView(_ webView: WKWebView, start task: any WKURLSchemeTask) {
        serve(task)
    }

    func webView(_ webView: WKWebView, stop task: any WKURLSchemeTask) {
        stop(task)
    }

    func serve(_ task: any WKURLSchemeTask) {
        guard let url = task.request.url, let part = PartURL(url), part.messageID == messageID,
            let engine
        else {
            task.didFailWithError(URLError(.fileDoesNotExist))
            return
        }
        let key = ObjectIdentifier(task)
        serving[key] = Task { [weak self, mailboxID] in
            var found: Part?
            do {
                found = try await engine.part(
                    mailboxId: mailboxID, messageId: part.messageID, part: part.part)
            } catch EngineError.NotFound, EngineError.SignedOut {
                // A part the Message lacks, or a window closing.
            } catch {
                self?.report(.error, "couldn't serve a part: \(error)")
            }
            // A stopped task must never be answered.
            guard let self, !Task.isCancelled, self.serving.removeValue(forKey: key) != nil
            else { return }
            guard let found else {
                task.didFailWithError(URLError(.fileDoesNotExist))
                return
            }
            task.didReceive(
                URLResponse(
                    url: url, mimeType: found.contentType,
                    expectedContentLength: found.bytes.count,
                    textEncodingName: found.charset))
            task.didReceive(found.bytes)
            task.didFinish()
        }
    }

    func stop(_ task: any WKURLSchemeTask) {
        serving.removeValue(forKey: ObjectIdentifier(task))?.cancel()
    }
}
