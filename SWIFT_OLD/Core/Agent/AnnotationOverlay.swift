import AppKit
import CoreGraphics
import Foundation

/// F5: pure geometry for the screen annotation overlay. The window itself is UI and is
/// checked manually; rect clamping and the protected-area rule are unit tested.
enum AnnotationGeometry {
    static func rect(x: CGFloat, y: CGFloat, w: CGFloat, h: CGFloat) -> CGRect? {
        guard w > 0, h > 0 else { return nil }
        return CGRect(x: x, y: y, width: w, height: h)
    }

    static func clamp(_ rect: CGRect, to display: CGRect) -> CGRect? {
        let clipped = rect.intersection(display)
        guard !clipped.isNull, clipped.width >= 1, clipped.height >= 1 else { return nil }
        return clipped.integral
    }

    /// Never draw over a secure field or a password manager window.
    static func isForbidden(rect: CGRect, secureRects: [CGRect], passwordManagerRects: [CGRect]) -> Bool {
        if secureRects.contains(where: { $0.intersects(rect) }) { return true }
        return passwordManagerRects.contains { $0.intersects(rect) }
    }
}

private final class AnnotationLayerView: NSView {
    var highlight: CGRect = .zero
    var label: String = ""

    override var isFlipped: Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        super.draw(dirtyRect)
        guard let context = NSGraphicsContext.current?.cgContext else { return }
        let path = CGPath(roundedRect: highlight, cornerWidth: 8, cornerHeight: 8, transform: nil)
        context.addPath(path)
        context.setFillColor(NSColor.systemOrange.withAlphaComponent(0.14).cgColor)
        context.fillPath()
        context.addPath(path)
        context.setStrokeColor(NSColor.systemOrange.cgColor)
        context.setLineWidth(3)
        context.strokePath()
        if !label.isEmpty {
            let attributes: [NSAttributedString.Key: Any] = [
                .font: NSFont.systemFont(ofSize: 13, weight: .semibold),
                .foregroundColor: NSColor.white
            ]
            let size = (label as NSString).size(withAttributes: attributes)
            let origin = CGPoint(
                x: min(max(highlight.minX, 8), max(8, bounds.width - size.width - 16)),
                y: max(8, highlight.minY - size.height - 10)
            )
            let box = CGRect(x: origin.x - 6, y: origin.y - 3,
                             width: size.width + 12, height: size.height + 6)
            context.setFillColor(NSColor.black.withAlphaComponent(0.72).cgColor)
            context.fill(box)
            (label as NSString).draw(at: origin, withAttributes: attributes)
        }
    }
}

/// F5: click-through overlay showing "here". Auto-dismisses after `Tuning.annotationSeconds`
/// or Esc, and is hidden before the next tool or screenshot.
@MainActor
final class AnnotationOverlay {
    static let shared = AnnotationOverlay()

    /// Readable from non-main code (`WindowCapture`, screenshot filters) without hopping.
    nonisolated(unsafe) private static var activeWindowNumber = 0

    nonisolated static func isOverlayWindowID(_ id: Int) -> Bool {
        id != 0 && id == activeWindowNumber
    }

    private var window: NSWindow?
    private var timer: Task<Void, Never>?
    private var localMonitor: Any?
    private var globalMonitor: Any?
    private var dismissHandler: (@Sendable (Date) -> Void)?
    private var isShowing = false

    var showing: Bool { isShowing }

    func show(
        rect: CGRect, label: String, duration: TimeInterval = Tuning.annotationSeconds,
        onDismiss: (@Sendable (Date) -> Void)? = nil
    ) {
        hide(reason: "replaced")
        guard let screen = Self.screen(containing: rect) else { return }
        let local = Self.localRect(rect, on: screen)
        let frame = screen.frame
        let window = NSWindow(
            contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isOpaque = false
        window.backgroundColor = .clear
        window.level = .floating
        window.ignoresMouseEvents = true
        window.hasShadow = false
        window.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        let view = AnnotationLayerView(frame: CGRect(origin: .zero, size: frame.size))
        view.highlight = local
        view.label = label
        window.contentView = view
        window.orderFrontRegardless()
        self.window = window
        Self.activeWindowNumber = window.windowNumber
        dismissHandler = onDismiss
        isShowing = true

        let dismiss: @MainActor @Sendable () -> Void = { [weak self] in
            self?.hide(reason: "timer")
        }
        timer = Task { @MainActor in
            try? await Task.sleep(for: .seconds(duration))
            dismiss()
        }
        localMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            if event.keyCode == 53 { self?.hide(reason: "escape") }
            return event
        }
        globalMonitor = NSEvent.addGlobalMonitorForEvents(matching: .keyDown) { [weak self] event in
            if event.keyCode == 53 {
                Task { @MainActor in self?.hide(reason: "escape") }
            }
        }
    }

    func hide(reason: String = "tool") {
        timer?.cancel()
        timer = nil
        if let localMonitor { NSEvent.removeMonitor(localMonitor) }
        if let globalMonitor { NSEvent.removeMonitor(globalMonitor) }
        localMonitor = nil
        globalMonitor = nil
        window?.orderOut(nil)
        window = nil
        Self.activeWindowNumber = 0
        let wasShowing = isShowing
        isShowing = false
        if wasShowing, let handler = dismissHandler {
            handler(Date())
        }
        dismissHandler = nil
    }

    /// The state flag is kept separately so callers can ask without touching AppKit.
    nonisolated static var isActiveOverlay: Bool { activeWindowNumber != 0 }

    /// AppKit screen coordinates are bottom-left; screen rects from tools are Core
    /// Graphics top-left. Convert the rect relative to the chosen screen.
    private static func screen(containing rect: CGRect) -> NSScreen? {
        let primaryHeight = NSScreen.screens.first?.frame.maxY ?? 0
        return NSScreen.screens.first { screen in
            let frame = screen.frame
            let cg = CGRect(
                x: frame.minX, y: primaryHeight - frame.maxY,
                width: frame.width, height: frame.height
            )
            return cg.intersects(rect)
        }
    }

    private static func localRect(_ rect: CGRect, on screen: NSScreen) -> CGRect {
        let primaryHeight = NSScreen.screens.first?.frame.maxY ?? 0
        let frame = screen.frame
        let cgOrigin = CGPoint(x: frame.minX, y: primaryHeight - frame.maxY)
        return CGRect(
            x: rect.minX - cgOrigin.x, y: rect.minY - cgOrigin.y,
            width: rect.width, height: rect.height
        )
    }
}
