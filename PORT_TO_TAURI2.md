# PORT_TO_TAURI2.md — техзадание: портировать HARNES-S на Tauri 2

**Задача:** переписать HARNES-S (нативное macOS-приложение на Swift 6, ~44 000 строк)
на **Tauri 2** — Rust-ядро + web-интерфейс — **один в один**, без сокращения
функциональности. Портируется всё: память, история, инструменты, провайдеры,
планировщик, скиллы, MCP, стиль, настройки, внешний вид.

**Цель порта — не потом, а сразу:** тот же агент, та же база, тот же набор
инструментов, тот же интерфейс. Сначала порт живёт на этом маке рядом со Swift-версией
и читает ту же `~/HARNES_S_DATA`. Потом той же кодовой базой ставим его на Linux
(LOQ 15IRX10, Ubuntu 26.04 или Omarchy) — поэтому с самого начала ничего
macOS-специфичного не должно утекать в общее место: системные умения лежат за
трейтом/интерфейсом платформы, как описано в разделе 8.

Дата: 26.12.2026. Исполнитель: OpenCode. Заказчик: Миха.

---

## 0. Правила, которые важнее скорости

1. **Ничего не выпускать в Swift-версии.** Работать только в новом дереве `tauri/`
   этого репозитория (или в новом репозитории — но тогда явно скажи об этом).
   Каталоги `App/`, `Core/`, `UI/`, `Services/`, `Storage/`, `Models/`, `Tests/`,
   `Resources/`, `project.yml`, `Harness.xcodeproj` — **не трогать вообще**.
   `git status` по Swift-части должен остаться чистым.
2. **Ничего не менять в живых данных.** `~/HARNES_S_DATA` — боевая папка работающего
   агента: 1 053 записи памяти, 49 057 сообщений, 30 секретов.
   Для разработки брать **копию**: `HARNESS_DATA_DIR` (переменная окружения) или свой
   путь в `config`. Проверка «порт читает базу» делается на **копии** `harness.db`.
   Запись в боевую `~/HARNES_S_DATA/database/harness.db` — только если пользователь
   сам запустил порт и сам попросил.
3. **Никаких «упрощений».** Нельзя «для начала» оставить 30 инструментов из 88,
   выкинуть FTS, выкинуть компрессию контекста, гранты,
   operation ledger или аудит. Порт либо полный, либо это не порт.
4. **Схема базы — не менять.** 45 миграций, 39 таблиц, триггеры, FTS5 —
   существующий формат файла должен открываться обоими приложениями без миграции.
   Порт — читатель/писатель того же формата. Новые поля, если понадобятся, только
   добавляющие и отдельной миграцией v46+ (и она несовместима с Swift-версией —
   а значит нужно **согласование с Михой**, по умолчанию не делать).
5. **Секреты не печатать.** Токены, ключи провайдеров, `secrets` из базы — в логи,
   диффы и чат не выводить. В этой базе 30 секретов, среди них `github`, пароли SSH.
6. **Коммиты по-русски**, повелительным наклонением, без точки в конце:
   `Добавить Rust-ядро хранения`. Пуш — **только по слову Михи**.
7. **Не добавлять новых внешних зависимостей и сетевых вызовов сверх тех, что уже
   есть.** Никакой телеметрии, аналитики, автообновлений из интернета.

---

## 1. Что уже есть: инвентарь на 26.12.2026

### 1.1 Исходники

```
репозиторий:  ~/Documents/hdd_camouf_ru/MY_PET_PROJECTS/S-Projects/S-Harnes-S/
remote:       https://github.com/mibazarow/harnes-s-macos.git  (ветка master)
последний:    22ca22b 2026-12-24 «Чинить запросы к провайдеру и показывать список моделей»
версия:       1.14.1 (CURRENT_PROJECT_VERSION 121), bundle id app.project-s.swift
```

Состав (строк Swift, без тестов):

| Каталог | Файлов | Строк | Что внутри |
|---|---:|---:|---|
| `Core/Agent` | 125 | 22 133 | агентный цикл, 88 инструментов, память, компрессия, гранты, аудит |
| `Core/LLM` | 1 | 552 | `ProviderClient`: SSE-стриминг, ретраи, выбор модели |
| `Core/App` | 4 | 318 | пути данных, рабочая папка, ошибки |
| `Core/Skills` | 4 | 630 | загрузка/импорт скиллов, активный скоуп |
| `Core/Commands` | 2 | 666 | каталог слэш-команд, роутер |
| `Core/Style` | 4 | 804 | профиль стиля речи («СТИЛЬ»-блок) |
| `Core/Theme` | 4 | 432 | токены дизайна, шрифты, настройки |
| `Core/Highlight` | 1 | 285 | подсветка кода |
| `Core/MCP` | 1 | 464 | MCP-клиент (stdio) |
| `Services` | 28 | 7 480 | память, эмбеддинги, история, MCP, секреты, планировщик, бэкапы… |
| `Storage` | 2 | 1 083 | `AppDatabase`: 45 миграций GRDB, FTS, триггеры |
| `Models` | 11 | 4 160 | `ChatStore` (2 235 строк!), стриминг, компрессия, сообщения |
| `UI` | 17 | 4 277 | чат, настройки, инспектор памяти, онбординг |
| `App` | 5 | 1 097 | точка входа, меню, окно, горячие клавиши |
| **всего** | **209** | **44 381** | |
| `Tests` | 171 | 21 507 | 1 287 тестов (~1 261 проходит) |

Зависимости Swift-версии (все четыре надо переосмыслить, см. раздел 6):
`swift-markdown`, `GRDB.swift` 7.x, `swift-transformers` (Tokenizers),
`onnxruntime` (вендоренный xcframework, `vendor/onnxruntime`, arm64-only).

### 1.2 Данные

```
~/HARNES_S_DATA/                        29 ГБ всего
  database/harness.db                   231 МБ, SQLite, WAL, page_size 4096
  database/harness.db-shm / -wal        рабочие
  database/youtube_oauth.json           refresh-токен (600)
  models/embeddinggemma-2               330 МБ — ONNX-модель эмбеддингов (768)
  models/z-image-nsfw-mflux4            5.5 ГБ — картинки (MLX, только мак)
  models/z-image-nsfw                   19 ГБ  — картинки (MLX, только мак)
  artifacts/                            48 МБ, 278 файлов (большие выводы тулов)
  versions/                             18 МБ, 1 502 снапшота файлов
  backups/                              2.2 ГБ
  browser-profile/                      1.1 ГБ — Chromium-профиль (HarnessBrowser)
  config/mcp.json                       MCP-серверы (bxmcp, scrapling)
  config/skills/                        35 скиллов, markdown
  config/workspaces.json                текущая рабочая папка
  workspace/                            папка по умолчанию для тулов
  logs/, trash/, scripts/, bin/, notes/
```

Содержимое базы (на 26.12.2026):

| Таблица | Строк | Назначение |
|---|---:|---|
| `messages` | 49 057 | вся история чата, с ролями, размышлениями, тулами |
| `messages_fts` | 49 057 | FTS5 по сообщениям (поиск по истории) |
| `memory` | 1 053 | факты, предпочтения, уроки, решения; `pinned`, `archived`, `supersedes_id`, `merged_into`, `valid_to`, `trust`, `quote` |
| `memory_fts` | 1 053 | FTS5 по памяти, `unicode61 remove_diacritics 2` |
| `embeddings` | 1 051 | векторы 768-мерные, `float32` BLOB, `embeddinggemma-2` |
| `operations` | 24 000 | журнал мутирующих действий (claim до выполнения) |
| `actions` | 48 000 | аудит каждого шага агента (тул, аргументы, токены, стоимость) |
| `tasks` | 1 060 | карточка текущей задачи с критериями |
| `file_versions` | 1 502 | снапшоты перед правкой |
| `artifact_chunks` | 1 984 | чанки больших артефактов (поиск по содержимому) |
| `artifacts` | 279 | адресуемые вложения/выводы |
| `secrets` | 30 | алиас → значение (600, локально) |
| `schedules` | 7 | расписания (2 активных: отчёт памяти 1440 мин, уборка 2880) |
| `providers` | 3 | LOCAL LLM SERVER, DeepOriginal, DeepPlusVibe; default — DeepPlusVibe `deepseek-v4.1-flash-1214`, окно 450 000 |
| `memory_events` | 36 075 | журнал событий памяти |
| `memory_links` | 434 | связи между записями |
| `memory_tombstones` | 210 | удалённое (чтобы не воскрешать) |
| `app_state` | 23 | key/value: checkpoint компрессии, версия эмбеддингов, калибровки токенов, статистика |
| `todos`, `grants`, `trash`, `chat_state`, `extraction_jobs`, `entities`, `entity_aliases`, `knowledge_observations`, `indexed_files`, `schedule_occurrences`, `chat_state` | — | всё в схеме, часть пустая |

**Триггеры, которые нельзя потерять:** `memory_ai/ad/au` (FTS синхронизация),
`embeddings_version_insert/update/delete` (инкремент `app_state['embeddings.version']`).
**FTS-таблицы:** `memory_fts`, `messages_fts` (+ их `_data/_idx/_docsize/_config`).

### 1.3 Инструменты — 88 штук, все обязательны

Три уровня видимости (`exposure`), это часть поведения, а не украшение:

- **core (14)** — всегда в промпте: `fs_list`, `fs_read`, `fs_write`, `edit_file`,
  `todowrite`, `todo_read`, `fs_grep`, `bash`, `memory_add`, `history_search`,
  `memory_forget`, `memory_list`, `memory_search`, `tool_load`.
- **normal (10)** — тоже всегда, но не «ядро»: `fs_copy`, `fs_move`, `fs_mkdir`,
  `apply_patch`, `read_many`, `git_commit`, `git_status`, `git_diff`,
  `artifact_read`, `memory_feedback`.
- **deferred (64)** — в промпт не попадают, пока модель не вызовет `tool_load`
  с их именем: `project_overview`, `search_code`, `git_stash`, `fs_tree`,
  `trash_paths`, `undo_list`, `restore_trashed`, `file_versions`,
  `restore_version`, `windows`, `shortcut`, `app_script`, `ui`, `permissions`,
  `mouse`, `files`, `apps`, `notify`, `clipboard`, `keyboard`, `macro`, `system`,
  `process`, `display`, `power`, `network`, `watch`, `spotlight`, `activity`,
  `skill_learn`, `observe`, `share`, `contacts`, `calendar`, `settings`, `launchd`,
  `workspace`, `git`, `git_log`, `fs_glob`, `webfetch`, `websearch`, `browser`,
  `screenshot`, `ocr`, `doc_read`, `doc_write`, `app_logs`, `image_read`,
  `index_workspace`, `schedule_add`, `schedule_list`, `schedule_remove`,
  `knowledge_lookup`, `memory_stats`, `secret_save`, `secret_get`, `secret_search`,
  `skill_list`, `skill_read`, `skill_install`, `skill_remove`, `mcp_list`,
  `mcp_tools`.

Полный JSON-схемы аргументов и описания — единственный источник истины:
`Core/Agent/ToolDefinitions.swift` (1 063 строки). Реализации: `ToolRegistry.swift`
(диспетчер, 669 строк) + 36 файлов `ToolRegistry+*.swift`. Портируются **и схемы, и
описания, и семантика** — дословно, включая тексты ошибок и подсказки об обрезке.

Отдельно: `UntrustedContent` оборачивает результаты `webfetch`, `websearch`, `browser`,
`ocr`, `doc_read`, `shortcut`, `skill_read` и всех `mcp__*` в
`<untrusted_tool_result …>…</untrusted_tool_result>` с нейтрализацией тегов.
`TruncationGuard` подписывает обрезанное `СЛУЖЕБНАЯ ПОМЕТКА`. Оба механизма
переносятся как есть.

---

## 2. Архитектура Swift-версии: что портируем

Слои (сверху вниз), каждый переносится в свой Rust-модуль/папку:

```
App/HarnessApp.swift        окно, меню «Агент», горячие клавиши  → tauri.conf.json + src-tauri/src/window
App/RootView.swift          компоновка: чат + настройки + онбординг
UI/Chat/*                   транскрипт, композер, палитра ⌘K, поиск, подсветка
UI/Settings/*               провайдеры (831 строка!), данные, стиль
UI/Memory/*                 инспектор памяти
UI/Onboarding/*             первый запуск
Models/ChatStore.swift      СОСТОЯНИЕ ЧАТА и его логика (2 235 строк) — самое сложное место
Models/ChatStore+Streaming  приём дельт, размышлений, тул-вызовов
Models/ChatStore+Compaction сжатие истории, чекпоинты
Core/Agent/AgentLoop.swift  цикл «модель → тул → результат → модель»
Core/Agent/ContextComposer  бюджет окна, оценка токенов, сборка запроса
Core/LLM/ProviderClient     HTTP + SSE + ретраи + ретраи модели
Services/*                  память, эмбеддинги, история, MCP, секреты, планировщик
Storage/AppDatabase         схема и миграции
```

### 2.1 Агентный цикл (`Core/Agent/AgentLoop.swift`, 428 строк)

- `maxSteps: Int? = 300` (запасной потолок, не детектор циклов).
- `LoopGuard(maxIdenticalIterations: 8, window: 24, maxPeriod: 5, maxThrashSteps: 20)` —
  сравнивает не только вызовы, но и прогресс результата.
- `runOutputBudget: Int = 160_000` символов на прогон: старые выводы тулов
  заменяются заглушками, а не выбрасываются.
- `cacheKey` для стабильности префикса у провайдера.
- События (`Event`): `stepStarted(Int)`, `delta(String)`, `reasoning(String)`,
  `toolStarted(name:summary:)`, `toolFinished(callID:name:arguments:summary:output:isError:imagePath:)`,
  `usage(promptTokens:completionTokens:cacheHit:cacheMiss:)`, `truncated(reason:)`,
  `completed`. **Портируются один в один**: это контракт между ядром и UI.
- `ChatStore` собирает системный промпт: `buildSystemPrompt` = `Prompts.system` +
  блок «Project instructions» (AGENTS.md-цепочка, `PromptBlockBudget`) +
  блок «Skills» (индекс скиллов по последнему вопросу) + память
  (`MemoryService.forPrompt(visibility:)`) + хвост по текущему вопросу
  (`promptMemoryQueryBlock`). Плюс `StyleBlockBuilder` (блок «СТИЛЬ») — см. 2.4.

### 2.2 Бюджет окна (`Core/Agent/ContextComposer.swift`, 353 строки)

- `TokenEstimator`: не «символы/3», а взвешенная оценка по классам символов:
  `asciiWord 3.6`, `whitespace 4.0`, `punctuation 2.8`, `nonASCII 2.1`
  (русский дороже английского). Округление вверх.
- `WindowBudget { window, outputReserve, usable, thresholdTokens, targetTokens }`.
- `ContextUsage.percent` — то, что показывает композер.
- Порог авто-компрессии в настройках: `compactionThresholdPercent = 85`.
- `CompactionService` (442 строки): чекпоинт в `app_state['compaction.checkpoint']`
  (`{"summary","covered","createdAt","summarized_up_to"}`), граница по id
  последнего свёрнутого сообщения; `chat_state.summarized_up_to` дублируется.
- `PromptPrefix.hash(system:tools:)` — хэш префикса для кэша провайдера.
- `TokenCalibration`: измеренное число токенов → калибровка оценки
  (`token.calibration.<providerID>.<model>` в `app_state`).

### 2.3 История (`Models/ChatStore+Streaming.swift`, `Services/ChatHistoryService.swift`)

- `messages`: id, role, text, reasoning, tool_calls, tool_call_id, warning,
  client_id (уникальный, для дедупликации), created_at.
- Стриминг: один `stepStarted` → все дельты этого шага → `toolStarted/toolFinished`
  → следующий шаг. Размышления (reasoning) — отдельным полем.
- `TranscriptSearch` — поиск по видимому транскрипту (⌘F, ⌘G, ⌘⇧G).

### 2.4 Стиль речи (`Core/Style/*`, 804 строки)

- `StyleProfile`: `{lastMessageAt, profanityEnabled, mode, …}` лежит в
  `app_state['style.profile']`. У Михи `profanityEnabled: true`.
- `StyleCardExtractor` вытаскивает карточку стиля из сообщений,
  `StyleBlockBuilder` рендерит блок с заголовком
  `СТИЛЬ (только форма; факты и безопасность выше):`.
- Блок дописывается в системный промпт (см. `Prompts.system`, последний абзац).

### 2.5 Память (`Services/MemoryService.swift` — 1 713 строк!)

Самая большая часть. Что внутри (порядок важен):

- запись с дедупликацией по `content_hash` (SHA-256);
- `supersedes_id` — замена старой записи новой (старая остаётся читаемой);
- `merged_into` — консолидация нескольких записей;
- `memory_tombstones` — удалённое не воскрешает (сравнение с `text_hash`);
- `pinned` — закреплённые, `critical` — ранжируются выше;
- `MemoryClaim` / `MemoryContradiction` — противоречия, `memory_feedback`
  (verdict: correct/incorrect/stale, при incorrect — текст замены);
- `MemoryFreshness`, `MemoryUsageCounter` (`hits`, `last_used_at`),
  `MemoryProvenance` (quote, quote_message_id, quote_verified),
  `valid_from`/`valid_to`/`observed_at` (временные факты);
- `area`: fact | preferences | people | routines | lessons | decision | about;
  `kind`: fact | decision | preference | pattern | lesson;
  `trust`: verified | unverified; `scope`: user | project;
- `FactExtraction` + `extraction_jobs` — вытаскивание фактов из истории;
- `MemoryIndexer` — эмбеддинги (`ref_kind = 'memory'`), `HybridSearch`
  (`HybridFusion.fuse`, `Mode`, `Outcome`: семантика + FTS + ранжирование);
- `MemoryReporter` — ежедневный отчёт (по расписанию 1440 мин).

Тесты памяти и ранжирования — 30+ файлов в `Tests/`. Их сценарии — готовое ТЗ для
Rust-тестов: переносить поведение, а не «похожую» логику.

### 2.6 Эмбеддинги (`Services/EmbeddingsService.swift`, 24 КБ; `Core/Agent/LocalEmbedder.swift`)

- Один бэкенд: **EmbeddingGemma 2** (ONNX, `model_quantized.onnx` +
  `model_quantized.onnx_data` + `tokenizer.json`), 768 измерений, L2-нормировка,
  `maxSequenceLength 512`, батч 8, `Accelerate`.
- В Rust: `ort` (ONNX Runtime) + `tokenizers` (HuggingFace) — та же модель,
  те же 768 измерений, тот же `max_sequence_length`.
- Векторы хранятся как `float32` BLOB (длина 3 072 байта), `model = 'embeddinggemma-2'`.
- `embeddings.version` (в `app_state`) — инкрементится триггерами, по нему
  инвалидируется кэш `VectorTable` (верхний предел 40 000 × 768 × 4 Б).
- `HybridSearch.Mode`: семантика, FTS, обе (`Outcome`), с `limit = 10`.
- `EmbeddingModelInstaller` — докачка модели при первом запуске (папка
  `models/embeddinggemma-2` в данных).

### 2.7 Провайдеры (`Core/LLM/ProviderClient.swift`, `Services/ProvidersService.swift`)

- `providers`: `kind` = `openai_compatible`, `base_url`, `auth_kind` (bearer),
  `api_key`, `models_json`, `default_model`, `cheap_model`, `subagent_model`,
  `embed_model`, `headers_json`, `context_window`, `input_price`, `output_price`,
  `enabled`, `is_default` (уникальный индекс на `1`), `health`, `last_check_at`,
  `reasoning_level` (off), `temperature` (0.2), `capabilities_json`.
- Живые (26.12.2026): `LOCAL LLM SERVER` → `http://192.168.1.122:8080/v1`,
  `DeepOriginal` → `https://api.deepseek.com/v1/`, `DeepPlusVibe` →
  `https://plusvibeapi.ru/v1` (по умолчанию, модель `deepseek-v4.1-flash-1214`).
- `ProviderClient.stream`: POST `{base}/chat/completions`, `"stream": true`,
  `Accept: text/event-stream`, SSE `data: {…}`, `choices[0].delta`,
  `reasoning_content` → событие `reasoning`, `tool_calls` → `toolStarted`,
  `usage` → `usage`. Ретраи до первого стримнутого байта; после — нельзя
  (модель уже сказала часть ответа). Таймаут, чтение ошибки, разбор
  `choices[0].finish_reason`.
- `SamplingOptions { temperature, presencePenalty 0.2, frequencyPenalty 0.15, maxTokens }`.
- `ModelSelection`: ключ `selectedMainModel` в `UserDefaults`, значение —
  `providerID + "\u{1F}" + model`. У Михи выбран
  `C2C811A7-… \u{1F} deepseek-v4.1-flash-1214`.
- `ProviderCapabilities` — `supportsTools(model:)` (если не подтверждено — тулы не
  передавать), `contextWindow`, reasoning.
- `ProviderDirectory` — выбор модели «в кружок» и подмодели (subagent).

### 2.8 Прочее, что тоже обязательно

- `SecretsService` (`secrets`: alias → value, поиск `secret_search`, маска при `secret_get`).
- `SchedulerService` (`schedules`, `schedule_occurrences`; типы: повтор каждые N
  минут и одноразовые; `schedule_add/list/remove`).
- `SkillsService` (`config/skills/*/SKILL.md`, `skill_list/read/install/remove`,
  активный скоуп `ActiveSkillScope`; 5 встроенных в `Resources/skills/builtin`:
  coding, memory, passwords, self-config, web-browser).
- `MCPService`/`MCPClient` (`config/mcp.json`: серверы `bxmcp` (npx mcp-remote →
  http://127.0.0.1:3100), `scrapling` (python venv); `mcp_list`, `mcp_tools`,
  вызов `mcp__<server>__<tool>`; `exposure: deferred`).
- `GrantStore`, `ApprovalCenter`, `OperationLedger`, `ActionJournal`,
  `IrreversibleGuard`, `DryRun`, `HumanTakeover` — безопасность и аудит.
- `BackupService` (`backups/`), `ArtifactStore` (`artifacts/`, `artifact_chunks`,
  `artifact_read`), `KnowledgeStore` (`knowledge_observations`, `knowledge_lookup`),
  `TaskStore`/`TodoStore` (`tasks`, `todos`), `UsageService` (`usage.*` в `app_state`),
  `FileSafetyService` + `file_versions`, `WorkspaceIndexer` (`indexed_files`),
  `ExtractionJobs`, `CompactionLog`, `EnvironmentCheck`, `CapabilityProbe`.
- Слэш-команды (`CommandCatalog`): `/checkpoint /clear /compact /help /mcp /memory
  /remember /search /secret /skill /skills /stats` + палитра ⌘K.

### 2.9 Внешний вид — «один в один»

- Тема одна: светлая **«Пузыри»** (`design/chat-stand.html` — эталонный макет,
  открывается в браузере офлайн; `design/shots/*.png` — снимки).
- Метрики (`Core/Theme/DesignTokens.swift`): отступы 4/8/12/16/24/40, радиусы
  control 6 / panel 10 / small 4 / medium 8; пузыри: radius 14, хвост 4,
  padding 11/14, gap 14, ответ — `100% − 50pt`, пузырь пользователя ≤ 86%.
- Шрифт по умолчанию: **Nordwand Mono** (`Resources/Fonts/*.ttf`, 6 начертаний),
  размер 14.
- Окно `defaultSize 980×680`, тулбар системный, меню «Агент»:
  «Память…» (⌘⇧M), «Остановить» (Esc), «Режим плана» (⌘⇧P), «Очистить план»,
  «Очистить вид» (⌘⇧K), «Найти в чате» (⌘F), следующее (⌘G), предыдущее (⌘⇧G),
  «Палитра команд» (⌘K). Настройки — отдельное окно.
- Блоки кода: подсветка (`SyntaxHighlighter`), копирование, моно 12.
- Строка роли/времени у сообщений **не выводится**. Сайдбара с чатами **нет**:
  один чат. Тёмной темы нет.
- Композер: прямоугольник `radius 10` (не капсула), чипы модели/контекста/плана,
  подсказки слэш-команд над полем.
- Онбординг — при `UserDefaults` `onboarding.completed = 0` (у Михи `1`).

---

## 3. Целевое дерево (Tauri 2)

```
tauri/
  package.json                (pnpm)
  src/                        фронтенд: обычный TS + тот же CSS-макет
    chat/                     Transcript, MessageRow, Composer, Palette, Search
    settings/                 Providers, Data, Style
    memory/                   инспектор
    onboarding/
    ui/                       токены темы, шрифты
  src-tauri/
    Cargo.toml
    tauri.conf.json
    capabilities/default.json
    icons/
    src/
      main.rs                 точка входа, регистрация команд
      window.rs               окно, меню, горячие клавиши
      commands/               tauri::command обёртки (только транспорт!)
      storage/                блокировка базы, миграции, WAL, FTS-запросы
      models/                 сообщения, чат-стория, провайдеры, память
      agent/                  AgentLoop, ContextComposer, Compaction, LoopGuard
      llm/                    ProviderClient (SSE-стрим, ретраи)
      tools/                  88 инструментов: схемы + реализации
      platform/               ТРЕЙТ PlatformOps (см. раздел 8)
        macos/                AX, ScreenCaptureKit, AppleScript, Vision, …
        linux/                AT-SPI, PipeWire/portal, xdotool, Tesseract, …
      services/               memory, embeddings, secrets, scheduler, skills, mcp
      ffi/                    вызовы системных фреймворков (objc2 / dbus / …)
  tests/                      интеграционные тесты ядра (Rust)
```

Всё, что не мост к системе, пишется **сразу платформонезависимым** — это главное
требование, ради которого порт и затевается.

---

## 4. Порядок работы (фазы)

Каждая фаза заканчивается **зелёными тестами** и коротким отчётом Михе.
Не переходить к следующей, не закрыв предыдущую. Пуш — только по слову Михи.

### Фаза 0. Каркас (полдня)

- `pnpm create tauri-app` (шаблон vanilla-ts или svelte — что проще, без лишних
  зависимостей), Tauri 2.x, Rust edition 2021+.
- Проверить: `pnpm tauri dev` открывает окно, `cargo tauri build` собирает бандл.
- Прочитать и **зафиксировать в `tauri/NOTES.md`** соответствие «Swift-файл →
  Rust-модуль → тест» (таблица из 209 строк, генерируется скриптом — скрипт
  тоже положить в `tauri/scripts/`).

### Фаза 1. Хранилище (ядро, без UI)

- `rusqlite` (bundled) или `sqlx`; WAL, `page_size 4096`, `foreign_keys`, busy-timeout.
- Создать копию базы: `cp ~/HARNES_S_DATA/database/harness.db* /tmp/harness-port/`
  (и всё дальнейшее гонять на копии).
- **Прочитать существующую базу без записи** в неё: 39 таблиц, 45 миграций (список
  — в `Storage/AppDatabase.swift`, имена v1…v45), 3 триггера, 2 FTS-таблицы.
- Новый код на пустой базе должен создавать **ту же схему байт-в-байт по
  `sqlite_master`** (сравнение: `sqlite3 file .schema | shasum`). Это главный
  тест фазы 1: схема Swift-версии == схема Rust-версии.
- Проверка чтения: `messages 49057`, `memory 1053`, `embeddings 1051`,
  `memory_fts` отвечает на `match 'nvidia'` (4 записи), `messages_fts` находит
  подстроку в истории.
- CRUD: память (с `tombstones`, `supersedes`, `merged_into`), сообщения,
  `app_state`, `providers`, `secrets`, `schedules`, `artifacts`, `file_versions`,
  `operations`, `actions`, `tasks`, `todos`, `grants`.
- Тесты: `cargo test` — на копии базы и на временной пустой.

### Фаза 2. Память и эмбеддинги

- Перенос `MemoryService` (1 713 строк): рейтинг, свежесть, противоречия,
  `memory_tombstones`, `supersedes_id`, `merged_into`, `pinned`, `critical`,
  `local_only`, `area/kind/trust/scope/valid_from/valid_to`.
- `ort` + `tokenizers`, модель `~/HARNES_S_DATA/models/embeddinggemma-2`:
  загрузка, 768 измерений, `max_sequence_length 512`, батч 8.
  **Тест:** вектор, посчитанный Rust-версией, сравнивается с 1 051 уже лежащим
  в `embeddings` — косинус ≥ 0.999 для 20 случайных записей, длина 768.
- FTS-поиск (unicode61, remove_diacritics 2) — те же результы, что `memory_search`.
- `HybridSearch` (семантика + FTS, `HybridFusion.fuse`), лимит 10.
- 30+ тест-сценариев из `Tests/Memory*` и `Tests/HybridSearch*` — перенести
  дословно (они уже написаны под поведение).

### Фаза 3. Провайдеры и агентный цикл

- `ProviderClient`: SSE, `reasoning_content`, `tool_calls`, `usage`, ретраи
  до первого байта, таймауты, выбор модели (`selectedMainModel`), capabilities.
- `AgentLoop` с событиями `stepStarted/delta/reasoning/toolStarted/toolFinished/
  usage/truncated/completed`, `maxSteps 300`, `LoopGuard(8,24,5,20)`,
  `runOutputBudget 160_000`, `cacheKey`.
- `ContextComposer` + `TokenEstimator` (веса 3.6/4.0/2.8/2.1) + `WindowBudget` +
  `TokenCalibration` + `PromptPrefix`.
- `CompactionService` + `chat_state.summarized_up_to` + `app_state['compaction.checkpoint']`
  (формат `{"summary","covered","createdAt","summarized_up_to"}`) +
  `compaction.blockedUntil`, `compaction.strikes`.
- Системный промпт: `Prompts.system` — **скопировать побайтно**
  (эталон: 10 926 байт, sha256 `c909688359c76834e01f04d3d32b87bf293498ded001ceb2e7b46e95c1566049`,
  извлечён из `Core/Agent/Prompts.swift`). Плюс блоки Project instructions,
  Skills, память, СТИЛЬ — в том же порядке.
- Тест: один настоящий запрос к провайдеру с мок-сервером (не к DeepSeek —
  экономить деньги Михи; локальный мок в тестах, как это делают Swift-тесты).

### Фаза 4. Инструменты — все 88

Порядок внутри фазы (по зависимостям):

1. Файлы/код: `fs_list fs_read fs_write edit_file apply_patch read_many fs_grep
   fs_glob fs_tree fs_copy fs_move fs_mkdir project_overview search_code
   index_workspace` + `file_versions restore_version trash_paths undo_list
   restore_trashed`.
2. Шелл/процессы: `bash`, `process`, `watch`, `app_logs`, `activity`.
3. Git: `git git_status git_diff git_log git_commit git_stash`.
4. Память/секреты/знания/артефакты: `memory_*`, `secret_*`, `knowledge_lookup`,
   `artifact_read`, `history_search`.
5. Планировщик/задачи/скиллы: `schedule_*`, `todowrite todo_read`, `skill_*`,
   `tool_load`, `mcp_list mcp_tools`.
6. Сеть/веб/документы: `webfetch`, `websearch`, `browser`, `doc_read`, `doc_write`,
   `image_read`, `ocr`, `screenshot`.
7. Системные — через `PlatformOps` (раздел 8): `ui`, `mouse`, `keyboard`, `macro`,
   `observe`, `windows`, `apps`, `notify`, `clipboard`, `display`, `power`,
   `network`, `files`, `spotlight`, `settings`, `launchd`, `share`, `contacts`,
   `calendar`, `shortcut`, `app_script`, `permissions`, `system`, `workspace`.

Тесты на каждый тул — портировать из `Tests/*ToolTests.swift` (например
`CodingToolsTests`, `AppsToolTests`, `CalendarToolTests`, `ClickTypingTests`,
`FileSafetyTests`, `ToolLimitsTests`).

### Фаза 5. Интерфейс

- Перенести макет `design/chat-stand.html` в web: те же токены, те же радиусы,
  те же отступы, шрифт Nordwand Mono (в сборку положить `Resources/Fonts`).
- Транскрипт: пузыри («Пузыри»-геометрия), раскрытие размышлений и вызовов
  инструментов, подсветка кода, ошибки красным, `warning` отдельным полем.
- Композер: чипы модели/контекста/плана, слэш-подсказки, Esc — стоп, ⌘K — палитра,
  ⌘F/⌘G/⌘⇧G — поиск, ⌘⇧P — план, ⌘⇧M — память, ⌘⇧K — очистить вид.
- Настройки: Провайдеры (831 строка Swift — самая большая вью!), Данные, Стиль.
- Инспектор памяти, онбординг (`onboarding.completed`), окно 980×680.
- **Проверка скриншотами**: `pnpm tauri dev`, снять окно, сравнить с
  `design/shots/window-1240.png` и `window-980.png`. Расхождение по метрикам
  больше 2 px — баг.

### Фаза 6. Linux-руки (задел на LOQ)

Пока Linux-машины нет, `PlatformOps` реализуется только под macOS. Но у трейта
должна быть **компилируемая заглушка** `linux` с явными `unimplemented` внятными
сообщениями (`«ui: AT-SPI-бэкенд ещё не написан»`), чтобы `cargo check --target
x86_64-unknown-linux-gnu` проходил. Порт считается готовым к переезду, когда
`cargo check` под Linux зелёный, а системные тулы возвращают понятную ошибку.

---

## 5. Что именно считается «готово» (приёмка)

1. `cargo test` — зелёный; тестов не меньше, чем сценариев в Swift-тестах
   (перенести по смыслу, не обязательно 1:1 по именам).
2. `sqlite_master` пустой базы порта == `sqlite_master` Swift-версии.
3. Порт открывает **копию** боевой `harness.db` и показывает: 1 053 записи памяти,
   49 057 сообщений, 3 провайдера, 7 расписаний, 30 секретов (замаскированных),
   35 скиллов, 2 MCP-сервера.
4. Один живой разговор через мок-провайдера: стрим текста, стрим размышлений,
   вызов инструмента, результат, продолжение — в точности как в Swift-версии
   (события совпадают по именам и порядку).
5. Все 88 инструментов зарегистрированы в каталоге, 14 core + 10 normal +
   64 deferred — распределение совпадает; `tool_load` раскрывает deferred.
6. Поиск по памяти работает тремя способами (семантика/FTS/гибрид) и даёт те же
   результаты, что Swift-версия на 20 контрольных запросах.
7. Компрессия: при 85% окна история сворачивается, чекпоинт пишется в
   `app_state['compaction.checkpoint']` и переживает перезапуск.
8. Ни одного изменения в Swift-каталогах (`git diff --stat` по ним пуст).
9. Ни одного изменения в боевой `~/HARNES_S_DATA` (снимок `ls -la`/`md5` до и
   после прогона тестов совпадает).
10. `cargo check` для `x86_64-unknown-linux-gnu` проходит.

---

## 6. Замены зависимостей

| Swift | Что делает | В Rust |
|---|---|---|
| GRDB 7.x | SQLite + миграции + наблюдение | `rusqlite` (bundled) или `sqlx`; WAL вручную |
| swift-markdown | рендер markdown | `pulldown-cmark` на фронте (или `comrak`) |
| swift-transformers | токенизатор для эмбеддингов | `tokenizers` (HuggingFace) |
| onnxruntime (xcframework) | запуск EmbeddingGemma 2 | `ort` (скачать рантайм для macOS arm64 и Linux x64) |
| Accelerate | BLAS для эмбеддингов | `nalgebra`/`ndarray` или просто скалярное произведение |
| SwiftUI | интерфейс | web (HTML/CSS/TS) внутри Tauri |
| AppKit/AX/ScreenCaptureKit | руки | `objc2` (AX, ScreenCaptureKit, Vision, CoreWLAN, IOKit) на macOS; `atspi`, `dbus`, `x11rb`/`wayland-client`, `xdotool` на Linux |
| CryptoKit | SHA-256 | `sha2` |
| EventKit/Contacts (карты) | календарь, контакты | macOS — EventKit/Contacts через `objc2`; Linux — `evolution-data-server`/`vdirsyncer` (позже) |
| UserNotifications | уведомления | macOS — UNUserNotificationCenter; Linux — `notify-rust` |
| ServiceManagement (launchd) | агенты, login item | macOS — `launchctl`/`launchd.plist`; Linux — systemd/XDG autostart |
| Observation/SwiftUI state | реактивность UI | solid/svelte/store (что выбрано) |

Внешние крейты — только самые необходимые, всё остальное руками. Список
крейтов зафиксировать в `tauri/NOTES.md` с обоснованием каждого.

---

## 7. Настройки, которые переносятся

`NSUserDefaults` (домен `app.project-s.swift`) → свой JSON в
`~/HARNES_S_DATA/config/settings.json`. Значения на 26.12.2026:

```
autopilot = 1
compactionThresholdPercent = 85
contextWindow.manual.<providerID> = 0
fontFamily = "Nordwand Mono"
fontSize = 14
onboarding.completed = 1
selectedMainModel = "C2C811A7-CCD2-4201-AF9C-F236D76E066C␟deepseek-v4.1-flash-1214"
```

Плюс `config/mcp.json` (2 сервера), `config/workspaces.json`
(`current = ~/HARNES_S_DATA/workspace`), `config/skills/` (35 папок).
Формат этих трёх файлов **не менять** — они общие со Swift-версией.

---

## 8. Трейт `PlatformOps` (шов для Linux)

Всё, что касается ОС, живёт за одним трейтом. Ядро (агент, память, тулы файлов,
git, шелл) о платформе не знает.

```rust
pub trait PlatformOps: Send + Sync {
    fn ui_tree(&self, opts: UiTreeOpts) -> Result<UiTree>;
    fn ui_click(&self, target: UiTarget) -> Result<()>;
    fn screenshot(&self, rect: Option<Rect>) -> Result<Image>;
    fn screen_stream(&self, ms: u64) -> Result<Vec<Frame>>;
    fn clipboard_read(&self) / clipboard_write(&self, text: &str) -> Result<()>;
    fn keyboard_type(&self, text: &str) -> Result<()>;
    fn keyboard_combo(&self, combo: &str) -> Result<()>;
    fn mouse(&self, action: MouseAction) -> Result<()>;
    fn apps(&self, action: AppAction) -> Result<AppsResult>;
    fn windows(&self) -> Result<Vec<WindowInfo>>;
    fn displays(&self, action: DisplayAction) -> Result<DisplayResult>;
    fn power(&self, action: PowerAction) -> Result<PowerResult>;
    fn network(&self, req: NetworkReq) -> Result<NetworkResult>;
    fn notify(&self, n: Notification) -> Result<()>;
    fn ocr(&self, img: &Image) -> Result<String>;            // Vision ↔ Tesseract
    fn spotlight(&self, q: &str) -> Result<Vec<Hit>>;        // ↔ Tracker/recoll
    fn launchd(&self, action: LaunchdAction) -> Result<…>;   // ↔ systemd/autostart
    fn script(&self, lang: ScriptLang, src: &str) -> Result<String>; // AppleScript/JXA ↔ DBus/xdotool
    fn contacts(&self, …) / calendar(&self, …) -> …;
    fn permissions(&self) -> PermissionsReport;
    fn system_report(&self) -> SystemReport;
}
```

Соответствие macOS ↔ Linux (для будущего, не делать сейчас):

| macOS | Linux |
|---|---|
| AX-дерево (Accessibility) | AT-SPI2 (`atspi`) |
| ScreenCaptureKit | PipeWire/portal (`xdg-desktop-portal` screencopy) |
| CGEvent (mouse/keyboard) | `xdotool` / `uinput` (Wayland: `ydotool`, `wlr-*`) |
| AppleScript/JXA | D-Bus + `xdotool`/`ydotool`, `wmctrl` |
| Vision OCR | Tesseract |
| Spotlight (`mdfind`) | Tracker / recoll |
| launchd | systemd (user), `~/.config/autostart` |
| EventKit / Contacts | EDS / vdirsyncer / CardDAV |
| CoreWLAN / IOKit | `iw`/`nmcli` / `/sys` |
| CoreAudio | PipeWire / PulseAudio (`pactl`) |
| UserNotifications | `notify-rust` (D-Bus) |

Каждый метод — с собственным `PlatformError`, внятным сообщением и тестом
(на macOS — интеграционным, где возможно; на Linux — позже, на 122 или LOQ).

---

## 9. Чего НЕ делать

- Не переписывать Swift-версию, не «улучшать» её попутно, не менять её формат данных.
- Не менять схему базы, имена таблиц, колонок, триггеров, FTS-таблиц.
- Не выбрасывать deferred-инструменты, гранты, `OperationLedger`, `ActionJournal`,
  `UntrustedContent`, `TruncationGuard`, `LoopGuard`, компактацию.
- Не переводить `Prompts.system` на другой язык и не менять текст — он подбирался
  месяцами; правки промпта — отдельная задача и только по слову Михи.
- Не подключать TTS, голос, wake-word, микрофон (решение Михи: только текст).
- Не добавлять телеметрию, аналитику, автообновление, сетевые вызовы «домой».
- Не лезть в Ollama на маке, в сервер 3100, в `bitrix/`.
- Не пушить и не открывать PR без слова Михи.
- Не запускать короткий разговор с реальным провайдером за деньги Михи —
  в тестах только мок-сервер.

---

## 10. Отчёт по завершении

Коротко, фактами: что сделано по фазам, сколько тестов, `git diff --stat`,
что осталось. Ссылки на файлы — абсолютные. Если упёрся в отсутствующую
возможность — писать это явно, а не обходить молча.

Ориентиры по объёму: Swift-ядро 44 381 строка (без тестов) — порт на Rust
с сопоставимой функциональностью это, реалистично, **недели работы**, а не ночь.
Поэтому первая ночь — фазы 0–1 (каркас и хранилище), и на утро отчёт о том,
что схема и чтение базы сошлись.
