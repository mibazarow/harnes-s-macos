import CoreGraphics
import XCTest
@testable import Harness

/// F2: a person touching the keyboard/mouse beyond the jitter threshold makes the agent
/// yield, releases held modifiers and raises the abort signal.
final class HumanTakeoverTests: XCTestCase {
    private let t0 = Date(timeIntervalSince1970: 1_800_000_000)

    private func event(_ offset: Double, kind: String, x: Double? = nil, y: Double? = nil,
                       source: String = "human") -> ObservedEvent {
        ObservedEvent(
            at: t0.addingTimeInterval(offset), app: "Finder", kind: kind, detail: "",
            x: x, y: y, source: source
        )
    }

    func testSmallMoveDoesNotYieldButTwelvePointBoundaryDoes() {
        let small = [
            event(0, kind: "move", x: 0, y: 0),
            event(0.1, kind: "move", x: 11.9, y: 0)
        ]
        XCTAssertFalse(HumanTakeover.shouldYield(events: small, since: t0))

        let exactly = [
            event(0, kind: "move", x: 0, y: 0),
            event(0.1, kind: "move", x: 12, y: 0)
        ]
        XCTAssertFalse(HumanTakeover.shouldYield(events: exactly, since: t0), "12 pt — ещё не больше 12")

        let over = [
            event(0, kind: "move", x: 0, y: 0),
            event(0.1, kind: "move", x: 7, y: 0),
            event(0.2, kind: "move", x: 12.1, y: 0)
        ]
        XCTAssertTrue(HumanTakeover.shouldYield(events: over, since: t0))
    }

    func testKeyPressAndAgentEventsAreClassified() {
        XCTAssertTrue(HumanTakeover.shouldYield(
            events: [event(0.2, kind: "key")], since: t0
        ))
        XCTAssertTrue(HumanTakeover.shouldYield(
            events: [event(0.2, kind: "left_click", x: 1, y: 1)], since: t0
        ))
        XCTAssertFalse(HumanTakeover.shouldYield(
            events: [event(0.2, kind: "key", source: "agent")], since: t0
        ))
        XCTAssertFalse(HumanTakeover.shouldYield(
            events: [event(-1, kind: "key")], since: t0
        ))
    }

    func testReleasePlanHasModifierKeyUpsAndAllMouseButtons() {
        let point = CGPoint(x: 42, y: 24)
        let plan = HumanTakeover.releasePlan(at: point)
        let modifierUps = plan.filter { $0.type == .flagsChanged && $0.key != nil }
        XCTAssertEqual(modifierUps.count, HumanTakeover.modifierKeyCodes.count)
        XCTAssertTrue(plan.contains { $0.type == .leftMouseUp && $0.point == point })
        XCTAssertTrue(plan.contains { $0.type == .rightMouseUp && $0.point == point })
        XCTAssertTrue(plan.contains { $0.type == .otherMouseUp && $0.point == point })
    }

    func testReleaseLeavesNoModifierFlagsHeld() {
        HumanTakeover.releaseHeldInput(at: CGPoint(x: 10, y: 10))
        let flags = CGEventSource.flagsState(.combinedSessionState)
        let modifiers: CGEventFlags = [
            .maskCommand, .maskShift, .maskAlternate, .maskControl, .maskHelp, .maskSecondaryFn
        ]
        XCTAssertTrue(flags.intersection(modifiers).isEmpty, "зажатые модификаторы должны быть отпущены")
    }

    private final class State: @unchecked Sendable {
        private let lock = NSLock()
        private var events: [ObservedEvent] = []
        private var now = Date(timeIntervalSince1970: 1_800_000_000)
        private var released: CGPoint?
        private var releaseCalled = false

        func append(_ event: ObservedEvent) {
            lock.lock(); events.append(event); lock.unlock()
        }
        func all() -> [ObservedEvent] {
            lock.lock(); defer { lock.unlock() }
            return events
        }
        func advance(_ seconds: Double) {
            lock.lock(); now = now.addingTimeInterval(seconds); lock.unlock()
        }
        func current() -> Date {
            lock.lock(); defer { lock.unlock() }
            return now
        }
        func noteRelease(_ point: CGPoint?) {
            lock.lock(); released = point; releaseCalled = true; lock.unlock()
        }
        func releasePoint() -> CGPoint? {
            lock.lock(); defer { lock.unlock() }
            return released
        }
        func wasReleased() -> Bool {
            lock.lock(); defer { lock.unlock() }
            return releaseCalled
        }
    }

    func testInterceptorDeniesAfterHumanInputAndSetsAbort() async throws {
        let state = State()
        let session = HumanTakeoverSession()
        let abort = AgentAbortSignal()
        let gate = HumanTakeoverGuardInterceptor(
            session: session,
            events: { state.all() },
            now: { state.current() },
            release: { state.noteRelease($0) }
        )
        let context = ToolCallContext(
            workspace: URL(fileURLWithPath: "/tmp"), readOnly: false, cancel: abort
        )
        let click = ToolCall(
            id: "1", name: "mouse", arguments: #"{"action":"click","x":10,"y":10}"#
        )
        let first = try await gate.beforeCall(click, context: context)
        XCTAssertEqual(first, .pass)

        state.advance(0.5)
        state.append(ObservedEvent(
            at: state.current(), app: "Finder", kind: "key", detail: "code=0",
            x: nil, y: nil
        ))
        state.advance(0.5)
        let verdict = try await gate.beforeCall(
            ToolCall(id: "2", name: "keyboard", arguments: #"{"action":"type","text":"x"}"#),
            context: context
        )
        guard case .deny(let reason, let guidance) = verdict else {
            return XCTFail("после ввода человека вызов должен быть отклонён")
        }
        XCTAssertTrue(reason.contains("человек взял управление"), reason)
        XCTAssertTrue("\(reason) \(guidance ?? "")".contains("прервано человеком: да"))
        XCTAssertNotNil(abort.current)
        XCTAssertTrue(session.aborted)
        XCTAssertTrue(state.wasReleased())
    }

    func testSuccessfulResultCarriesHumanInterruptedNo() async {
        let session = HumanTakeoverSession()
        let gate = HumanTakeoverGuardInterceptor(session: session, events: { [] })
        let result = await gate.afterResult(
            ToolCall(id: "1", name: "mouse", arguments: #"{"action":"move","x":1,"y":1}"#),
            result: .ok("Курсор в 1,1."),
            context: ToolCallContext(workspace: URL(fileURLWithPath: "/tmp"), readOnly: false)
        )
        XCTAssertTrue(result.output.contains("прервано человеком: нет"), result.output)
    }

    func testOldMacroWithoutSourceDecodesAsHuman() throws {
        let old = #"{"at":0,"app":"Finder","kind":"key","detail":"code=0"}"#
        let decoded = try JSONDecoder().decode(ObservedEvent.self, from: Data(old.utf8))
        XCTAssertEqual(decoded.source, "human")
    }
}
