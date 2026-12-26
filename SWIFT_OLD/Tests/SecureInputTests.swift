import CoreGraphics
import XCTest
@testable import Harness

/// F1: secure fields are masked in the tree, in search and in screenshots; typing into
/// them needs an explicit confirmation.
final class SecureInputTests: XCTestCase {
    private func solidImage(width: Int, height: Int) -> CGImage {
        var bytes = [UInt8](repeating: 255, count: width * height * 4)
        for index in stride(from: 0, to: bytes.count, by: 4) {
            bytes[index] = 255
            bytes[index + 1] = 255
            bytes[index + 2] = 255
            bytes[index + 3] = 255
        }
        let provider = CGDataProvider(data: Data(bytes) as CFData)!
        return CGImage(
            width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32,
            bytesPerRow: width * 4, space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
            provider: provider, decode: nil, shouldInterpolate: false,
            intent: .defaultIntent
        )!
    }

    private var secureNode: AXNode {
        AXNode(
            role: "AXTextField", title: "Пароль", value: "hunter2-secret",
            identifier: "password", position: CGPoint(x: 20, y: 30),
            size: CGSize(width: 200, height: 24), enabled: true, path: [0],
            children: [], isSecure: true
        )
    }

    private var tree: AXNode {
        AXNode(
            role: "AXWindow", title: "Вход", value: "", identifier: "",
            position: .zero, size: CGSize(width: 400, height: 300), enabled: true,
            path: [], children: [
                secureNode,
                AXNode(
                    role: "AXButton", title: "Войти", value: "", identifier: "login",
                    position: CGPoint(x: 20, y: 80), size: CGSize(width: 80, height: 30),
                    enabled: true, path: [1], children: []
                )
            ]
        )
    }

    func testLinesMaskSecureValueAndSearchDoesNotIndexIt() {
        var budget = 100
        let lines = tree.lines(depth: 0, maxNodes: 100, budget: &budget)
        let joined = lines.joined(separator: "\n")
        XCTAssertFalse(joined.contains("hunter2-secret"), joined)
        XCTAssertTrue(joined.contains("value=••••"), joined)

        var searchBudget = 100
        XCTAssertTrue(
            tree.search("hunter2", regex: false, limit: 10, budget: &searchBudget).isEmpty,
            "значение защищённого поля не должно находиться поиском"
        )
        XCTAssertEqual(
            tree.search("Пароль", regex: false, limit: 10, budget: &searchBudget).first?.path,
            [0]
        )
    }

    func testSecureRectsComeFromFixture() {
        let rects = SecureInput.secureRects(in: tree)
        XCTAssertEqual(rects, [CGRect(x: 20, y: 30, width: 200, height: 24)])
    }

    func testMaskFillsCenterAndLeavesOutsideUntouched() throws {
        let source = solidImage(width: 100, height: 100)
        let masked = try XCTUnwrap(
            SecureInput.mask(image: source, pixelRects: [CGRect(x: 20, y: 20, width: 20, height: 20)])
        )
        let inside = try XCTUnwrap(SecureInput.pixelRGBA(masked, x: 30, y: 30))
        let outside = try XCTUnwrap(SecureInput.pixelRGBA(masked, x: 5, y: 5))
        XCTAssertEqual(inside.r, 0)
        XCTAssertEqual(inside.g, 0)
        XCTAssertEqual(inside.b, 0)
        XCTAssertEqual(inside.a, 255)
        XCTAssertEqual(outside.r, 255)
        XCTAssertEqual(outside.g, 255)
        XCTAssertEqual(outside.b, 255)
        XCTAssertEqual(outside.a, 255)
        XCTAssertEqual(masked.width, 100)
        XCTAssertEqual(masked.height, 100)
    }

    func testRectConversionAddsFourPointMarginAndScales() {
        let rects = SecureInput.pixelRects(
            screenRects: [CGRect(x: 100, y: 100, width: 20, height: 10)],
            origin: .zero, scale: 2, imageSize: CGSize(width: 1_000, height: 1_000)
        )
        XCTAssertEqual(rects.count, 1)
        XCTAssertEqual(rects[0].minX, 192, accuracy: 0.01)
        XCTAssertEqual(rects[0].minY, 192, accuracy: 0.01)
        XCTAssertEqual(rects[0].width, 56, accuracy: 0.01)
        XCTAssertEqual(rects[0].height, 36, accuracy: 0.01)
    }

    func testRectConversionClampsToImageBounds() {
        let rects = SecureInput.pixelRects(
            screenRects: [CGRect(x: -10, y: -10, width: 20, height: 20)],
            origin: .zero, scale: 1, imageSize: CGSize(width: 50, height: 50)
        )
        XCTAssertEqual(rects.count, 1)
        XCTAssertEqual(rects[0], CGRect(x: 0, y: 0, width: 14, height: 14))
    }

    func testPasswordManagerListIsOneConstant() {
        XCTAssertTrue(SecureInput.isPasswordManager(appName: "Keychain Access"))
        XCTAssertTrue(SecureInput.isPasswordManager(appName: "1Password"))
        XCTAssertTrue(SecureInput.isPasswordManager(appName: "Bitwarden"))
        XCTAssertTrue(SecureInput.isPasswordManager(appName: "KeePassXC"))
        XCTAssertTrue(SecureInput.isPasswordManager(appName: "Passwords"))
        XCTAssertTrue(SecureInput.isPasswordManager(appName: "SecurityAgent"))
        XCTAssertFalse(SecureInput.isPasswordManager(appName: "TextEdit"))
        XCTAssertTrue(SecureInput.passwordManagerApps.contains("KeePassXC"))
    }

    func testInterceptorRefusesSecureTypeWithoutConfirmAndAllowsItWithConfirm() async throws {
        let gate = SecureInputGuardInterceptor(
            isSecureFocused: { _ in true }, isSecurePath: { _, _ in false }
        )
        let context = ToolCallContext(
            workspace: URL(fileURLWithPath: "/tmp"), readOnly: false
        )
        let plain = ToolCall(
            id: "1", name: "keyboard", arguments: #"{"action":"type","text":"hunter2"}"#
        )
        let verdict = try await gate.beforeCall(plain, context: context)
        guard case .deny(let reason, let guidance) = verdict else {
            return XCTFail("ввод в парольное поле без confirm должен быть отклонён")
        }
        XCTAssertTrue(reason.contains("парольное поле"), reason)
        XCTAssertTrue((guidance ?? "").contains("confirm: true"), guidance ?? "")

        let confirmed = ToolCall(
            id: "2", name: "keyboard",
            arguments: #"{"action":"type","text":"hunter2","confirm":true}"#
        )
        let allowed = try await gate.beforeCall(confirmed, context: context)
        XCTAssertEqual(allowed, .pass)
    }

    func testInterceptorCoversSetValueAndLeavesOrdinaryCallsAlone() async throws {
        let gate = SecureInputGuardInterceptor(
            isSecureFocused: { _ in false }, isSecurePath: { _, _ in true }
        )
        let context = ToolCallContext(
            workspace: URL(fileURLWithPath: "/tmp"), readOnly: false
        )
        let setValue = ToolCall(
            id: "1", name: "ui",
            arguments: #"{"action":"set_value","path":[0],"value":"hunter2"}"#
        )
        guard case .deny = try await gate.beforeCall(setValue, context: context) else {
            return XCTFail("set_value в защищённое поле должен требовать confirm")
        }
        let confirmed = ToolCall(
            id: "2", name: "ui",
            arguments: #"{"action":"set_value","path":[0],"value":"hunter2","confirm":true}"#
        )
        let confirmedAllowed = try await gate.beforeCall(confirmed, context: context)
        XCTAssertEqual(confirmedAllowed, .pass)

        let ordinary = ToolCall(
            id: "3", name: "keyboard", arguments: #"{"action":"key","key":"return"}"#
        )
        let ordinaryVerdict = try await gate.beforeCall(ordinary, context: context)
        XCTAssertEqual(ordinaryVerdict, .pass)
    }
}
