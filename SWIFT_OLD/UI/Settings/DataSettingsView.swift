import SwiftUI

/// R55: the person must see what a backup covers, how big it is, and what it does not
/// carry — secrets in plaintext, browser logins and files outside the data folder.
struct DataSettingsView: View {
    let services: AppServices?

    @State private var records: [BackupRecord] = []
    @State private var message: String?
    @State private var busy = false
    @State private var usageLine = ""
    @State private var dailyCost = ""
    @State private var dailyCalls = ""
    @State private var secretAlias = ""
    @State private var secretValue = ""
    @State private var secretNote = ""

    private var latestVerified: BackupRecord? {
        records.first { $0.verified }
    }

    var body: some View {
        Form {
            Section {
                TextField("Алиас", text: $secretAlias)
                SecureField("Значение", text: $secretValue)
                TextField("Заметка", text: $secretNote)
                Button("Сохранить локально") { Task { await saveSecret() } }
                    .disabled(secretAlias.isEmpty || secretValue.isEmpty)
                Text("Ввод не создаёт сообщение провайдеру. Значение лежит в локальной SQLite без шифрования; бэкап переносит его вместе с папкой. Уже раскрытый провайдеру секрет нельзя «отозвать» локальным удалением.")
                    .font(.caption).foregroundStyle(.secondary)
            } header: {
                Text("Секреты")
            }

            Section {
                if let latest = latestVerified {
                    LabeledContent("Последняя проверенная копия") {
                        Text("\(format(latest.databaseBytes)) · \(latest.createdAt.prefix(10))")
                            .monospacedDigit()
                    }
                } else {
                    LabeledContent("Последняя проверенная копия", value: "нет")
                }
                LabeledContent("Копий на диске", value: "\(records.count)")
                if let message {
                    Text(message)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                HStack(spacing: Spacing.medium) {
                    Button {
                        Task { await createBackup() }
                    } label: {
                        if busy { ProgressView().controlSize(.small) } else { Text("Создать проверенную копию") }
                    }
                    .disabled(services == nil || busy)

                    Button("Собрать диагностику") {
                        Task { await collectDiagnostics() }
                    }
                    .disabled(services == nil || busy)
                }
            } header: {
                Text("Резервные копии")
            } footer: {
                Text("Копия — согласованный snapshot базы: история, память, связи, настройки, skills и активное состояние. Веса модели и воспроизводимые индексы не дублируются; индекс памяти проверяется и перестраивается при восстановлении.")
            }

            Section {
                if !usageLine.isEmpty {
                    Text(usageLine)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                HStack(spacing: Spacing.medium) {
                    TextField("Дневной бюджет", text: $dailyCost)
                        .frame(width: 150)
                    TextField("Лимит вызовов", text: $dailyCalls)
                        .frame(width: 150)
                    Button("Сохранить лимиты") { Task { await saveBudget() } }
                }
                Text("Бюджет в валюте провайдера. Без тарифа денежный потолок не гарантируется: действует лимит вызовов. Проверка идёт до каждого вызова, включая компакцию и фоновые задачи.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Стоимость")
            }

            Section {
                Text("Папка данных переносится целиком. Секреты и API-ключи лежат в ней в открытом виде; браузерные логины и файлы вне папки данных в копию не входят.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text("Восстановление готовит staging-файл и применяется при следующем запуске, чтобы не заменять базу под работающими писателями.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Что переносится")
            }

            if !records.isEmpty {
                Section {
                    ForEach(records.prefix(8), id: \.id) { record in
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(record.id).font(.caption).monospaced()
                                Text(record.note ?? (record.verified ? "проверена" : "не проверена"))
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                            }
                            Spacer()
                            Text(format(record.databaseBytes))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .monospacedDigit()
                        }
                    }
                } header: {
                    Text("Последние копии")
                }
            }
        }
        .formStyle(.grouped)
        .task { await refresh() }
    }

    private func refresh() async {
        guard let services else { return }
        records = (try? await services.backups.list()) ?? []
        let totals = await services.usage.totals()
        let coverage = await services.usage.coverage(totals)
        let budget = await services.usage.budget()
        let envelope = services.envelopes.current()
        usageLine = "Запросов: \(totals.requests), тариф известен у "
            + "\(Int((coverage * 100).rounded()))%, без тарифа: \(totals.unpricedRequests). "
            + (envelope.estimated > 0
                ? "Последняя отправка: ~\(envelope.estimated) из \(envelope.limit) токенов."
                : "Отправок ещё не было.")
        dailyCost = budget.dailyCost.map { String(format: "%.4f", $0) } ?? ""
        dailyCalls = budget.dailyCalls.map(String.init) ?? ""
    }

    private func saveSecret() async {
        guard let services else { return }
        do {
            _ = try await services.secrets.save(
                alias: secretAlias, value: secretValue,
                note: secretNote.isEmpty ? nil : secretNote
            )
            message = "Секрет «\(secretAlias)» сохранён локально. Значение не выводится."
            secretValue = ""
            secretNote = ""
        } catch {
            message = "Секрет не сохранён: \(error.localizedDescription)"
        }
    }

    private func saveBudget() async {
        guard let services else { return }
        let cost = dailyCost.trimmingCharacters(in: .whitespaces).isEmpty
            ? nil : Double(dailyCost.replacingOccurrences(of: ",", with: "."))
        let calls = dailyCalls.trimmingCharacters(in: .whitespaces).isEmpty
            ? nil : Int(dailyCalls)
        do {
            try await services.usage.setBudget(.init(dailyCost: cost, dailyCalls: calls))
            message = "Лимиты сохранены."
            await refresh()
        } catch {
            message = "Лимиты не сохранены: \(error.localizedDescription)"
        }
    }

    private func createBackup() async {
        guard let services else { return }
        busy = true
        defer { busy = false }
        do {
            let manifest = try await services.backups.create(note: "вручную из настроек")
            message = "Копия \(manifest.id) проверена: \(manifest.counts.values.reduce(0, +)) записей."
            await refresh()
        } catch {
            message = "Копия не создана: \(error.localizedDescription)"
        }
    }

    private func collectDiagnostics() async {
        guard let services else { return }
        busy = true
        defer { busy = false }
        do {
            let report = await Diagnostics.snapshot(services: services)
            let url = try Diagnostics.export(report)
            message = "Диагностика без текста диалога: \(url.lastPathComponent)."
        } catch {
            message = "Диагностика не собрана: \(error.localizedDescription)"
        }
    }

    private func format(_ bytes: Int) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file)
    }
}
