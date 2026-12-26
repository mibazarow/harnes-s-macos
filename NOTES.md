# HARNES-S Tauri 2 порт — рабочие заметки

Tauri-версия — основной проект в корне репозитория. Старая Swift-версия целиком
перенесена в `SWIFT_OLD/` и больше не развивается. Боевая `~/HARNES_S_DATA` — общая
для обеих версий и не изменяется при разработке.

## Фаза 0 — каркас

- Tauri 2.13, Rust edition 2024, фронтенд vanilla TypeScript + Vite 8.
- Окно: `HARNES-S`, 980×680, identifier `ru.harness.tauri`.
- Точки входа: `src/main.ts` → `src-tauri/src/lib.rs`.
- Команда `storage_status` открывает боевую базу **только на чтение** и ничего не
  создаёт и не мигрирует.
- Карта «Swift-файл → Rust-модуль → тест» ниже сгенерирована
  `python3 scripts/gen_mapping.py` (209 файлов, исходники читаются из `SWIFT_OLD/`).

Команды разработки из корня репозитория:

```bash
pnpm install
pnpm build
cd src-tauri && cargo test --release
cd .. && pnpm tauri build
```

## Зависимости и обоснование

| Зависимость | Зачем |
|---|---|
| `tauri` 2 | окно, IPC, сборка бандла; без плагинов сверх нужного |
| `serde` / `serde_json` | обмен структурами между Rust-ядром и web-UI |
| `rusqlite` 0.38 (bundled) | SQLite 3.55 с FTS5, тот же формат файла, что GRDB |
| `sha2` 0.10 | `content_hash` памяти и хеши дедупликации (как CryptoKit) |
| `reqwest` / `futures-util` / `tokio` | провайдеры, SSE, web, MCP, файлы |
| `regex` / `base64` | edit_file, webfetch, скриншоты в сообщениях |
| `zip` 2 | docx/xlsx/pptx/odt без системного unzip |
| `image` 0.25 | crop/rotate/resize для `image_read` |
| `printpdf` 0.7 | PDF в `doc_write` со встроенным шрифтом Nordwand |
| `tempfile` 3 (dev) | временные копии базы в тестах |

Фронтенд: `@tauri-apps/api`, `@tauri-apps/cli`, `typescript`, `vite`. Лишний
`@tauri-apps/plugin-opener` из шаблона удалён. Никакой телеметрии и сетевых
вызовов «домой».

## Фаза 1 — хранилище

- `src-tauri/src/storage/schema.rs`: все миграции v1…v45, ledger
  `grdb_migrations` с теми же идентификаторами. Схема пустой базы совпадает с
  боевой базой Swift **байт-в-байт** по всем 91 строкам `sqlite_master`
  (`tests/fixtures/schema_v45.json`).
- `src-tauri/src/storage/repo.rs`: CRUD по `app_state`, `providers`, `messages`
  (+FTS), `memory` (tombstones, supersedes, merged_into, FTS), `secrets`
  (список только с масками), `schedules`, `artifacts`, `file_versions`, `trash`,
  `operations`, `actions`, `tasks`, `todos`, `grants`.
- `Storage::open` ставит WAL, `foreign_keys=ON`, `synchronous=NORMAL`,
  busy-timeout 5 с, права файла `0600`.
- Данные для разработки — только копия: `HARNESS_DATA_DIR=/tmp/...` или
  `Storage::open(path)` на копии. Тест `opening_existing_swift_schema_runs_no_migrations`
  копирует `harness.db*` во временную папку и проверяет чтение, FTS и повторное
  открытие без записи в боевую базу.

Состояние на 26.12.2026 (копия боевой базы): `messages=49475`,
`memory=1075`, `embeddings=1072`, `providers=3`, `schedules=7`,
`secrets=30`; FTS: `history(HARNESS)=5`, `memory(nvidia)=5`.

## Проверки фаз 0–1

- `pnpm build` — зелёный.
- `pnpm tauri build` — собраны
  `src-tauri/target/release/bundle/macos/HARNES-S.app` и
  `src-tauri/target/release/bundle/dmg/HARNES-S_0.1.0_aarch64.dmg`.
- `cd src-tauri && cargo test --release` — 33 теста, 0 падений
  (схема, CRUD/FTS, память, Ollama/mock embeddings, промпт, контекст, safety,
  88 инструментов, mock-SSE, patch/документы/изображения/learned skills, Unicode-обрезка).
- Схема пустой базы: 45 миграций, 91 строка `sqlite_master`, совпадение с
  фикстурой Swift v45 `tests/fixtures/schema_v45.json` пообъектно и
  посимвольно.
- Swift-часть не изменена; `git status` по `App/ Core/ UI/ Services/ Storage/
  Models/ Tests/ Resources/ project.yml` чистый.
- Визуальный запуск окна `pnpm tauri dev` не выполнялся, чтобы не открывать
  окно поверх текущей работы; сборка бандла проверена.

## Фазы 2–5 — что перенесено

- **Память:** `src-tauri/src/memory.rs` — FTS5 bm25, `MemoryRanker` (0.985/день,
  frequency cap 5, importance 0.5/1/1.5), свежесть `[новое]/[обновлено]`, гибридная
  фьюжн `0.7 lexical + 0.3 semantic`, один hop по `memory_links` с весом 0.5,
  `retrieve` с порогом 0.2 и лимитом 3 на area, стабильный prompt-блок,
  `memory_feedback`, stats.
- **Эмбеддинги:** `src-tauri/src/embeddings.rs` — таблица `embeddings` 768×f32
  little-endian, L2-нормировка, cosine, `embeddings.version` через триггеры.
  Основной бэкенд — **Ollama** (`POST http://127.0.0.1:11434/api/embed`,
  модель `embeddinggemma:latest`, 768 измерений), через std::net HTTP без
  платформенных зависимостей. Настраивается `HARNESS_OLLAMA_URL` и
  `HARNESS_OLLAMA_EMBED_MODEL`. `HashEmbedder` остался только для тестов.
  Онбординг предупреждает: Ollama ставится отдельно, `ollama pull embeddinggemma`,
  и показывает live-статус через команду `ollama_status`.
- **Провайдеры/агент:** `llm.rs`, `agent.rs`, `context.rs` — SSE-стрим,
  `reasoning_content`, `tool_calls`, usage/cache, ретраи до первого байта,
  повтор без `presence_penalty`/`frequency_penalty` на generic `invalid_request`;
  `TokenEstimator` 3.6/4.0/2.8/2.1, `WindowBudget`, `ContextComposer`, `LoopGuard`,
  `CompactionService` (checkpoint, `chat_state.summarized_up_to`), `Prompts.system`
  побайтно (10 926 байт, sha256 `c909…6049`), `STYLE`-блок, `UntrustedContent`,
  `TruncationGuard`, `TrustCheck`, `IrreversibleGuard`.
- **Инструменты:** `src-tauri/src/tools/catalog.rs` сгенерирован скриптом
  `scripts/gen_catalog.py` из `Core/Agent/ToolDefinitions.swift`: **88 инструментов**
  (14 core + 10 normal + 64 deferred) с точными JSON-схемами, описаниями и
  `concurrency_safe`. `ToolRegistry` исполняет файловые, shell, git, память,
  секреты, расписание, скиллы, артефакты, историю, web, MCP stdio; системные
  инструменты (`ui`, `mouse`, `keyboard`, `screenshot`, `windows`, `power`,
  `display`, `network`, `notify`, `spotlight`, `launchd`, …) идут через
  `PlatformOps`.
  Портативные не-системные инструменты добиты в `tools/portable.rs`:
  `apply_patch` (чистый Rust unified diff), `doc_read` (pdf через `pdftotext`,
  docx/odt/pptx/xlsx через zip+XML, rtf, текст), `doc_write` (docx/rtf/pdf через
  printpdf со шрифтом Nordwand, html/md/txt), `image_read` (info/crop/rotate/
  resize, PDF-страница через `pdftoppm`), `skill_learn` (save/patch/list/read с
  чисткой секретов и защитой ручных правок), `process` (run/list/logs/wait/stop/
  ps/info/signal/kill_tree), `browser` (портативная HTTP-сессия: goto/open/text/
  html/tabs/switch/back/forward/reload/click по ссылкам/state; DOM-клики/fill/
  eval/screenshot требуют движка рендеринга), `skill_install` из URL с превью.
- **MCP:** `services.rs::mcp_client` — stdio JSON-RPC: `initialize`,
  `tools/list`, `tools/call`, вызов `mcp__<server>__<tool>`.
- **Скиллы/команды:** чтение `config/skills`, слэш-команды `/help /memory
  /remember /search /secret /skills /mcp /clear /checkpoint /compact /stats`.
- **UI:** `src/` — светлая тема «Пузыри» по `design/chat-stand.html`, шрифт
  Nordwand Mono (все 6 начертаний в `src/assets/fonts`), пузыри, размышления,
  тулы, markdown/код, композер с чипами модели/контекста/плана, слэш-подсказки,
  настройки (Провайдеры/Данные/Стиль/Основные), инспектор памяти, палитра ⌘K,
  поиск ⌘F, онбординг, горячие клавиши. Иконка перенесена из
  `Resources/Assets.xcassets/AppIcon.appiconset` через `tauri icon`.
- **Платформа:** по слову Михи macOS-специфика убрана. `platform/mod.rs` содержит
  только трейт `PlatformOps` и нейтральную заглушку `UnimplementedPlatformOps`,
  одинаковую для всех ОС. Нет `osascript`, `screencapture`, `pmset` и т.п.;
  shell-хелпер выбирает `cmd.exe` на Windows и `sh` на остальных. Будущие
  Windows/macOS/Linux бэкенды добавляются отдельными модулями за тем же трейтом.

## Чего ещё нет (честный долг)

- Нативные `PlatformOps`-бэкенды (Win32/UIA, macOS AX/ScreenCaptureKit,
  Linux AT-SPI/PipeWire) — сознательно отложены по решению Михи. Поэтому
  системные инструменты (`ui`, `mouse`, `keyboard`, `screenshot`, `windows`,
  `power`, `display`, `notify`, `spotlight`, `launchd`, `contacts`, `calendar`,
  `share`, `ocr`, `app_script`, `shortcut`, `files`) честно отвечают «бэкенд не
  подключён».
- `browser` — портативная HTTP-сессия, а не Chromium: DOM-клики/fill/eval/
  screenshot/network требуют отдельного движка (Chromium/WebView).
- PDF-чтение/рендер требует системного `pdftotext`/`pdftoppm` (poppler, как и в
  Swift-версии); без него инструмент возвращает понятную ошибку.
- Полный перенос 1287 Swift-сценариев в Rust-тесты не завершён: сейчас 33 Rust-теста
  (схема, CRUD, FTS, память/ранкер, Ollama/mock embeddings, промпт, контекст,
  safety, каталог 88 тулов, mock-SSE провайдера и агентного цикла, patch,
  документы, изображения, learned skills, Unicode-обрезка памяти).

## Карта переноса (209 файлов)

<!-- MAPPING:START -->
| # | Swift-файл | Строк | Rust-модуль (план) | Тест / эталон |
|---:|---|---:|---|---|
| 1 | `SWIFT_OLD/App/DemoTranscript.swift` | 305 | `demo_transcript` | `src-tauri/tests/demo_transcript_test.rs (план)` |
| 2 | `SWIFT_OLD/App/GlobalStopHotkey.swift` | 123 | `global_stop_hotkey` | `src-tauri/tests/global_stop_hotkey_test.rs (план)` |
| 3 | `SWIFT_OLD/App/HarnessApp.swift` | 93 | `harness_app` | `src-tauri/tests/harness_app_test.rs (план)` |
| 4 | `SWIFT_OLD/App/HotkeyPanel.swift` | 158 | `hotkey_panel` | `src-tauri/tests/hotkey_panel_test.rs (план)` |
| 5 | `SWIFT_OLD/App/RootView.swift` | 419 | `root_view` | `src-tauri/tests/root_view_test.rs (план)` |
| 6 | `SWIFT_OLD/Core/Agent/AXTree.swift` | 170 | `ax_tree` | `Tests/AXTreeTests.swift` |
| 7 | `SWIFT_OLD/Core/Agent/ActionJournal.swift` | 387 | `action_journal` | `Tests/ActionJournalTests.swift` |
| 8 | `SWIFT_OLD/Core/Agent/AgentGuards.swift` | 507 | `agent_guards` | `src-tauri/tests/agent_guards_test.rs (план)` |
| 9 | `SWIFT_OLD/Core/Agent/AgentLoop.swift` | 429 | `agent_loop` | `Tests/AgentLoopIntegrationTests.swift` |
| 10 | `SWIFT_OLD/Core/Agent/AnnotationOverlay.swift` | 173 | `annotation_overlay` | `src-tauri/tests/annotation_overlay_test.rs (план)` |
| 11 | `SWIFT_OLD/Core/Agent/ApprovalCenter.swift` | 75 | `approval_center` | `src-tauri/tests/approval_center_test.rs (план)` |
| 12 | `SWIFT_OLD/Core/Agent/BonjourDiscovery.swift` | 54 | `bonjour_discovery` | `src-tauri/tests/bonjour_discovery_test.rs (план)` |
| 13 | `SWIFT_OLD/Core/Agent/BrowserSession.swift` | 378 | `browser_session` | `Tests/BrowserSessionTests.swift` |
| 14 | `SWIFT_OLD/Core/Agent/CalendarControl.swift` | 165 | `calendar_control` | `src-tauri/tests/calendar_control_test.rs (план)` |
| 15 | `SWIFT_OLD/Core/Agent/CommandLanguage.swift` | 232 | `command_language` | `Tests/CommandLanguageTests.swift` |
| 16 | `SWIFT_OLD/Core/Agent/CompactionLog.swift` | 39 | `compaction_log` | `Tests/CompactionLogTests.swift` |
| 17 | `SWIFT_OLD/Core/Agent/CompactionService.swift` | 442 | `compaction_service` | `src-tauri/tests/compaction_service_test.rs (план)` |
| 18 | `SWIFT_OLD/Core/Agent/ContactControl.swift` | 121 | `contact_control` | `src-tauri/tests/contact_control_test.rs (план)` |
| 19 | `SWIFT_OLD/Core/Agent/ContextComposer.swift` | 353 | `context_composer` | `Tests/ContextComposerTests.swift` |
| 20 | `SWIFT_OLD/Core/Agent/DisplayControl.swift` | 209 | `display_control` | `src-tauri/tests/display_control_test.rs (план)` |
| 21 | `SWIFT_OLD/Core/Agent/DryRun.swift` | 132 | `dry_run` | `Tests/DryRunTests.swift` |
| 22 | `SWIFT_OLD/Core/Agent/EnvironmentCheck.swift` | 177 | `environment_check` | `Tests/EnvironmentCheckTests.swift` |
| 23 | `SWIFT_OLD/Core/Agent/FactExtraction.swift` | 318 | `fact_extraction` | `Tests/FactExtractionTests.swift` |
| 24 | `SWIFT_OLD/Core/Agent/FileLines.swift` | 127 | `file_lines` | `src-tauri/tests/file_lines_test.rs (план)` |
| 25 | `SWIFT_OLD/Core/Agent/FileReadingLedger.swift` | 42 | `file_reading_ledger` | `src-tauri/tests/file_reading_ledger_test.rs (план)` |
| 26 | `SWIFT_OLD/Core/Agent/GUIControl.swift` | 326 | `gui_control` | `Tests/GUIControlTests.swift` |
| 27 | `SWIFT_OLD/Core/Agent/GrantHint.swift` | 94 | `grant_hint` | `Tests/GrantHintTests.swift` |
| 28 | `SWIFT_OLD/Core/Agent/GrantInventory.swift` | 190 | `grant_inventory` | `Tests/GrantInventoryTests.swift` |
| 29 | `SWIFT_OLD/Core/Agent/GrantStore.swift` | 137 | `grant_store` | `src-tauri/tests/grant_store_test.rs (план)` |
| 30 | `SWIFT_OLD/Core/Agent/HotkeyConfig.swift` | 89 | `hotkey_config` | `Tests/HotkeyConfigTests.swift` |
| 31 | `SWIFT_OLD/Core/Agent/HumanTakeover.swift` | 195 | `human_takeover` | `Tests/HumanTakeoverTests.swift` |
| 32 | `SWIFT_OLD/Core/Agent/HybridSearch.swift` | 191 | `hybrid_search` | `src-tauri/tests/hybrid_search_test.rs (план)` |
| 33 | `SWIFT_OLD/Core/Agent/ImageCost.swift` | 57 | `image_cost` | `src-tauri/tests/image_cost_test.rs (план)` |
| 34 | `SWIFT_OLD/Core/Agent/InputObserver.swift` | 325 | `input_observer` | `Tests/InputObserverTests.swift` |
| 35 | `SWIFT_OLD/Core/Agent/InputPrimitives.swift` | 88 | `input_primitives` | `Tests/InputPrimitivesTests.swift` |
| 36 | `SWIFT_OLD/Core/Agent/IrreversibleGuard.swift` | 42 | `irreversible_guard` | `src-tauri/tests/irreversible_guard_test.rs (план)` |
| 37 | `SWIFT_OLD/Core/Agent/LaunchdControl.swift` | 87 | `launchd_control` | `src-tauri/tests/launchd_control_test.rs (план)` |
| 38 | `SWIFT_OLD/Core/Agent/LearnedSkills.swift` | 187 | `learned_skills` | `src-tauri/tests/learned_skills_test.rs (план)` |
| 39 | `SWIFT_OLD/Core/Agent/LocalEmbedder.swift` | 202 | `local_embedder` | `Tests/LocalEmbedderTests.swift` |
| 40 | `SWIFT_OLD/Core/Agent/MemoryClaim.swift` | 47 | `memory_claim` | `Tests/MemoryClaimTests.swift` |
| 41 | `SWIFT_OLD/Core/Agent/MemoryContradiction.swift` | 109 | `memory_contradiction` | `Tests/MemoryContradictionTests.swift` |
| 42 | `SWIFT_OLD/Core/Agent/MemoryFreshness.swift` | 34 | `memory_freshness` | `Tests/MemoryFreshnessTests.swift` |
| 43 | `SWIFT_OLD/Core/Agent/MemoryProvenance.swift` | 32 | `memory_provenance` | `Tests/MemoryProvenanceTests.swift` |
| 44 | `SWIFT_OLD/Core/Agent/MemoryUsageCounter.swift` | 52 | `memory_usage_counter` | `Tests/MemoryUsageCounterTests.swift` |
| 45 | `SWIFT_OLD/Core/Agent/MenuTree.swift` | 43 | `menu_tree` | `Tests/MenuTreeTests.swift` |
| 46 | `SWIFT_OLD/Core/Agent/ModelContextPreferences.swift` | 133 | `model_context_preferences` | `Tests/ModelContextPreferencesTests.swift` |
| 47 | `SWIFT_OLD/Core/Agent/ModelSelection.swift` | 81 | `model_selection` | `Tests/ModelSelectionTests.swift` |
| 48 | `SWIFT_OLD/Core/Agent/NotificationDigest.swift` | 93 | `notification_digest` | `Tests/NotificationDigestTests.swift` |
| 49 | `SWIFT_OLD/Core/Agent/NotificationService.swift` | 46 | `notification_service` | `src-tauri/tests/notification_service_test.rs (план)` |
| 50 | `SWIFT_OLD/Core/Agent/OperationLedger.swift` | 238 | `operation_ledger` | `src-tauri/tests/operation_ledger_test.rs (план)` |
| 51 | `SWIFT_OLD/Core/Agent/PatchApplier.swift` | 146 | `patch_applier` | `src-tauri/tests/patch_applier_test.rs (план)` |
| 52 | `SWIFT_OLD/Core/Agent/PermissionsReport.swift` | 45 | `permissions_report` | `Tests/PermissionsReportTests.swift` |
| 53 | `SWIFT_OLD/Core/Agent/PixelMatch.swift` | 216 | `pixel_match` | `Tests/PixelMatchTests.swift` |
| 54 | `SWIFT_OLD/Core/Agent/PowerControl.swift` | 358 | `power_control` | `src-tauri/tests/power_control_test.rs (план)` |
| 55 | `SWIFT_OLD/Core/Agent/ProjectInspector.swift` | 159 | `project_inspector` | `src-tauri/tests/project_inspector_test.rs (план)` |
| 56 | `SWIFT_OLD/Core/Agent/ProjectInstructions.swift` | 90 | `project_instructions` | `Tests/ProjectInstructionsTests.swift` |
| 57 | `SWIFT_OLD/Core/Agent/PromptBlockBudget.swift` | 55 | `prompt_block_budget` | `Tests/PromptBlockBudgetTests.swift` |
| 58 | `SWIFT_OLD/Core/Agent/PromptBreakdown.swift` | 91 | `prompt_breakdown` | `Tests/PromptBreakdownMemoryTests.swift` |
| 59 | `SWIFT_OLD/Core/Agent/PromptPrefix.swift` | 54 | `prompt_prefix` | `Tests/PromptPrefixTests.swift` |
| 60 | `SWIFT_OLD/Core/Agent/Prompts.swift` | 163 | `prompts` | `src-tauri/tests/prompts_test.rs (план)` |
| 61 | `SWIFT_OLD/Core/Agent/RequestBudget.swift` | 84 | `request_budget` | `Tests/RequestBudgetTests.swift` |
| 62 | `SWIFT_OLD/Core/Agent/ScreenGeometry.swift` | 52 | `screen_geometry` | `src-tauri/tests/screen_geometry_test.rs (план)` |
| 63 | `SWIFT_OLD/Core/Agent/ScreenStream.swift` | 99 | `screen_stream` | `Tests/ScreenStreamTests.swift` |
| 64 | `SWIFT_OLD/Core/Agent/ScreenshotScale.swift` | 21 | `screenshot_scale` | `Tests/ScreenshotScaleTests.swift` |
| 65 | `SWIFT_OLD/Core/Agent/ScreenshotVerify.swift` | 36 | `screenshot_verify` | `Tests/ScreenshotVerifyTests.swift` |
| 66 | `SWIFT_OLD/Core/Agent/SecureInput.swift` | 375 | `secure_input` | `Tests/SecureInputTests.swift` |
| 67 | `SWIFT_OLD/Core/Agent/SettingsControl.swift` | 93 | `settings_control` | `src-tauri/tests/settings_control_test.rs (план)` |
| 68 | `SWIFT_OLD/Core/Agent/ShareControl.swift` | 55 | `share_control` | `src-tauri/tests/share_control_test.rs (план)` |
| 69 | `SWIFT_OLD/Core/Agent/ShellSpawn.swift` | 51 | `shell_spawn` | `src-tauri/tests/shell_spawn_test.rs (план)` |
| 70 | `SWIFT_OLD/Core/Agent/SpaceControl.swift` | 141 | `space_control` | `Tests/SpaceControlTests.swift` |
| 71 | `SWIFT_OLD/Core/Agent/SystemReport.swift` | 261 | `system_report` | `Tests/SystemReportTests.swift` |
| 72 | `SWIFT_OLD/Core/Agent/SystemUIGuard.swift` | 32 | `system_ui_guard` | `src-tauri/tests/system_ui_guard_test.rs (план)` |
| 73 | `SWIFT_OLD/Core/Agent/TokenCalibration.swift` | 183 | `token_calibration` | `src-tauri/tests/token_calibration_test.rs (план)` |
| 74 | `SWIFT_OLD/Core/Agent/TokenizerLoader.swift` | 24 | `tokenizer_loader` | `src-tauri/tests/tokenizer_loader_test.rs (план)` |
| 75 | `SWIFT_OLD/Core/Agent/ToolAlternatives.swift` | 141 | `tool_alternatives` | `Tests/ToolAlternativesTests.swift` |
| 76 | `SWIFT_OLD/Core/Agent/ToolArgs.swift` | 59 | `tool_args` | `src-tauri/tests/tool_args_test.rs (план)` |
| 77 | `SWIFT_OLD/Core/Agent/ToolCost.swift` | 85 | `tool_cost` | `src-tauri/tests/tool_cost_test.rs (план)` |
| 78 | `SWIFT_OLD/Core/Agent/ToolDefinitions.swift` | 1063 | `tool_definitions` | `Tests/ToolDefinitionsTests.swift` |
| 79 | `SWIFT_OLD/Core/Agent/ToolInterceptor.swift` | 182 | `tool_interceptor` | `Tests/ToolInterceptorTests.swift` |
| 80 | `SWIFT_OLD/Core/Agent/ToolOutputContract.swift` | 59 | `tool_output_contract` | `Tests/ToolOutputContractTests.swift` |
| 81 | `SWIFT_OLD/Core/Agent/ToolOutputPruner.swift` | 208 | `tool_output_pruner` | `src-tauri/tests/tool_output_pruner_test.rs (план)` |
| 82 | `SWIFT_OLD/Core/Agent/ToolRegistry+Activity.swift` | 113 | `tool_registry_activity` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 83 | `SWIFT_OLD/Core/Agent/ToolRegistry+Agent.swift` | 137 | `tool_registry_agent` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 84 | `SWIFT_OLD/Core/Agent/ToolRegistry+Apps.swift` | 53 | `tool_registry_apps` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 85 | `SWIFT_OLD/Core/Agent/ToolRegistry+Calendar.swift` | 226 | `tool_registry_calendar` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 86 | `SWIFT_OLD/Core/Agent/ToolRegistry+Catalog.swift` | 53 | `tool_registry_catalog` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 87 | `SWIFT_OLD/Core/Agent/ToolRegistry+Code.swift` | 276 | `tool_registry_code` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 88 | `SWIFT_OLD/Core/Agent/ToolRegistry+Contacts.swift` | 95 | `tool_registry_contacts` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 89 | `SWIFT_OLD/Core/Agent/ToolRegistry+Display.swift` | 175 | `tool_registry_display` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 90 | `SWIFT_OLD/Core/Agent/ToolRegistry+Documents.swift` | 531 | `tool_registry_documents` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 91 | `SWIFT_OLD/Core/Agent/ToolRegistry+FileOps.swift` | 198 | `tool_registry_file_ops` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 92 | `SWIFT_OLD/Core/Agent/ToolRegistry+Files.swift` | 472 | `tool_registry_files` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 93 | `SWIFT_OLD/Core/Agent/ToolRegistry+FilesVolumes.swift` | 60 | `tool_registry_files_volumes` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 94 | `SWIFT_OLD/Core/Agent/ToolRegistry+Git.swift` | 120 | `tool_registry_git` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 95 | `SWIFT_OLD/Core/Agent/ToolRegistry+Input.swift` | 178 | `tool_registry_input` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 96 | `SWIFT_OLD/Core/Agent/ToolRegistry+Knowledge.swift` | 525 | `tool_registry_knowledge` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 97 | `SWIFT_OLD/Core/Agent/ToolRegistry+Launchd.swift` | 118 | `tool_registry_launchd` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 98 | `SWIFT_OLD/Core/Agent/ToolRegistry+LearnedSkills.swift` | 114 | `tool_registry_learned_skills` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 99 | `SWIFT_OLD/Core/Agent/ToolRegistry+Macro.swift` | 85 | `tool_registry_macro` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 100 | `SWIFT_OLD/Core/Agent/ToolRegistry+Mouse.swift` | 96 | `tool_registry_mouse` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 101 | `SWIFT_OLD/Core/Agent/ToolRegistry+Network.swift` | 440 | `tool_registry_network` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 102 | `SWIFT_OLD/Core/Agent/ToolRegistry+Observe.swift` | 77 | `tool_registry_observe` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 103 | `SWIFT_OLD/Core/Agent/ToolRegistry+Power.swift` | 202 | `tool_registry_power` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 104 | `SWIFT_OLD/Core/Agent/ToolRegistry+Process.swift` | 357 | `tool_registry_process` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 105 | `SWIFT_OLD/Core/Agent/ToolRegistry+Recovery.swift` | 150 | `tool_registry_recovery` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 106 | `SWIFT_OLD/Core/Agent/ToolRegistry+Settings.swift` | 219 | `tool_registry_settings` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 107 | `SWIFT_OLD/Core/Agent/ToolRegistry+Share.swift` | 68 | `tool_registry_share` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 108 | `SWIFT_OLD/Core/Agent/ToolRegistry+Shell.swift` | 309 | `tool_registry_shell` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 109 | `SWIFT_OLD/Core/Agent/ToolRegistry+Shortcuts.swift` | 71 | `tool_registry_shortcuts` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 110 | `SWIFT_OLD/Core/Agent/ToolRegistry+Skills.swift` | 136 | `tool_registry_skills` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 111 | `SWIFT_OLD/Core/Agent/ToolRegistry+Spotlight.swift` | 210 | `tool_registry_spotlight` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 112 | `SWIFT_OLD/Core/Agent/ToolRegistry+UI.swift` | 455 | `tool_registry_ui` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 113 | `SWIFT_OLD/Core/Agent/ToolRegistry+Watch.swift` | 155 | `tool_registry_watch` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 114 | `SWIFT_OLD/Core/Agent/ToolRegistry+Web.swift` | 752 | `tool_registry_web` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 115 | `SWIFT_OLD/Core/Agent/ToolRegistry+Windows.swift` | 196 | `tool_registry_windows` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 116 | `SWIFT_OLD/Core/Agent/ToolRegistry+Workspace.swift` | 106 | `tool_registry_workspace` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 117 | `SWIFT_OLD/Core/Agent/ToolRegistry.swift` | 669 | `tool_registry` | `src-tauri/tests/tool_registry_test.rs (план)` |
| 118 | `SWIFT_OLD/Core/Agent/ToolSelector.swift` | 295 | `tool_selector` | `src-tauri/tests/tool_selector_test.rs (план)` |
| 119 | `SWIFT_OLD/Core/Agent/ToolTraceSummary.swift` | 58 | `tool_trace_summary` | `Tests/ToolTraceSummaryTests.swift` |
| 120 | `SWIFT_OLD/Core/Agent/ToolTruncation.swift` | 20 | `tool_truncation` | `src-tauri/tests/tool_truncation_test.rs (план)` |
| 121 | `SWIFT_OLD/Core/Agent/ToolUsageStats.swift` | 74 | `tool_usage_stats` | `src-tauri/tests/tool_usage_stats_test.rs (план)` |
| 122 | `SWIFT_OLD/Core/Agent/TruncationGuard.swift` | 41 | `truncation_guard` | `src-tauri/tests/truncation_guard_test.rs (план)` |
| 123 | `SWIFT_OLD/Core/Agent/TrustCheck.swift` | 574 | `trust_check` | `Tests/TrustCheckTests.swift` |
| 124 | `SWIFT_OLD/Core/Agent/Tuning.swift` | 74 | `tuning` | `src-tauri/tests/tuning_test.rs (план)` |
| 125 | `SWIFT_OLD/Core/Agent/UIActionJournal.swift` | 69 | `ui_action_journal` | `Tests/UIActionJournalTests.swift` |
| 126 | `SWIFT_OLD/Core/Agent/UntrustedContent.swift` | 55 | `untrusted_content` | `Tests/UntrustedContentTests.swift` |
| 127 | `SWIFT_OLD/Core/Agent/WiFiControl.swift` | 156 | `wi_fi_control` | `src-tauri/tests/wi_fi_control_test.rs (план)` |
| 128 | `SWIFT_OLD/Core/Agent/WindowActions.swift` | 62 | `window_actions` | `Tests/WindowActionsTests.swift` |
| 129 | `SWIFT_OLD/Core/Agent/WindowCapture.swift` | 59 | `window_capture` | `Tests/WindowCaptureTests.swift` |
| 130 | `SWIFT_OLD/Core/Agent/Zoom.swift` | 74 | `zoom` | `Tests/ZoomTests.swift` |
| 131 | `SWIFT_OLD/Core/App/AppPaths.swift` | 145 | `app_paths` | `src-tauri/tests/app_paths_test.rs (план)` |
| 132 | `SWIFT_OLD/Core/App/ConfigurationError.swift` | 30 | `configuration_error` | `src-tauri/tests/configuration_error_test.rs (план)` |
| 133 | `SWIFT_OLD/Core/App/Elapsed.swift` | 10 | `elapsed` | `src-tauri/tests/elapsed_test.rs (план)` |
| 134 | `SWIFT_OLD/Core/App/WorkspaceBookmarks.swift` | 135 | `workspace_bookmarks` | `src-tauri/tests/workspace_bookmarks_test.rs (план)` |
| 135 | `SWIFT_OLD/Core/Commands/CommandCatalog.swift` | 148 | `command_catalog` | `Tests/CommandCatalogTests.swift` |
| 136 | `SWIFT_OLD/Core/Commands/SlashCommandRouter.swift` | 519 | `slash_command_router` | `src-tauri/tests/slash_command_router_test.rs (план)` |
| 137 | `SWIFT_OLD/Core/Highlight/SyntaxHighlighter.swift` | 285 | `syntax_highlighter` | `Tests/SyntaxHighlighterTests.swift` |
| 138 | `SWIFT_OLD/Core/LLM/ProviderClient.swift` | 552 | `provider_client` | `Tests/ProviderClientTests.swift` |
| 139 | `SWIFT_OLD/Core/MCP/MCPClient.swift` | 464 | `mcp_client` | `Tests/MCPClientTests.swift` |
| 140 | `SWIFT_OLD/Core/Skills/ActiveSkillScope.swift` | 56 | `active_skill_scope` | `src-tauri/tests/active_skill_scope_test.rs (план)` |
| 141 | `SWIFT_OLD/Core/Skills/SkillImporter.swift` | 283 | `skill_importer` | `src-tauri/tests/skill_importer_test.rs (план)` |
| 142 | `SWIFT_OLD/Core/Skills/SkillLoader.swift` | 128 | `skill_loader` | `src-tauri/tests/skill_loader_test.rs (план)` |
| 143 | `SWIFT_OLD/Core/Skills/SkillManifest.swift` | 164 | `skill_manifest` | `src-tauri/tests/skill_manifest_test.rs (план)` |
| 144 | `SWIFT_OLD/Core/Style/StyleBlockBuilder.swift` | 193 | `style_block_builder` | `src-tauri/tests/style_block_builder_test.rs (план)` |
| 145 | `SWIFT_OLD/Core/Style/StyleCardExtractor.swift` | 119 | `style_card_extractor` | `src-tauri/tests/style_card_extractor_test.rs (план)` |
| 146 | `SWIFT_OLD/Core/Style/StyleProfile.swift` | 349 | `style_profile` | `src-tauri/tests/style_profile_test.rs (план)` |
| 147 | `SWIFT_OLD/Core/Style/StyleStore.swift` | 147 | `style_store` | `src-tauri/tests/style_store_test.rs (план)` |
| 148 | `SWIFT_OLD/Core/Theme/AppFont.swift` | 105 | `app_font` | `src-tauri/tests/app_font_test.rs (план)` |
| 149 | `SWIFT_OLD/Core/Theme/AppSettings.swift` | 80 | `app_settings` | `src-tauri/tests/app_settings_test.rs (план)` |
| 150 | `SWIFT_OLD/Core/Theme/DesignTokens.swift` | 95 | `design_tokens` | `src-tauri/tests/design_tokens_test.rs (план)` |
| 151 | `SWIFT_OLD/Core/Theme/Theme.swift` | 152 | `theme` | `src-tauri/tests/theme_test.rs (план)` |
| 152 | `SWIFT_OLD/Models/ChatMessage.swift` | 512 | `chat_message` | `src-tauri/tests/chat_message_test.rs (план)` |
| 153 | `SWIFT_OLD/Models/ChatStore+Compaction.swift` | 798 | `chat_store_compaction` | `src-tauri/tests/chat_store_test.rs (план)` |
| 154 | `SWIFT_OLD/Models/ChatStore+Streaming.swift` | 134 | `chat_store_streaming` | `src-tauri/tests/chat_store_test.rs (план)` |
| 155 | `SWIFT_OLD/Models/ChatStore.swift` | 2235 | `chat_store` | `src-tauri/tests/chat_store_test.rs (план)` |
| 156 | `SWIFT_OLD/Models/KnowledgeObservation.swift` | 79 | `knowledge_observation` | `Tests/KnowledgeObservationTests.swift` |
| 157 | `SWIFT_OLD/Models/MemoryReceipt.swift` | 14 | `memory_receipt` | `Tests/MemoryReceiptTests.swift` |
| 158 | `SWIFT_OLD/Models/MemoryRetrieval.swift` | 35 | `memory_retrieval` | `src-tauri/tests/memory_retrieval_test.rs (план)` |
| 159 | `SWIFT_OLD/Models/MemoryVisibility.swift` | 75 | `memory_visibility` | `src-tauri/tests/memory_visibility_test.rs (план)` |
| 160 | `SWIFT_OLD/Models/ProviderCapabilities.swift` | 31 | `provider_capabilities` | `src-tauri/tests/provider_capabilities_test.rs (план)` |
| 161 | `SWIFT_OLD/Models/StorageModels.swift` | 227 | `storage_models` | `src-tauri/tests/storage_models_test.rs (план)` |
| 162 | `SWIFT_OLD/Models/TaskCriterion.swift` | 20 | `task_criterion` | `src-tauri/tests/task_criterion_test.rs (план)` |
| 163 | `SWIFT_OLD/Services/AppServices.swift` | 256 | `app_services` | `src-tauri/tests/app_services_test.rs (план)` |
| 164 | `SWIFT_OLD/Services/ArtifactStore.swift` | 174 | `artifact_store` | `Tests/ArtifactStoreTests.swift` |
| 165 | `SWIFT_OLD/Services/BackgroundProcessService.swift` | 221 | `background_process_service` | `src-tauri/tests/background_process_service_test.rs (план)` |
| 166 | `SWIFT_OLD/Services/BackupService.swift` | 398 | `backup_service` | `src-tauri/tests/backup_service_test.rs (план)` |
| 167 | `SWIFT_OLD/Services/CapabilityProbe.swift` | 57 | `capability_probe` | `src-tauri/tests/capability_probe_test.rs (план)` |
| 168 | `SWIFT_OLD/Services/ChatHistoryService.swift` | 442 | `chat_history_service` | `src-tauri/tests/chat_history_service_test.rs (план)` |
| 169 | `SWIFT_OLD/Services/DiagnosticsService.swift` | 165 | `diagnostics_service` | `src-tauri/tests/diagnostics_service_test.rs (план)` |
| 170 | `SWIFT_OLD/Services/EmbeddingModelInstaller.swift` | 280 | `embedding_model_installer` | `src-tauri/tests/embedding_model_installer_test.rs (план)` |
| 171 | `SWIFT_OLD/Services/EmbeddingsService.swift` | 391 | `embeddings_service` | `src-tauri/tests/embeddings_service_test.rs (план)` |
| 172 | `SWIFT_OLD/Services/ExtractionJobs.swift` | 127 | `extraction_jobs` | `Tests/ExtractionJobsTests.swift` |
| 173 | `SWIFT_OLD/Services/FileSafetyService.swift` | 224 | `file_safety_service` | `src-tauri/tests/file_safety_service_test.rs (план)` |
| 174 | `SWIFT_OLD/Services/KnowledgeStore.swift` | 100 | `knowledge_store` | `src-tauri/tests/knowledge_store_test.rs (план)` |
| 175 | `SWIFT_OLD/Services/MCPService.swift` | 140 | `mcp_service` | `src-tauri/tests/mcp_service_test.rs (план)` |
| 176 | `SWIFT_OLD/Services/MemoryFactWriter.swift` | 67 | `memory_fact_writer` | `Tests/MemoryFactWriterTests.swift` |
| 177 | `SWIFT_OLD/Services/MemoryIndexer.swift` | 48 | `memory_indexer` | `Tests/MemoryIndexerTests.swift` |
| 178 | `SWIFT_OLD/Services/MemoryQuality.swift` | 90 | `memory_quality` | `Tests/MemoryQualityTests.swift` |
| 179 | `SWIFT_OLD/Services/MemoryRanker.swift` | 88 | `memory_ranker` | `Tests/MemoryRankerTests.swift` |
| 180 | `SWIFT_OLD/Services/MemoryReporter.swift` | 86 | `memory_reporter` | `Tests/MemoryReporterTests.swift` |
| 181 | `SWIFT_OLD/Services/MemoryService.swift` | 1713 | `memory_service` | `src-tauri/tests/memory_service_test.rs (план)` |
| 182 | `SWIFT_OLD/Services/ProviderDirectory.swift` | 69 | `provider_directory` | `src-tauri/tests/provider_directory_test.rs (план)` |
| 183 | `SWIFT_OLD/Services/ProvidersService.swift` | 241 | `providers_service` | `src-tauri/tests/providers_service_test.rs (план)` |
| 184 | `SWIFT_OLD/Services/SchedulerService.swift` | 360 | `scheduler_service` | `src-tauri/tests/scheduler_service_test.rs (план)` |
| 185 | `SWIFT_OLD/Services/SecretsService.swift` | 97 | `secrets_service` | `src-tauri/tests/secrets_service_test.rs (план)` |
| 186 | `SWIFT_OLD/Services/SkillsService.swift` | 328 | `skills_service` | `src-tauri/tests/skills_service_test.rs (план)` |
| 187 | `SWIFT_OLD/Services/TaskStore.swift` | 299 | `task_store` | `src-tauri/tests/task_store_test.rs (план)` |
| 188 | `SWIFT_OLD/Services/TodoStore.swift` | 260 | `todo_store` | `Tests/TodoStoreTests.swift` |
| 189 | `SWIFT_OLD/Services/UsageService.swift` | 262 | `usage_service` | `src-tauri/tests/usage_service_test.rs (план)` |
| 190 | `SWIFT_OLD/Services/WorkspaceIndexer.swift` | 502 | `workspace_indexer` | `src-tauri/tests/workspace_indexer_test.rs (план)` |
| 191 | `SWIFT_OLD/Storage/AppDatabase.swift` | 1060 | `app_database` | `src-tauri/tests/app_database_test.rs (план)` |
| 192 | `SWIFT_OLD/Storage/AppStateStore.swift` | 23 | `app_state_store` | `src-tauri/tests/app_state_store_test.rs (план)` |
| 193 | `SWIFT_OLD/UI/Chat/CodeBlockView.swift` | 91 | `code_block_view` | `src-tauri/tests/code_block_view_test.rs (план)` |
| 194 | `SWIFT_OLD/UI/Chat/CommandPalette.swift` | 65 | `command_palette` | `src-tauri/tests/command_palette_test.rs (план)` |
| 195 | `SWIFT_OLD/UI/Chat/CommandPaletteOverlay.swift` | 176 | `command_palette_overlay` | `src-tauri/tests/command_palette_overlay_test.rs (план)` |
| 196 | `SWIFT_OLD/UI/Chat/ComposerView.swift` | 570 | `composer_view` | `src-tauri/tests/composer_view_test.rs (план)` |
| 197 | `SWIFT_OLD/UI/Chat/FramePainter.swift` | 71 | `frame_painter` | `src-tauri/tests/frame_painter_test.rs (план)` |
| 198 | `SWIFT_OLD/UI/Chat/LiveResize.swift` | 89 | `live_resize` | `src-tauri/tests/live_resize_test.rs (план)` |
| 199 | `SWIFT_OLD/UI/Chat/MarkdownView.swift` | 454 | `markdown_view` | `src-tauri/tests/markdown_view_test.rs (план)` |
| 200 | `SWIFT_OLD/UI/Chat/MessageRow.swift` | 643 | `message_row` | `src-tauri/tests/message_row_test.rs (план)` |
| 201 | `SWIFT_OLD/UI/Chat/StatusSpinner.swift` | 47 | `status_spinner` | `src-tauri/tests/status_spinner_test.rs (план)` |
| 202 | `SWIFT_OLD/UI/Chat/TranscriptSearch.swift` | 202 | `transcript_search` | `Tests/TranscriptSearchTests.swift` |
| 203 | `SWIFT_OLD/UI/Chat/TranscriptView.swift` | 265 | `transcript_view` | `src-tauri/tests/transcript_view_test.rs (план)` |
| 204 | `SWIFT_OLD/UI/Memory/MemoryInspectorView.swift` | 222 | `memory_inspector_view` | `src-tauri/tests/memory_inspector_view_test.rs (план)` |
| 205 | `SWIFT_OLD/UI/Onboarding/OnboardingView.swift` | 127 | `onboarding_view` | `src-tauri/tests/onboarding_view_test.rs (план)` |
| 206 | `SWIFT_OLD/UI/Settings/DataSettingsView.swift` | 202 | `data_settings_view` | `src-tauri/tests/data_settings_view_test.rs (план)` |
| 207 | `SWIFT_OLD/UI/Settings/ProvidersSettingsView.swift` | 831 | `providers_settings_view` | `src-tauri/tests/providers_settings_view_test.rs (план)` |
| 208 | `SWIFT_OLD/UI/Settings/SettingsView.swift` | 121 | `settings_view` | `src-tauri/tests/settings_view_test.rs (план)` |
| 209 | `SWIFT_OLD/UI/Settings/StyleSettingsView.swift` | 101 | `style_settings_view` | `src-tauri/tests/style_settings_view_test.rs (план)` |

<!-- MAPPING:END -->
