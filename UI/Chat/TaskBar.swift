import SwiftUI

/// R66: one line explains why the work waits and what comes next. It is a task card,
/// not a todo list.
struct TaskBar: View {
    let task: TaskCard
    @Environment(\.theme) private var theme

    var body: some View {
        HStack(spacing: Spacing.small) {
            Text("Задача: " + task.goal).lineLimit(1)
            Spacer(minLength: Spacing.small)
            Text(task.status.rawValue)
                .font(.caption)
                .foregroundStyle(.secondary)
            if let waiting = task.waitingFor {
                Text("· ждёт: " + waiting)
                    .font(.caption)
                    .lineLimit(1)
            }
            if let next = task.nextStep {
                Text("· дальше: " + next)
                    .font(.caption)
                    .lineLimit(1)
            }
        }
        .font(AppFont.status())
        .padding(.horizontal, Spacing.medium)
        .padding(.vertical, Spacing.offGrid5)
        .background(theme.contentBackground)
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Задача: \(task.goal). Статус \(task.status.rawValue). "
            + (task.waitingFor.map { "Ждёт \($0). " } ?? "")
            + (task.nextStep.map { "Дальше \($0)." } ?? ""))
    }
}
