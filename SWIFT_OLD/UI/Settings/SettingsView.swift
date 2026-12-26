import SwiftUI

struct SettingsView: View {
    let services: AppServices?

    @State private var tab = Tab.general

    private enum Tab: Hashable {
        case general, style, providers, data
    }

    var body: some View {
        TabView(selection: $tab) {
            GeneralSettingsView()
                .tabItem { Label("Основные", systemImage: "gearshape") }
                .tag(Tab.general)

            StyleSettingsView(services: services)
                .tabItem { Label("Стиль", systemImage: "textformat") }
                .tag(Tab.style)

            ProvidersSettingsView(services: services)
                .tabItem { Label("Провайдеры", systemImage: "server.rack") }
                .tag(Tab.providers)

            DataSettingsView(services: services)
                .tabItem { Label("Данные", systemImage: "externaldrive") }
                .tag(Tab.data)
        }
        // The native settings window sizes itself; a fixed frame breaks it when the
        // system font changes.
        .frame(minWidth: Layout.settingsWidth, minHeight: Layout.settingsHeight)
        .theme(ThemeTokens.copper)
        .tint(ThemeTokens.copper.accent)
        .preferredColorScheme(ThemeTokens.copper.scheme)
    }
}

struct GeneralSettingsView: View {
    @Environment(AppSettings.self) private var settings

    var body: some View {
        @Bindable var settings = settings

        Form {
            Section {
                Toggle("Моноширинный интерфейс", isOn: $settings.monoInterface)
                Text("По умолчанию интерфейс набран системным SF Pro; код и пути всегда моноширинные. Включите, чтобы вернуть Nordwand Mono всему интерфейсу.")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                Picker("Шрифт кода", selection: $settings.fontFamily) {
                    Text("Nordwand Mono (встроенный)")
                        .tag(AppFont.bundledFamily)
                    Divider()
                    ForEach(AppFont.installedFamilies(), id: \.self) { family in
                        Text(family).tag(family)
                    }
                }
                .pickerStyle(.menu)

                HStack(spacing: Spacing.medium) {
                    Text("Размер шрифта чата")
                    Slider(
                        value: $settings.fontSize,
                        in: FontSize.transcriptMin...FontSize.transcriptMax,
                        step: 1
                    )
                    Text("\(Int(settings.fontSize))")
                        .monospacedDigit()
                        .foregroundStyle(.secondary)
                        .frame(width: Spacing.offGrid28, alignment: .trailing)
                }
                Text("Масштабирует только транскрипт: тулбар и настройки живут в системном размере.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Внешний вид")
            }

            Section {
                Picker("Длина ответов", selection: $settings.answerLength) {
                    Text("Кратко").tag("short")
                    Text("По задаче").tag("balanced")
                    Text("Подробно").tag("detailed")
                }
                .pickerStyle(.segmented)
                Text("Это инструкция к содержанию, а не sampling temperature. Прямая просьба «подробно» или «кратко» важнее профиля.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Toggle("Работать без подтверждений", isOn: $settings.autopilot)
                Text("Инструменты выполняются сразу. Аварийные команды, ломающие систему, блокируются всегда.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Toggle("Пробный прогон мыши и клавиатуры", isOn: $settings.dryRunGUI)
                Text("Клики, ввод и меню только показываются планом и не выполняются. Это не режим плана: он отключает правку файлов и команды, а пробный прогон — только события ввода.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Агент")
            }

            Section {
                HStack(spacing: Spacing.medium) {
                    Text("Автокомпактация")
                    Slider(value: $settings.compactionThresholdPercent, in: 50...95, step: 5)
                    Text("\(Int(settings.compactionThresholdPercent))%")
                        .monospacedDigit()
                        .foregroundStyle(.secondary)
                        .frame(width: Spacing.offGrid38, alignment: .trailing)
                }
                Text("Порог считается от окна модели. Данные при компакции не удаляются.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Контекст")
            }
        }
        .formStyle(.grouped)
    }
}
