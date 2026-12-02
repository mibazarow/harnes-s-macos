import SwiftUI

/// R75: a short first-run path. No permissions at launch, no fake readiness. The trial
/// is read-only and local.
struct OnboardingView: View {
    let services: AppServices?
    @Environment(AppSettings.self) private var settings
    @Environment(\.openSettings) private var openSettings
    @Environment(\.dismiss) private var dismiss
    @State private var step = 0
    @State private var providerCount = 0
    @State private var memoryCount = 0
    @State private var trial = ""

    private let steps = 4

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.large) {
            ProgressView(value: Double(step + 1), total: Double(steps))
            Text(title).font(.title2.bold())

            Group {
                switch step {
                case 0:
                    providerStep
                case 1:
                    memoryStep
                case 2:
                    scopeStep
                default:
                    trialStep
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            Spacer()
            HStack {
                Button("Назад") { step = max(0, step - 1) }
                    .disabled(step == 0)
                Spacer()
                if step < steps - 1 {
                    Button("Дальше") { step += 1 }
                        .keyboardShortcut(.defaultAction)
                } else {
                    Button("Готово") {
                        UserDefaults.standard.set(true, forKey: "onboarding.completed")
                        dismiss()
                    }
                    .keyboardShortcut(.defaultAction)
                }
            }
        }
        .padding(Spacing.section)
        .frame(width: 560, height: 420)
        .task { await refresh() }
    }

    private var title: String {
        switch step {
        case 0: return "Подключи провайдера"
        case 1: return "Что уходит модели"
        case 2: return "Где работает агент"
        default: return "Пробный read-only сценарий"
        }
    }

    private var providerStep: some View {
        VStack(alignment: .leading, spacing: Spacing.small) {
            Text(providerCount > 0
                ? "Провайдеров настроено: \(providerCount). Проверь основную модель."
                : "Пока ни одного провайдера. Добавь endpoint и модель — без этого ответов не будет.")
            Button("Открыть настройки провайдеров") { openSettings() }
            Text("Разрешения macOS не запрашиваются при старте: только когда инструмент действительно понадобится.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private var memoryStep: some View {
        VStack(alignment: .leading, spacing: Spacing.small) {
            Text("Память и история лежат локально в ~/HARNES_S_DATA. В запрос уходят только выбранные записи памяти, последние сообщения и результаты инструментов этого хода.")
            Text("Local-only записи не отправляются внешнему провайдеру. Секреты хранятся локально; смотри вкладку «Данные», чтобы увидеть пределы бэкапа.")
                .font(.caption).foregroundStyle(.secondary)
            Text("Стиль меняет форму ответа, но не факты, безопасность и длину по прямой просьбе.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private var scopeStep: some View {
        VStack(alignment: .leading, spacing: Spacing.small) {
            Text("Текущая рабочая папка: \(services?.workspaceState.url.path ?? "не выбрана")")
                .textSelection(.enabled)
            Toggle("Работать без подтверждений", isOn: Binding(
                get: { settings.autopilot }, set: { settings.autopilot = $0 }
            ))
            Text("Без подтверждений агент выполняет обычные инструменты сразу; аварийные команды и действия выше обычного уровня всё равно требуют решения.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private var trialStep: some View {
        VStack(alignment: .leading, spacing: Spacing.small) {
            Text("Память: \(memoryCount) активных записей.")
            Button("Проверить память (read-only)") {
                Task { await runTrial() }
            }
            if !trial.isEmpty {
                Text(trial).font(.caption).textSelection(.enabled)
            }
            Text("Это не отправляет запрос провайдеру и ничего не меняет.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func refresh() async {
        guard let services else { return }
        providerCount = (try? await services.providers.list())?.count ?? 0
        memoryCount = (try? await services.memory.list(limit: 200, visibility: .all))?.count ?? 0
    }

    private func runTrial() async {
        guard let services else { return }
        let items = (try? await services.memory.list(limit: 3, visibility: .all)) ?? []
        trial = items.isEmpty
            ? "Память пуста — это нормальный старт."
            : items.map { "#\($0.id) \($0.content.prefix(80))" }.joined(separator: "\n")
    }
}
