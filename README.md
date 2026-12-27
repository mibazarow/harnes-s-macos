# HARNES-S

**Персональный ИИ-агент. Один чат, одна память, ваша машина.**
Теперь основной проект — **Tauri 2**: Rust-ядро + web-интерфейс, с прицелом на macOS, Windows и Linux.

> ## Важно: это бывшая Swift-версия
>
> Раньше HARNES-S был нативным macOS-приложением на **Swift 6 / SwiftUI**.
> Старая версия целиком перенесена в [`SWIFT_OLD/`](SWIFT_OLD/) — там её исходники,
> тесты, Xcode-проект, дизайн-макеты и старая документация
> ([`SWIFT_OLD/README.md`](SWIFT_OLD/README.md)).
>
> Сейчас основной код живёт в корне репозитория: **Tauri 2 + Rust + TypeScript**.
> Он читает ту же базу `~/HARNES_S_DATA/database/harness.db`, что и Swift-версия,
> поэтому история и память сохраняются. Собрать можно под свою систему —
> macOS, Windows или Linux (нативные системные «руки» подключаются отдельно через
> платформенный шов `PlatformOps`).

---

## Что это

HARNES-S — один агент на одной машине: помнит вас месяцами, в том же разговоре
правит файлы, гоняет тесты, коммитит, ищет по истории и памяти, работает с
документами и отвечает за каждое действие.

Нет панелей и шестидесяти сессий. Есть разговор, память и инструменты.

## Установка и сборка

Нужны:

- [Node.js](https://nodejs.org/) и `pnpm`;
- Rust (stable) и Cargo;
- зависимости Tauri 2 для вашей ОС — см. [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/)
  (macOS: Xcode Command Line Tools; Windows: WebView2 + MSVC Build Tools; Linux: WebKitGTK и др. пакеты из документации Tauri).

```bash
pnpm install
pnpm tauri build    # только release-сборка приложения и установщика под текущую ОС
```

Результат сборки лежит в `src-tauri/target/release/bundle/`.
На macOS это `HARNES-S.app` и DMG; на Windows и Linux — бандлы, которые создаст Tauri
для соответствующей платформы.

### Проверка

```bash
pnpm build                      # TypeScript + Vite
cd src-tauri && cargo test --release   # Rust-ядро, release-профиль
```

Debug-сборки не используем: они занимают много места, сборка всегда release.

Текущее состояние порта, карта переноса и честный список того, что ещё не закрыто, —
в [`NOTES.md`](NOTES.md). Техзадание порта — в [`PORT_TO_TAURI2.md`](PORT_TO_TAURI2.md).

## Первый запуск

1. Установите и запустите **Ollama** отдельно (нужна для семантического поиска по памяти):
   ```bash
   ollama pull embeddinggemma
   ollama serve
   ```
   Модель `embeddinggemma` даёт 768-мерные эмбеддинги локально, без облака и ключей.
   Онбординг проверит Ollama и покажет статус. Без неё чат работает, а поиск по
   памяти остаётся текстовым (FTS).
2. Откройте настройки → **Провайдеры** → добавьте OpenAI-совместимый endpoint:
   Base URL вида `https://api.example.com/v1`, токен, «Проверить и загрузить модели»,
   выберите основную модель.
3. Пишите в чат. Интерфейс — светлая тема «Пузыри», шрифт Nordwand Mono, палитра ⌘K,
   поиск по чату ⌘F, инспектор памяти и настройки.

Провайдер — любой OpenAI-совместимый `/chat/completions` с SSE: официальные API,
Ollama, LM Studio, llama.cpp, шлюзы. Температура и окно контекста настраиваются
на провайдера.

## Данные

Всё лежит в `~/HARNES_S_DATA/` (в тестах и разработке переопределяется переменной
`HARNESS_DATA_DIR`):

```
HARNES_S_DATA/
├── database/harness.db   providers, secrets, memory, embeddings, messages,
│                         schedules, todos, trash, file_versions, app_state
├── config/               mcp.json, skills/, workspaces.json, settings.json
├── workspace/            рабочая папка по умолчанию
├── artifacts/            вложения и крупные выводы
├── versions/             снапшоты файлов перед правкой
├── trash/                удалённое, восстановимое
├── backups/              бэкапы
└── logs/                 логи
```

Схема базы совместима со Swift-версией: порт открывает тот же файл без миграции
формата. Рабочую папку можно переключить инструментом `workspace`.

## Архитектура Tauri-версии

```
index.html, src/            web-интерфейс: чат, настройки, память, онбординг, тема
src/assets/fonts/           Nordwand Mono (6 начертаний)
src-tauri/src/
  main.rs / lib.rs          точка входа и Tauri-команды
  storage/                  SQLite (rusqlite): схема v45, CRUD, FTS
  memory.rs                 ранжирование, свежесть, гибридный поиск, промпт
  embeddings.rs             Ollama /api/embed (EmbeddingGemma, 768)
  llm.rs                    OpenAI-совместимый SSE-клиент, ретраи
  agent.rs                  агентный цикл, LoopGuard, компактация
  context.rs                токен-эстиматор, бюджет окна, ContextComposer
  tools/                    90 инструментов: схемы, реестр, документы, изображения,
                            MCP, browser, process, learned skills, ask/learn
  platform/                 PlatformOps: шов для нативных Windows/macOS/Linux бэкендов
  services.rs               скиллы, MCP stdio-клиент, workspace
  safety.rs                 UntrustedContent, TruncationGuard, TrustCheck
  style.rs                  профиль стиля и блок СТИЛЬ
  commands.rs               слэш-команды
src-tauri/tests/            Rust-тесты (схема, CRUD, память, LLM mock, инструменты)
scripts/                    генераторы карты переноса и каталога 88 инструментов
```

Ядро и инструменты платформонезависимы. Всё, что относится к ОС (окна, мышь,
клавиатура, скриншоты, OCR, календарь, контакты, уведомления и т.п.), вынесено за
трейт `PlatformOps` и сейчас возвращает честное «бэкенд не подключён»; нативные
реализации для Windows/macOS/Linux добавляются отдельными модулями.

## Возможности

- **Память:** SQLite + FTS5 + семантические эмбеддинги через Ollama; закрепление,
  важность, свежесть, supersede/merge, tombstone, связи, обратная связь.
- **Чат и агент:** SSE-стриминг, размышления, вызовы инструментов, ретраи, компактация
  контекста, восстановление после переполнения окна.
- **Инструменты (90):** файлы (селекторы строк/хвоста/саммари, якоря содержимого),
  shell, git, память, секреты, расписания, скиллы, артефакты, история, веб, MCP,
  документы (docx/odt/pptx/xlsx/rtf/pdf), изображения, patch, фоновые процессы,
  портативный browser-слой, `ask` (интерактивные формы) и `learn` (уроки + навыки).
- **Надёжность ответа:** ретраи с backoff и `Retry-After`, продолжение после обрыва
  стрима без дублирования текста, резервные модели по ролям, TTSR-правила из
  `config/rules` и `.agents/rules`, восстановление прерванного чата после падения.
- **Контекст и память:** реальная компактация с чекпоинтом, `shake`-вытеснение
  тяжёлых выводов инструментов в артефакты, автосводка памяти и проектных решений
  фоновым дешёвым модель-слотом, проектные скиллы из `.agents/skills`/`.claude/skills`.
- **Стиль речи:** профиль формы общения, блок «СТИЛЬ» в промпте, ограничение по
  символам, строки безопасности важнее стиля.
- **Безопасность:** `UntrustedContent`, `TruncationGuard`, `TrustCheck`,
  `IrreversibleGuard`, секреты в локальной базе с маскированием.
- **UI:** тема «Пузыри», Nordwand Mono, палитра ⌘K, поиск ⌘F, настройки
  Провайдеры/Данные/Стиль/Основные, инспектор памяти, онбординг.
- **Слэш-команды:** `/help`, `/clear`, `/compact`, `/stats`, `/checkpoint`, `/skills`,
  `/skill`, `/mcp`, `/remember`, `/memory`, `/search`, `/secret`.

## Ограничения

- Основной код порта ещё догоняет Swift-версию по некоторым системным инструментам:
  нативные `PlatformOps`-бэкенды (Win32/UIA, macOS AX, Linux AT-SPI) не подключены.
- `browser` — портативная HTTP-сессия, а не Chromium: DOM-действия и скриншоты
  страниц требуют отдельного движка.
- PDF-чтение/рендер требует `pdftotext`/`pdftoppm` (poppler) в `PATH`.
- Голоса, TTS и wake-word нет — только текст.
- Старая Swift-версия больше не развивается и лежит в `SWIFT_OLD/` для истории.

## Лицензия

MIT. Шрифт Nordwand Mono распространяется по MIT; оригинальные ассеты и исходники
Swift-версии — в `SWIFT_OLD/Resources/Fonts/`.
