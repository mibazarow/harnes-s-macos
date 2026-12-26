import Foundation

/// R69: a denied action becomes a visible request, not a dead end. The UI confirms one
/// request; the confirmation turns into a scoped grant. The model can neither create a
/// request nor approve one.
struct ApprovalRequest: Identifiable, Sendable, Equatable {
    let id: String
    let taskID: String?
    let tool: String
    let action: String?
    let target: String?
    let workspace: String?
    let argsFingerprint: String
    let summary: String
    let createdAt: Date
}

final class ApprovalCenter: @unchecked Sendable {
    private let lock = NSLock()
    private var requests: [String: ApprovalRequest] = [:]

    /// Deduplicated by task/tool/action/target/arguments: a model retrying the same
    /// denied call must not flood the person with identical prompts.
    @discardableResult
    func request(
        taskID: String?, tool: String, action: String?, target: String?,
        workspace: String?, argsFingerprint: String, summary: String,
        now: Date = Date()
    ) -> ApprovalRequest {
        lock.lock(); defer { lock.unlock() }
        if let existing = requests.values.first(where: {
            $0.taskID == taskID && $0.tool == tool && $0.action == action
                && $0.target == target && $0.workspace == workspace
                && $0.argsFingerprint == argsFingerprint
        }) { return existing }
        let request = ApprovalRequest(
            id: UUID().uuidString, taskID: taskID, tool: tool, action: action,
            target: target, workspace: workspace, argsFingerprint: argsFingerprint,
            summary: summary, createdAt: now
        )
        requests[request.id] = request
        return request
    }

    func pending() -> [ApprovalRequest] {
        lock.lock(); defer { lock.unlock() }
        return requests.values.sorted { $0.createdAt < $1.createdAt }
    }

    func take(_ id: String) -> ApprovalRequest? {
        lock.lock(); defer { lock.unlock() }
        return requests.removeValue(forKey: id)
    }

    /// The grant was used: its request is no longer pending.
    func resolve(taskID: String?, tool: String, action: String?, target: String?,
                 workspace: String?, argsFingerprint: String) {
        lock.lock(); defer { lock.unlock() }
        requests = requests.filter { _, request in
            !(request.taskID == taskID && request.tool == tool
                && request.action == action && request.target == target
                && request.workspace == workspace
                && request.argsFingerprint == argsFingerprint)
        }
    }

    func clear(taskID: String? = nil) {
        lock.lock(); defer { lock.unlock() }
        if let taskID {
            requests = requests.filter { $0.value.taskID != taskID }
        } else {
            requests.removeAll()
        }
    }
}
