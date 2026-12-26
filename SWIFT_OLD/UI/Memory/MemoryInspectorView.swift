import SwiftUI

extension Notification.Name {
    static let openMemoryInspector = Notification.Name("openMemoryInspector")
}

/// R74: a small window over the same services the tools use. Search, inspect, pin,
/// change importance, correct, archive and preview deletion. No SQL, no bulk edits.
struct MemoryInspectorView: View {
    let services: AppServices?
    @Environment(\.dismiss) private var dismiss
    @Environment(\.theme) private var theme
    @State private var query = ""
    @State private var scope = ScopeFilter.current
    @State private var items: [MemoryItem] = []
    @State private var selectedID: Int64?
    @State private var correction = ""
    @State private var message: String?
    @State private var pendingDelete: MemoryItem?
    @State private var showDelete = false

    enum ScopeFilter: String, CaseIterable, Identifiable {
        case current = "Текущий проект"
        case personal = "Личное"
        case all = "Всё"
        var id: String { rawValue }
    }

    var body: some View {
        NavigationSplitView {
            List(selection: $selectedID) {
                ForEach(items, id: \.id) { item in
                    memoryRow(item)
                    .tag(item.id)
                }
            }
            .frame(minWidth: 260)
            .searchable(text: $query, prompt: "Поиск по памяти")
            .onSubmit(of: .search) { Task { await reload() } }
            .toolbar {
                ToolbarItem(placement: .primaryAction) {
                    Button("Найти") { Task { await reload() } }
                }
                ToolbarItem(placement: .cancellationAction) {
                    Picker("Область", selection: $scope) {
                        ForEach(ScopeFilter.allCases) { Text($0.rawValue).tag($0) }
                    }
                    .onChange(of: scope) { _, _ in Task { await reload() } }
                }
            }
            .task { await reload() }
        } detail: {
            if let item = items.first(where: { $0.id == selectedID }) {
                detail(for: item)
            } else {
                ContentUnavailableView(
                    "Выбери запись", systemImage: "brain",
                    description: Text("Слева — поиск и список. Действия меняют одну запись.")
                )
            }
        }
        .frame(minWidth: 760, minHeight: 480)
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button("Закрыть") { dismiss() }
            }
        }
        .alert("Удалить из памяти?", isPresented: $showDelete) {
            Button("Отмена", role: .cancel) { pendingDelete = nil }
            Button("Удалить", role: .destructive) { Task { await confirmDelete() } }
        } message: {
            Text("Диалог и старые бэкапы не переписываются; tombstone не даст факту вернуться. Это не secure erase.")
        }
    }

    private func detail(for item: MemoryItem) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Spacing.medium) {
                Text(item.content).textSelection(.enabled)
                LabeledContent("Область", value: scopeLabel(item))
                LabeledContent("Тип", value: "\(item.area) / \(item.claimType)")
                LabeledContent("Доверие", value: item.trust)
                LabeledContent("Источник", value: item.sourceClientID ?? "не записан")
                LabeledContent("Наблюдено", value: item.observedAt ?? item.createdAt)
                if let from = item.validFrom, let to = item.validTo {
                    LabeledContent("Действительно", value: "\(from.prefix(10)) — \(to.prefix(10))")
                }
                Toggle("Закрепить", isOn: Binding(
                    get: { item.pinned },
                    set: { value in Task { await setPinned(item, value) } }
                ))
                Picker("Важность", selection: Binding(
                    get: { item.importance },
                    set: { value in Task { await setImportance(item, value) } }
                )) {
                    Text("0 — мусор").tag(0)
                    Text("1 — обычная").tag(1)
                    Text("2 — критичная").tag(2)
                }
                .pickerStyle(.segmented)

                Divider()

                Text("Исправить").font(.headline)
                Text("Старое: \(item.content)")
                    .font(.caption).foregroundStyle(.secondary)
                TextEditor(text: $correction)
                    .frame(minHeight: 80)
                HStack {
                    Button("Заменить исправлением") { Task { await correct(item) } }
                        .disabled(correction.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    Button("Скрыть (архив)") { Task { await archive(item) } }
                    Button("Удалить…", role: .destructive) {
                        pendingDelete = item
                        showDelete = true
                    }
                }
                if let message { Text(message).font(.caption).foregroundStyle(.secondary) }
            }
            .padding(Spacing.large)
        }
    }

    private func scopeLabel(_ item: MemoryItem) -> String {
        guard let root = item.workspaceRoot, !root.isEmpty else { return item.scope }
        return item.scope + " · " + root
    }

    @ViewBuilder
    private func memoryRow(_ item: MemoryItem) -> some View {
        let sourceLine: String = item.sourceClientID.map { "источник: \($0.prefix(12))" } ?? ""
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text("#\(item.id)").font(.caption).monospaced()
                if item.pinned { Image(systemName: "pin.fill").font(.caption2) }
                if item.importance >= 2 {
                    Text("важно").font(.caption2).foregroundStyle(theme.warning)
                }
                Spacer()
                Text(item.trust).font(.caption2).foregroundStyle(.secondary)
            }
            Text(item.content).lineLimit(3)
            HStack(spacing: 8) {
                Text(item.area).font(.caption2).foregroundStyle(.secondary)
                if item.localOnly { Text("local-only").font(.caption2) }
                if !sourceLine.isEmpty {
                    Text(sourceLine).font(.caption2).foregroundStyle(.secondary)
                }
            }
        }
    }

    private func scopeVisibility() -> MemoryVisibility {
        guard let services else { return .personal }
        switch scope {
        case .current: return .current(projectRoot: services.workspaceState.url.path)
        case .personal: return .personal
        case .all:
            var visibility = MemoryVisibility.all
            visibility.includeHistory = true
            return visibility
        }
    }

    private func reload() async {
        guard let services else { return }
        do {
            items = query.trimmingCharacters(in: .whitespaces).isEmpty
                ? try await services.memory.list(limit: 100, visibility: scopeVisibility())
                : try await services.memory.search(
                    query, limit: 50, fallback: false, visibility: scopeVisibility()
                )
        } catch {
            items = []
            message = "Поиск не удался: \(error.localizedDescription)"
        }
    }

    private func setPinned(_ item: MemoryItem, _ value: Bool) async {
        try? await services?.memory.setPinned(id: item.id, pinned: value)
        await reload()
    }

    private func setImportance(_ item: MemoryItem, _ value: Int) async {
        try? await services?.memory.setImportance(id: item.id, importance: value)
        await reload()
    }

    private func correct(_ item: MemoryItem) async {
        guard !correction.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        do {
            let replacement = try await services?.memory.feedback(
                id: item.id, verdict: "incorrect", correction: correction
            )
            message = "Новая версия: #\(replacement?.id ?? 0). Старая сохранена как история."
            correction = ""
            await reload()
        } catch {
            message = "Не исправлено: \(error.localizedDescription)"
        }
    }

    private func archive(_ item: MemoryItem) async {
        try? await services?.memory.avoid(ids: [item.id], reason: "архив из инспектора")
        message = "Скрыто из текущей памяти, история сохранена."
        await reload()
    }

    private func confirmDelete() async {
        guard let services, let item = pendingDelete else { return }
        do {
            _ = try await services.memory.forget(
                query: "#\(item.id)", force: true, visibility: .all
            )
            message = "Удалено #\(item.id). Диалог и бэкапы не переписаны."
            pendingDelete = nil
            await reload()
        } catch {
            message = "Не удалено: \(error.localizedDescription)"
        }
    }
}
