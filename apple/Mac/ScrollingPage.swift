import AppKit

/// What a scroll view holds when the keyboard scrolls it: Space, the arrows, Page Up and Down, Home
/// and End. A web view in it passes on the keys it doesn't use.
@MainActor
class ScrollingPage: NSView {
    private static let line: CGFloat = 40
    /// Where an animated scroll under way will end. The next key goes on from there, or it would
    /// lose what is left of it.
    private var goal: CGFloat?

    override var isFlipped: Bool { true }

    override func keyDown(with event: NSEvent) {
        let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            .subtracting([.capsLock, .numericPad, .function])
        if event.charactersIgnoringModifiers == " " && modifiers.subtracting(.shift).isEmpty {
            scroll(byPages: modifiers.contains(.shift) ? -1 : 1)
        } else {
            interpretKeyEvents([event])
        }
    }

    override func moveDown(_ sender: Any?) { scroll(by: Self.line) }
    override func moveUp(_ sender: Any?) { scroll(by: -Self.line) }
    override func scrollLineDown(_ sender: Any?) { scroll(by: Self.line) }
    override func scrollLineUp(_ sender: Any?) { scroll(by: -Self.line) }
    override func pageDown(_ sender: Any?) { scroll(byPages: 1) }
    override func pageUp(_ sender: Any?) { scroll(byPages: -1) }
    override func scrollPageDown(_ sender: Any?) { scroll(byPages: 1) }
    override func scrollPageUp(_ sender: Any?) { scroll(byPages: -1) }
    override func scrollToBeginningOfDocument(_ sender: Any?) {
        scroll(by: -.greatestFiniteMagnitude)
    }
    override func scrollToEndOfDocument(_ sender: Any?) { scroll(by: .greatestFiniteMagnitude) }
    override func moveToBeginningOfDocument(_ sender: Any?) {
        scroll(by: -.greatestFiniteMagnitude)
    }
    override func moveToEndOfDocument(_ sender: Any?) { scroll(by: .greatestFiniteMagnitude) }

    /// Unhandled keys go up the chain rather than beeping here.
    override func doCommand(by selector: Selector) {
        if responds(to: selector) {
            perform(selector, with: nil)
        } else {
            nextResponder?.doCommand(by: selector)
        }
    }

    private func scroll(byPages pages: CGFloat) {
        guard let clip = enclosingScrollView?.contentView else { return }
        // A page keeps a line of what was in view, as a browser does.
        scroll(by: pages * max(clip.bounds.height - Self.line, Self.line), animated: true)
    }

    /// Scrolls by `delta`. Only pages animate: a held arrow key repeats
    /// faster than an animation ends, which would cut each step short.
    private func scroll(by delta: CGFloat, animated: Bool = false) {
        guard let scrollView = enclosingScrollView else { return }
        let clip = scrollView.contentView
        let top = -clip.contentInsets.top
        let bottom = max(top, bounds.height - clip.bounds.height + clip.contentInsets.bottom)
        let y = min(max((goal ?? clip.bounds.minY) + delta, top), bottom)
        let origin = NSPoint(x: clip.bounds.minX, y: y)
        if animated {
            goal = y
            NSAnimationContext.runAnimationGroup { _ in
                clip.animator().setBoundsOrigin(origin)
            } completionHandler: { [weak self] in
                MainActor.assumeIsolated { if self?.goal == y { self?.goal = nil } }
            }
        } else {
            goal = nil
            clip.setBoundsOrigin(origin)
        }
        scrollView.reflectScrolledClipView(clip)
    }
}
