import AppKit
import CoreGraphics
import Foundation

/// F2: the person touched the mouse or keyboard — the agent yields, releases whatever
/// might be held and stops the turn. Pure decision + release plan so it is testable
/// without a live event tap.
enum HumanTakeover {
    /// Events that are not input actions (tree/find/screenshot/zoom/highlight).
    static func isInputCall(_ call: ToolCall) -> Bool {
        let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
        let action = (args["action"] as? String)?.lowercased() ?? ""
        switch call.name {
        case "mouse":
            return true
        case "keyboard":
            return ["type", "key", "combo"].contains(action)
        case "ui":
            return ["click", "type", "press", "set_value", "focus", "menu_click"].contains(action)
        default:
            return false
        }
    }

    static let activityKinds: Set<String> = [
        "key", "left_click", "right_click", "scroll", "other_click"
    ]

    /// True when the person pressed a key/button, or moved the pointer more than
    /// `threshold` points in total since `since`. One small jittery move is ignored.
    static func shouldYield(
        events: [ObservedEvent], since: Date,
        threshold: CGFloat = Tuning.humanTakeoverMoveDistance
    ) -> Bool {
        let ordered = events
            .filter { $0.at >= since && $0.source != "agent" }
            .sorted { $0.at < $1.at }
        var previousPoint: CGPoint?
        var moved: CGFloat = 0
        for event in ordered {
            if activityKinds.contains(event.kind) { return true }
            guard event.kind == "move", let x = event.x, let y = event.y else { continue }
            let point = CGPoint(x: x, y: y)
            if let previousPoint {
                moved += hypot(point.x - previousPoint.x, point.y - previousPoint.y)
            }
            previousPoint = point
            if moved > threshold { return true }
        }
        return false
    }

    static func lastHumanPoint(events: [ObservedEvent], since: Date) -> CGPoint? {
        events
            .filter { $0.at >= since && $0.source != "agent" }
            .sorted { $0.at < $1.at }
            .last { $0.x != nil && $0.y != nil }
            .flatMap { event in
                guard let x = event.x, let y = event.y else { return nil }
                return CGPoint(x: x, y: y)
            }
    }

    struct ReleaseStep: Equatable, Sendable {
        let type: CGEventType
        let key: CGKeyCode?
        let point: CGPoint?
        let button: CGMouseButton?
    }

    /// All modifier keycodes: cmd, shift, caps, opt, ctrl and their right-hand twins.
    static let modifierKeyCodes: [CGKeyCode] = [54, 55, 56, 57, 58, 59, 60, 61, 62]

    static func releasePlan(at point: CGPoint) -> [ReleaseStep] {
        var steps = modifierKeyCodes.map {
            ReleaseStep(type: .flagsChanged, key: $0, point: nil, button: nil)
        }
        steps.append(ReleaseStep(type: .leftMouseUp, key: nil, point: point, button: .left))
        steps.append(ReleaseStep(type: .rightMouseUp, key: nil, point: point, button: .right))
        steps.append(ReleaseStep(type: .otherMouseUp, key: nil, point: point, button: .center))
        return steps
    }

    /// Posts key-up for every modifier as `flagsChanged` (otherwise Cmd stays stuck after
    /// an interrupted shortcut) and mouse-up for all buttons at the last known point.
    static func releaseHeldInput(
        at point: CGPoint? = nil,
        post: ((ReleaseStep) -> Void)? = nil
    ) {
        let location = point ?? CGEvent(source: nil)?.location ?? .zero
        let steps = releasePlan(at: location)
        let send = post ?? { step in
            guard let source = CGEventSource(stateID: .hidSystemState) else { return }
            if let key = step.key {
                guard let event = CGEvent(
                    keyboardEventSource: source, virtualKey: key, keyDown: false
                ) else { return }
                event.type = step.type
                event.flags = []
                InputObserver.markAgentEvent(event)
                event.post(tap: .cghidEventTap)
            } else if let point = step.point, let button = step.button {
                ToolRegistry.postMouse(step.type, at: point, button: button)
            }
        }
        for step in steps { send(step) }
    }
}

/// Series start and "aborted by human" state for one turn.
final class HumanTakeoverSession: @unchecked Sendable {
    private let lock = NSLock()
    private var start: Date?
    private var abortedByHuman = false

    /// The first input call sets the series start; following calls compare against it.
    func seriesStart(now: Date = Date()) -> Date {
        lock.lock(); defer { lock.unlock() }
        if let start { return start }
        start = now
        return now
    }

    func reset() {
        lock.lock(); defer { lock.unlock() }
        start = nil
        abortedByHuman = false
    }

    func markAborted() {
        lock.lock(); defer { lock.unlock() }
        abortedByHuman = true
    }

    var aborted: Bool {
        lock.lock(); defer { lock.unlock() }
        return abortedByHuman
    }
}

/// F2: runs before GUI tools. A person pressing a key/button or moving >12 pt since the
/// series started makes the next call fail, releases held input and raises the turn's
/// abort signal. The tap remains listen-only; human events are never swallowed.
struct HumanTakeoverGuardInterceptor: ToolInterceptor {
    let name = "human_takeover"
    let session: HumanTakeoverSession
    let events: @Sendable () -> [ObservedEvent]
    let now: @Sendable () -> Date
    let release: @Sendable (CGPoint?) -> Void

    init(
        session: HumanTakeoverSession = HumanTakeoverSession(),
        events: @escaping @Sendable () -> [ObservedEvent] = {
            InputObserver.shared.snapshot()
        },
        now: @escaping @Sendable () -> Date = { Date() },
        release: @escaping @Sendable (CGPoint?) -> Void = { point in
            HumanTakeover.releaseHeldInput(at: point)
        }
    ) {
        self.session = session
        self.events = events
        self.now = now
        self.release = release
    }

    func beforeCall(_ call: ToolCall, context: ToolCallContext) async throws -> GuardVerdict {
        guard HumanTakeover.isInputCall(call) else { return .pass }
        let start = session.seriesStart(now: now())
        let observed = events()
        guard HumanTakeover.shouldYield(events: observed, since: start) else { return .pass }
        let point = HumanTakeover.lastHumanPoint(events: observed, since: start)
        release(point)
        session.markAborted()
        context.cancel.abort("человек взял управление")
        return .deny(
            reason: "человек взял управление, остановился. прервано человеком: да",
            guidance: "Не повторяй действие вслепую: человек сейчас работает сам. "
                + "Верни управление и спроси, когда продолжить."
        )
    }

    func afterResult(
        _ call: ToolCall, result: ToolResult, context: ToolCallContext
    ) async -> ToolResult {
        guard ["ui", "mouse", "keyboard"].contains(call.name) else { return result }
        guard !result.output.contains("прервано человеком:") else { return result }
        let suffix = "\nпрервано человеком: \(session.aborted ? "да" : "нет")"
        return ToolResult(
            output: result.output + suffix,
            isError: result.isError,
            canonicalValue: result.canonicalValue
        )
    }
}
