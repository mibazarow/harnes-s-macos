import AppKit
import CoreGraphics
import Foundation

/// F3: show a small area enlarged before guessing a click. Geometry and scaling are pure
/// so proportions and the 1024 px side limit are tested on a fixture image.
enum ZoomGeometry {
    static let defaultRadius: CGFloat = 120
    static let maxSide: CGFloat = 1024
    static let preferredScale: CGFloat = 4

    /// `x, y, w, h`, or `x, y` plus `radius` (default 120 pt) centred on the point.
    static func region(x: CGFloat, y: CGFloat, width: CGFloat?, height: CGFloat?,
                       radius: CGFloat?) -> CGRect? {
        if let width, let height {
            guard width > 0, height > 0 else { return nil }
            return CGRect(x: x, y: y, width: width, height: height)
        }
        let r = max(1, radius ?? defaultRadius)
        return CGRect(x: x - r, y: y - r, width: r * 2, height: r * 2)
    }

    /// Clips to the display, keeping the original origin when it fits. `nil` when the
    /// rect does not intersect the display at all.
    static func clamp(_ rect: CGRect, to bounds: CGRect) -> CGRect? {
        let clipped = rect.intersection(bounds)
        guard !clipped.isNull, clipped.width >= 1, clipped.height >= 1 else { return nil }
        return clipped.integral
    }

    static func factor(for source: CGSize, maxSide: CGFloat = ZoomGeometry.maxSide,
                       preferred: CGFloat = ZoomGeometry.preferredScale) -> CGFloat {
        let longest = max(source.width, source.height)
        guard longest > 0 else { return 1 }
        return min(preferred, maxSide / longest)
    }

    static func targetSize(for source: CGSize, factor: CGFloat) -> CGSize {
        CGSize(
            width: max(1, (source.width * factor).rounded()),
            height: max(1, (source.height * factor).rounded())
        )
    }

    /// Upscales the whole image, never crops it. Aspect ratio is preserved in pixels.
    static func upscale(_ image: CGImage, maxSide: CGFloat = ZoomGeometry.maxSide,
                        preferred: CGFloat = ZoomGeometry.preferredScale) -> (image: CGImage, factor: CGFloat)? {
        let source = CGSize(width: image.width, height: image.height)
        let scale = factor(for: source, maxSide: maxSide, preferred: preferred)
        let target = targetSize(for: source, factor: scale)
        guard let context = CGContext(
            data: nil, width: Int(target.width), height: Int(target.height),
            bitsPerComponent: 8, bytesPerRow: 0, space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else { return nil }
        context.interpolationQuality = .high
        context.draw(image, in: CGRect(origin: .zero, size: target))
        guard let output = context.makeImage() else { return nil }
        return (output, scale)
    }

    static func writePNG(_ image: CGImage, to url: URL) -> Bool {
        let representation = NSBitmapImageRep(cgImage: image)
        guard let data = representation.representation(using: .png, properties: [:]) else {
            return false
        }
        return (try? data.write(to: url, options: [.atomic])) != nil
    }

    static func loadCGImage(_ url: URL) -> CGImage? {
        guard let image = NSImage(contentsOf: url) else { return nil }
        return image.cgImage(forProposedRect: nil, context: nil, hints: nil)
    }
}
