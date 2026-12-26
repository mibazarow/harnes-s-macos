import AppKit
import ApplicationServices
import CoreGraphics
import Foundation

/// F1: password fields are not read, printed, searched, typed into without an explicit
/// confirmation, or shown in screenshots. Everything that needs the list of password
/// managers or the masking rules reads it from here — one place, not five copies.
enum SecureInput {
    /// Processes whose whole window is masked in screenshots.
    static let passwordManagerApps: [String] = [
        "Keychain Access", "SecurityAgent", "1Password", "Bitwarden", "KeePassXC", "Passwords"
    ]

    static let passwordManagerBundleIDs: [String] = [
        "com.apple.keychainaccess", "com.apple.securityagent", "com.1password.1password",
        "com.bitwarden.desktop", "org.keepassxc.keepassxc", "com.apple.passwords",
        "com.apple.passwordmanager"
    ]

    /// Margin around a secure field's frame, in screen points.
    static let maskMargin: CGFloat = 4
    static let maskedValue = "••••"
    static let uncheckedWarning = "защищённые поля не проверены: нет доступа к дереву"
    static let secureTextFieldKey = "AXSecureTextField"

    static func isPasswordManager(appName: String?, bundleID: String? = nil) -> Bool {
        if let appName {
            let lower = appName.lowercased()
            if passwordManagerApps.contains(where: { lower.contains($0.lowercased()) }) {
                return true
            }
        }
        if let bundleID {
            let lower = bundleID.lowercased()
            if passwordManagerBundleIDs.contains(where: { lower == $0 || lower.contains($0) }) {
                return true
            }
        }
        return false
    }

    static func isPasswordManager(pid: pid_t) -> Bool {
        guard pid > 0, !AXBridge.isSelf(pid) else { return false }
        let app = NSRunningApplication(processIdentifier: pid)
        return isPasswordManager(
            appName: app?.localizedName, bundleID: app?.bundleIdentifier
        )
    }

    static func isSecure(element: AXUIElement) -> Bool {
        let role = AXBridge.string(element, kAXRoleAttribute)
        let subrole = AXBridge.string(element, kAXSubroleAttribute)
        if role == "AXSecureTextField" || subrole == "AXSecureTextField" {
            return true
        }
        if let raw = AXBridge.attribute(element, secureTextFieldKey) {
            if let bool = raw as? Bool { return bool }
            if let number = raw as? NSNumber { return number.boolValue }
        }
        return false
    }

    /// Whether the currently focused element belongs to a secure text field. `nil`
    /// means Accessibility is unavailable and the state was not checked.
    static func focusedElementIsSecure(pid: pid_t? = nil) -> Bool? {
        guard InputAccess.isTrusted else { return nil }
        let root: AXUIElement
        if let pid {
            guard !AXBridge.isSelf(pid) else { return false }
            root = AXUIElementCreateApplication(pid)
        } else {
            root = AXUIElementCreateSystemWide()
        }
        guard let raw = AXBridge.attribute(root, kAXFocusedUIElementAttribute),
              CFGetTypeID(raw) == AXUIElementGetTypeID() else {
            return false
        }
        return isSecure(element: raw as! AXUIElement)
    }

    static func isSecure(elementAt path: [Int], pid: pid_t) -> Bool? {
        guard InputAccess.isTrusted, !AXBridge.isSelf(pid) else { return nil }
        let root = AXUIElementCreateApplication(pid)
        guard let element = AXBridge.element(at: path, in: root) else { return nil }
        return isSecure(element: element)
    }

    /// Frames of every secure field in a snapshot.
    static func secureRects(in node: AXNode) -> [CGRect] {
        var result: [CGRect] = []
        collectSecureRects(node, into: &result)
        return result
    }

    private static func collectSecureRects(_ node: AXNode, into result: inout [CGRect]) {
        if node.isSecure, let position = node.position, let size = node.size,
           size.width > 0, size.height > 0 {
            result.append(CGRect(origin: position, size: size))
        }
        for child in node.children {
            collectSecureRects(child, into: &result)
        }
    }

    /// `nil` when Accessibility is not trusted or no tree is available at all.
    static func secureRects(pid: pid_t) -> [CGRect]? {
        guard InputAccess.isTrusted, !AXBridge.isSelf(pid) else { return nil }
        let root = AXUIElementCreateApplication(pid)
        var budget = 6_000
        let node = AXBridge.snapshot(root, depth: 0, budget: &budget)
        // A completely empty root means the accessibility tree was not readable.
        if node.children.isEmpty && node.role.isEmpty && node.title.isEmpty { return nil }
        return secureRects(in: node)
    }

    // MARK: - Image masking

    /// Fills `pixelRects` with opaque dark colour on a copy of `image`. Pixel rects use
    /// the image's own top-left coordinate space.
    static func mask(image: CGImage, pixelRects: [CGRect]) -> CGImage? {
        let width = image.width
        let height = image.height
        guard width > 0, height > 0 else { return image }
        guard let context = CGContext(
            data: nil, width: width, height: height, bitsPerComponent: 8,
            bytesPerRow: 0, space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else { return nil }
        context.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
        context.setFillColor(CGColor(red: 0, green: 0, blue: 0, alpha: 1))
        for rect in pixelRects {
            let clamped = rect.intersection(CGRect(x: 0, y: 0, width: width, height: height))
            guard !clamped.isNull, clamped.width > 0, clamped.height > 0 else { continue }
            // Core Graphics origin is bottom-left while screenshot rects come from the
            // top-left screen space; flip the y axis before filling.
            let cgRect = CGRect(
                x: clamped.minX, y: CGFloat(height) - clamped.maxY,
                width: clamped.width, height: clamped.height
            )
            context.fill(cgRect)
        }
        return context.makeImage()
    }

    /// Screen-point rects to image pixels. The 4 pt margin is applied in points and
    /// then scaled, so Retina captures get the same visual margin.
    static func pixelRects(
        screenRects: [CGRect], origin: CGPoint, scale: CGFloat, imageSize: CGSize,
        margin: CGFloat = SecureInput.maskMargin
    ) -> [CGRect] {
        let bounds = CGRect(origin: .zero, size: imageSize)
        return screenRects.compactMap { rect in
            let expanded = rect.insetBy(dx: -margin, dy: -margin)
            let pixels = CGRect(
                x: (expanded.minX - origin.x) * scale,
                y: (expanded.minY - origin.y) * scale,
                width: expanded.width * scale,
                height: expanded.height * scale
            )
            let clamped = pixels.intersection(bounds)
            return clamped.isNull || clamped.width <= 0 || clamped.height <= 0 ? nil : clamped
        }
    }

    struct CaptureMask: Sendable, Equatable {
        var wholeWindow: Bool
        var screenRects: [CGRect]
        var origin: CGPoint
        var scale: CGFloat
        /// False when Accessibility could not read the window tree.
        var checked: Bool

        var warning: String? {
            checked || wholeWindow ? nil : SecureInput.uncheckedWarning
        }
    }

    private struct WindowInfo {
        let id: Int
        let pid: pid_t
        let owner: String
        let bundleID: String?
        let bounds: CGRect
    }

    private static func windowInfo(_ dictionary: [String: Any]) -> WindowInfo? {
        guard let id = dictionary[kCGWindowNumber as String] as? Int,
              let pid = dictionary[kCGWindowOwnerPID as String] as? pid_t,
              let boundsDict = dictionary[kCGWindowBounds as String] as? [String: CGFloat]
        else { return nil }
        let bounds = CGRect(
            x: boundsDict["X"] ?? 0, y: boundsDict["Y"] ?? 0,
            width: boundsDict["Width"] ?? 0, height: boundsDict["Height"] ?? 0
        )
        guard bounds.width > 0, bounds.height > 0 else { return nil }
        let owner = dictionary[kCGWindowOwnerName as String] as? String ?? "?"
        let app = NSRunningApplication(processIdentifier: pid)
        return WindowInfo(
            id: id, pid: pid, owner: app?.localizedName ?? owner,
            bundleID: app?.bundleIdentifier, bounds: bounds
        )
    }

    static func onScreenWindows() -> [(id: Int, pid: pid_t, owner: String, bundleID: String?, bounds: CGRect)] {
        let raw = CGWindowListCopyWindowInfo(
            [.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID
        ) as? [[String: Any]] ?? []
        let infos: [WindowInfo] = raw.compactMap { dictionary -> WindowInfo? in
            guard (dictionary[kCGWindowLayer as String] as? Int) == 0 else { return nil }
            return windowInfo(dictionary)
        }
        return infos.map {
            (id: $0.id, pid: $0.pid, owner: $0.owner, bundleID: $0.bundleID, bounds: $0.bounds)
        }
    }

    private static func windowInfo(id: Int) -> WindowInfo? {
        let raw = CGWindowListCopyWindowInfo(
            [.optionIncludingWindow], CGWindowID(id)
        ) as? [[String: Any]] ?? []
        return raw.compactMap { dictionary -> WindowInfo? in windowInfo(dictionary) }.first
    }

    /// Builds masking data for one capture. `imageSize` is the captured PNG in pixels;
    /// window/clip sizes are in screen points.
    static func captureMask(
        windowID: Int?, clip: CGRect?, imageSize: CGSize
    ) -> CaptureMask? {
        guard imageSize.width > 0, imageSize.height > 0 else { return nil }

        if let windowID {
            guard let info = windowInfo(id: windowID) else { return nil }
            let scale = info.bounds.width > 0 ? imageSize.width / info.bounds.width : 1
            let whole = isPasswordManager(appName: info.owner, bundleID: info.bundleID)
            if whole {
                return CaptureMask(
                    wholeWindow: true, screenRects: [info.bounds], origin: info.bounds.origin,
                    scale: scale, checked: true
                )
            }
            let rects = secureRects(pid: info.pid)
            return CaptureMask(
                wholeWindow: false, screenRects: rects ?? [], origin: info.bounds.origin,
                scale: scale, checked: rects != nil
            )
        }

        let mainBounds = CGDisplayBounds(CGMainDisplayID())
        let region = clip ?? mainBounds
        guard region.width > 0, region.height > 0 else { return nil }
        let scale = imageSize.width / region.width
        var rects: [CGRect] = []
        var unchecked = !InputAccess.isTrusted
        for window in onScreenWindows() where window.bounds.intersects(region) {
            if AXBridge.isSelf(window.pid) { continue }
            if isPasswordManager(appName: window.owner, bundleID: window.bundleID) {
                rects.append(window.bounds)
                continue
            }
            if let secure = secureRects(pid: window.pid) {
                rects.append(contentsOf: secure)
            } else if InputAccess.isTrusted {
                // A window whose tree could not be read might contain a secure field.
                unchecked = true
            }
        }
        return CaptureMask(
            wholeWindow: false, screenRects: rects, origin: region.origin,
            scale: scale, checked: !unchecked
        )
    }

    /// Masks the PNG at `url` in place. Returns `false` when a masking operation was
    /// required but could not be written; the caller must then delete the original.
    @discardableResult
    static func apply(_ mask: CaptureMask, to url: URL) -> Bool {
        if mask.wholeWindow {
            guard let image = loadCGImage(url),
                  let masked = self.mask(image: image, pixelRects: [
                      CGRect(x: 0, y: 0, width: image.width, height: image.height)
                  ]) else { return false }
            return write(masked, to: url)
        }
        guard let image = loadCGImage(url) else { return false }
        let rects = pixelRects(
            screenRects: mask.screenRects, origin: mask.origin, scale: mask.scale,
            imageSize: CGSize(width: image.width, height: image.height)
        )
        guard !rects.isEmpty else { return true }
        guard let masked = self.mask(image: image, pixelRects: rects) else { return false }
        return write(masked, to: url)
    }

    private static func loadCGImage(_ url: URL) -> CGImage? {
        guard let image = NSImage(contentsOf: url) else { return nil }
        return image.cgImage(forProposedRect: nil, context: nil, hints: nil)
    }

    private static func write(_ image: CGImage, to url: URL) -> Bool {
        let representation = NSBitmapImageRep(cgImage: image)
        guard let data = representation.representation(using: .png, properties: [:]) else {
            return false
        }
        return (try? data.write(to: url, options: [.atomic])) != nil
    }

    /// Reads one pixel from an image produced by `mask`; used by tests and diagnostics.
    static func pixelRGBA(_ image: CGImage, x: Int, y: Int) -> (r: UInt8, g: UInt8, b: UInt8, a: UInt8)? {
        guard x >= 0, y >= 0, x < image.width, y < image.height,
              let cropped = image.cropping(to: CGRect(x: x, y: y, width: 1, height: 1))
        else { return nil }
        var bytes = [UInt8](repeating: 0, count: 4)
        guard let context = CGContext(
            data: &bytes, width: 1, height: 1, bitsPerComponent: 8, bytesPerRow: 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else { return nil }
        context.draw(cropped, in: CGRect(x: 0, y: 0, width: 1, height: 1))
        return (bytes[0], bytes[1], bytes[2], bytes[3])
    }
}

/// F1: `keyboard type` and `ui set_value` in a secure field need an explicit
/// `confirm: true`. The actual logging rule (length only, never the text) lives in
/// `ActionJournal` and `UIActionJournal`, so it holds even with `confirm: true`.
struct SecureInputGuardInterceptor: ToolInterceptor, @unchecked Sendable {
    let name = "secure_input"
    /// Injected in tests. The default checks the live Accessibility focus.
    let isSecureFocused: @Sendable (pid_t?) -> Bool
    let isSecurePath: @Sendable ([Int], pid_t) -> Bool

    init(
        isSecureFocused: @escaping @Sendable (pid_t?) -> Bool = {
            SecureInput.focusedElementIsSecure(pid: $0) ?? false
        },
        isSecurePath: @escaping @Sendable ([Int], pid_t) -> Bool = { path, pid in
            SecureInput.isSecure(elementAt: path, pid: pid) ?? false
        }
    ) {
        self.isSecureFocused = isSecureFocused
        self.isSecurePath = isSecurePath
    }

    func beforeCall(_ call: ToolCall, context: ToolCallContext) async throws -> GuardVerdict {
        guard call.name == "keyboard" || call.name == "ui" else { return .pass }
        let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
        let action = (args["action"] as? String)?.lowercased() ?? ""
        let target: String?
        let pid: pid_t?
        switch (call.name, action) {
        case ("keyboard", "type"):
            target = "text"
            pid = nil
        case ("ui", "set_value"):
            target = "value"
            pid = ToolRegistry.applicationPID(args)
        default:
            return .pass
        }
        guard args[target ?? ""] != nil else { return .pass }

        let focusedSecure = isSecureFocused(pid)
        var pathSecure = false
        if call.name == "ui", let path = ToolRegistry.path(args), let pid {
            pathSecure = isSecurePath(path, pid)
        }
        guard focusedSecure || pathSecure else { return .pass }
        if ToolRegistry.bool(args, "confirm") ?? false { return .pass }
        return .deny(
            reason: "это парольное поле, без подтверждения ввод и установка значения запрещены",
            guidance: "это парольное поле, повтори с confirm: true"
        )
    }
}
