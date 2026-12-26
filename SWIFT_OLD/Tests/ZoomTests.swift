import CoreGraphics
import XCTest
@testable import Harness

/// F3: zoom geometry and proportions; the tool description tells the model to zoom
/// before clicking a tiny target.
final class ZoomTests: XCTestCase {
    private func fixture(width: Int, height: Int) -> CGImage {
        let bytes = [UInt8](repeating: 180, count: width * height * 4)
        let provider = CGDataProvider(data: Data(bytes) as CFData)!
        return CGImage(
            width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32,
            bytesPerRow: width * 4, space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
            provider: provider, decode: nil, shouldInterpolate: false,
            intent: .defaultIntent
        )!
    }

    func testUpscalePreservesProportionsAndDoesNotCrop() throws {
        let source = fixture(width: 200, height: 100)
        let zoomed = try XCTUnwrap(ZoomGeometry.upscale(source))
        XCTAssertEqual(zoomed.factor, 4, accuracy: 0.0001)
        XCTAssertEqual(zoomed.image.width, 800)
        XCTAssertEqual(zoomed.image.height, 400)
        XCTAssertEqual(
            CGFloat(zoomed.image.width) / CGFloat(zoomed.image.height),
            CGFloat(source.width) / CGFloat(source.height),
            accuracy: 0.001
        )
    }

    func testSideLimitCapsOutputAt1024AndKeepsAspect() throws {
        let source = fixture(width: 600, height: 300)
        let zoomed = try XCTUnwrap(ZoomGeometry.upscale(source))
        XCTAssertLessThanOrEqual(max(zoomed.image.width, zoomed.image.height), 1024)
        XCTAssertEqual(zoomed.image.width, 1024)
        XCTAssertEqual(
            CGFloat(zoomed.image.width) / CGFloat(zoomed.image.height), 2,
            accuracy: 0.01
        )
    }

    func testRegionFromPointAndRadiusDefaultsTo120() throws {
        let rect = try XCTUnwrap(ZoomGeometry.region(
            x: 500, y: 400, width: nil, height: nil, radius: nil
        ))
        XCTAssertEqual(rect, CGRect(x: 380, y: 280, width: 240, height: 240))

        let explicit = try XCTUnwrap(ZoomGeometry.region(
            x: 10, y: 20, width: 30, height: 40, radius: nil
        ))
        XCTAssertEqual(explicit, CGRect(x: 10, y: 20, width: 30, height: 40))
        XCTAssertNil(ZoomGeometry.region(x: 1, y: 1, width: 0, height: 10, radius: nil))
    }

    func testClampToDisplayBounds() {
        let display = CGRect(x: 0, y: 0, width: 100, height: 100)
        XCTAssertEqual(
            ZoomGeometry.clamp(CGRect(x: -20, y: -20, width: 40, height: 40), to: display),
            CGRect(x: 0, y: 0, width: 20, height: 20)
        )
        XCTAssertNil(ZoomGeometry.clamp(CGRect(x: 200, y: 200, width: 10, height: 10), to: display))
    }

    func testToolDescriptionsTellTheModelToZoomFirst() throws {
        let ui = try XCTUnwrap(ToolRegistry.definitions.first { $0.name == "ui" })
        let mouse = try XCTUnwrap(ToolRegistry.definitions.first { $0.name == "mouse" })
        for definition in [ui, mouse] {
            XCTAssertTrue(definition.description.contains("ui zoom"), definition.description)
            XCTAssertTrue(definition.description.contains("20 pt"), definition.description)
        }
    }
}
