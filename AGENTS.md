# AGENTS.md — HARNES-S (Tauri 2)

Основной проект — Tauri 2: Rust-ядро (`src-tauri/`) + web-интерфейс (`src/`).
Старая Swift-версия лежит в `SWIFT_OLD/` только для истории — её не развивать и не трогать.

## Сборка: только release, никакого debug

**Всегда собирать только релизную версию. Debug-сборки не нужны — они занимают много места.**

- Сборка приложения и бандла: `pnpm tauri build` (release).
- Если нужен только Rust: `cargo build --release`.
- Тесты запускать в release-профиле: `cargo test --release` (из `src-tauri/`), чтобы не создавать `target/debug`.
- Не запускать `pnpm tauri dev`, `cargo build` без `--release`, `cargo test` без `--release` и не оставлять `src-tauri/target/debug`.
- Каталог `src-tauri/target/debug` и `SWIFT_OLD/.build` — мусор, удалять при появлении.

## Данные

Боевая база: `~/HARNES_S_DATA/database/harness.db`, общая со Swift-версией; схему не менять.
Для разработки/тестов использовать копию или `HARNESS_DATA_DIR`, секреты не печатать.
Эмбеддинги — локальная Ollama (`embeddinggemma`), `POST /api/embed`.

## Архитектура

- Ядро и инструменты платформонезависимы; всё системное — только через `PlatformOps`.
- Нативные бэкенды под Windows/macOS/Linux добавляются отдельно, без macOS-кода в общем ядре.
- Схемы 88 инструментов генерируются `python3 scripts/gen_catalog.py` из `SWIFT_OLD/Core/Agent/ToolDefinitions.swift`.
- Карта переноса — `python3 scripts/gen_mapping.py` → `NOTES.md`.
- UI: светлая тема «Пузыри», Nordwand Mono, группировка вызовов инструментов, ленивая подгрузка истории по 30 сообщений.
