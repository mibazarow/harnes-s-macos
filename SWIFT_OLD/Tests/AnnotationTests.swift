import CoreGraphics
import XCTest
@testable import Harness

/// F5: pure overlay geometry. The click-through window itself is checked manually.
final class AnnotationTests: XCTestCase {
    func testRectFromPointAndSize() {
        XCTAssertEqual(
            AnnotationGeometry.rect(x: 10, y: 20, w: 100, h: 50),
            CGRect(x: 10, y: 20, width: 100, height: 50)
        )
        XCTAssertNil(AnnotationGeometry.rect(x: 10, y: 20, w: 0, h: 50))
        XCTAssertNil(AnnotationGeometry.rect(x: 10, y: 20, w: 100, h: -1))
    }

    func testClampCutsToDisplayBounds() {
        let display = CGRect(x: 0, y: 0, width: 200, height: 100)
        XCTAssertEqual(
            AnnotationGeometry.clamp(CGRect(x: -20, y: 80, width: 100, height: 50), to: display),
            CGRect(x: 0, y: 80, width: 80, height: 20)
        )
        XCTAssertNil(
            AnnotationGeometry.clamp(CGRect(x: 500, y: 500, width: 10, height: 10), to: display)
        )
    }

    func testForbiddenOverSecureOrPasswordManagerRects() {
        let rect = CGRect(x: 50, y: 50, width: 40, height: 40)
        XCTAssertTrue(AnnotationGeometry.isForbidden(
            rect: rect,
            secureRects: [CGRect(x: 60, y: 60, width: 20, height: 20)],
            passwordManagerRects: []
        ))
        XCTAssertTrue(AnnotationGeometry.isForbidden(
            rect: rect,
            secureRects: [],
            passwordManagerRects: [CGRect(x: 0, y: 0, width: 100, height: 100)]
        ))
        XCTAssertFalse(AnnotationGeometry.isForbidden(
            rect: rect,
            secureRects: [CGRect(x: 200, y: 200, width: 20, height: 20)],
            passwordManagerRects: [CGRect(x: 300, y: 300, width: 100, height: 100)]
        ))
    }

    func testInvalidHighlightArgumentsAreRefusedWithoutAWindow() async {
        let tools = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil
        )
        let result = await tools.highlightTool(["x": 10, "y": 10, "w": 0, "h": 20])
        XCTAssertTrue(result.isError, result.output)
    }
}
