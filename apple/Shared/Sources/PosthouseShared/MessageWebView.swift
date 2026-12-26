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
@MainActor
public final class MessageWebView: WKWebView {
    /// Called with the content's height whenever it changes.
    public var onHeightChange: ((CGFloat) -> Void)?
    /// The content's height, once measured.
    public private(set) var contentHeight: CGFloat?

    private let navigator: Navigator
    private var html: String?
    private var measuring = false
    private var measureAgain = false

    /// `openURL` opens a clicked web link, in the default browser, and
    /// `report` hears parts the engine failed to serve.
    public init(
        mailboxID: Uuid, messageID: Uuid, engine: Engine,
        report: @escaping @Sendable (LogLevel, String) -> Void = { _, _ in },
        openURL: @escaping @MainActor (URL) -> Void
    ) {
        let config = WKWebViewConfiguration()
        config.defaultWebpagePreferences.allowsContentJavaScript = false
        // No cookies, storage or cache outlive the app.
        config.websiteDataStore = Self.dataStore
        config.setURLSchemeHandler(
            PartSchemeHandler(
                mailboxID: mailboxID, messageID: messageID, engine: engine, report: report),
            forURLScheme: PartURL.scheme)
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
        #else
            overrideUserInterfaceStyle = .light
            scrollView.isScrollEnabled = false
            scrollView.backgroundColor = .white
        #endif
        setAccessibilityLabel("Message")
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

        /// Scrolling up and down moves the reader, which holds every
        /// Message; scrolling sideways moves a body wider than the pane.
        public override func scrollWheel(with event: NSEvent) {
            if abs(event.scrollingDeltaY) >= abs(event.scrollingDeltaX) {
                nextResponder?.scrollWheel(with: event)
            } else {
                super.scrollWheel(with: event)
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
                Self.measureScript, contentWorld: .defaultClient)
            measuring = false
            if let height = (result as? NSNumber).map({ CGFloat($0.doubleValue) }),
                height != contentHeight
            {
                contentHeight = height
                onHeightChange?(height)
            }
            if measureAgain {
                measureAgain = false
                measure()
            }
        }
    }

    // MARK: - Setup

    private static let dataStore = WKWebsiteDataStore.nonPersistent()

    private static let measureScript = """
        // Web fonts that arrive after the load event change the height.
        await document.fonts.ready;
        const body = document.body;
        if (!body) return 0;
        const range = document.createRange();
        range.selectNodeContents(body);
        const style = getComputedStyle(body);
        const bottom = range.getBoundingClientRect().bottom + window.scrollY;
        return Math.ceil(bottom + parseFloat(style.marginBottom) + parseFloat(style.paddingBottom));
        """

    /// Defaults for mail that sets no style of its own, at no specificity,
    /// so any style the mail sets wins.
    private static let defaultStyleScript = """
        const style = document.createElement('style');
        style.textContent = `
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
    let openURL: @MainActor (URL) -> Void
    /// How many body loads are on their way, which are let through.
    var expectedLoads = 0
    var measure: () -> Void = {}
    var reload: () -> Void = {}

    init(openURL: @escaping @MainActor (URL) -> Void) {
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
            openURL(url)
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
/// Message's.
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
