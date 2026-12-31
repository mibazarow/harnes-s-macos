# LINUX_PORT.md — ТЗ: Linux-бэкенд и Linux-сборка HARNES-S (Tauri 2)

**Задача:** HARNES-S переехал с macOS на Linux Mint. Ядро и веб-интерфейс уже работают
(файлы, память, LLM, bash, git, MCP, документы, картинки — словом, 70 инструментов из 88),
а **все системные «руки» — нет**: `src-tauri/src/platform/mod.rs` до сих пор нейтральная
заглушка, одинаковая для всех ОС. Нужно написать Linux-реализацию трейта `PlatformOps`,
вычистить маковские остатки из описаний, подсказок и промпта и собрать нормальный deb.

Это **не** порт с нуля: Rust-ядро писать не нужно, схему базы менять не нужно, инструменты
ядра не трогать. Работа ровно в одном модуле (`platform/`) плюс мелкие правки настройки.

Дата: 31.12.2026. Исполнитель: OpenCode. Заказчик: Миха.

---

## 0. Контекст

Репозиторий: `~/Документы/MY_PROJECTS_REPOSITORY/S-Projects/S-Harnes-S/`
(на маке это была `~/Documents/hdd_camouf_ru/MY_PET_PROJECTS/S-Projects/S-Harnes-S/`,
потом `~/Документы/MY_DATAS_WORKAREA/MY_PET_PROJECTS/...` — 31.12.2026 проекты
переехали в `~/Документы/MY_PROJECTS_REPOSITORY/`, папки `MY_PET_PROJECTS` больше нет).

```
ветка:     master
коммит:    1b2c22d  2026-12-27 «Показывать главному агенту активные фоновые задачи...; выпустить 2.10.1»
версия:    2.10.1
remote:    https://github.com/mibazarow/harnes-s-macos.git
```

Рабочее дерево сейчас **нечистое**, это нормально и уже так живёт:

```
 M src-tauri/tauri.conf.json     (targets: "all" → "deb" — сделано при переезде)
?? p_edp.png                     (лишний скриншот, в коммит не брать, удалить)
?? tools/                        (tools/dup_panels.py — скрипт панелей Cinnamon, к проекту отношения не имеет)
```

Порядок работы с ними: `p_edp.png` и `tools/` — **не коммитить** (удалить или перенести
из репозитория), `tauri.conf.json` — в коммит вместе с Linux-правками.

Живое приложение на машине: `/usr/bin/harness-tauri` (пакет `harnes-s` 2.10.1),
`/usr/share/applications/HARNES-S.desktop`, база `~/HARNES_S_DATA/database/harness.db`.
Его не перетирать, пока идёт работа, — ставить новую версию только в конце, когда
пользователь скажет.

---

## 1. Правила, которые важнее скорости

1. **Ядро не переписывать.** Память, история, LLM-клиент, компактация контекста,
   планировщик, MCP, документы, картинки, `safety.rs`, `audit.rs`, схема БД — не трогать.
   Задача про ОС, а не про агента.
2. **Схему базы не менять вообще.** Файл общий, `schema v49`, никаких новых миграций.
3. **SWIFT_OLD не трогать.** Это история, она только читается генераторами.
4. **Секреты не печатать** — ни в логи, ни в диффы, ни в чат. В базе 31 секрет. Текст,
   который инструмент `clipboard` кладёт в буфер, в лог не писать.
5. **Никакой телеметрии, автообновлений и новых сетевых вызовов.** Всё, что добавляется,
   — локальные системные утилиты.
6. **Только release.** `cargo build/test --release`, `pnpm tauri build`. Каталог
   `src-tauri/target/debug` не создавать, за появлением следить и удалять.
7. **Коммиты по-русски**, повелительным наклонением, без точки:
   `Добавить Linux-бэкенд PlatformOps`. Пуш — **только по слову Михи**.
8. **Не врать в инструментах.** Если система чего-то не умеет — вернуть честную ошибку
   с объяснением, а не пустой успех. Заглушки-обманки уже один раз выстрелили.

---

## 2. Машина и окружение (проверено 31.12.2026)

| Параметр | Значение |
|---|---|
| Ноутбук | Lenovo LOQ 15IRX10, i7-14700HX, 32 ГБ RAM, RTX 5050 Laptop 8 ГБ |
| ОС | Linux Mint 27 (база Ubuntu 26.04), GNOME-free, Cinnamon |
| Ядро | 7.0.0-56-generic |
| Сессия | **Wayland** (`XDG_SESSION_TYPE=wayland`, `WAYLAND_DISPLAY=wayland-0`), Xwayland на `DISPLAY=:0` |
| GPU | NVIDIA 620.85.02, `modeset=1 fbdev=1`, `nvidia-smi` живой |
| Диск | `/` — ext4, `nvme0n1p2`, 468 ГБ, свободно 293 ГБ |
| Память | 14 Gi доступно системе, 5.6 занято |
| Мониторы | 3: `eDP-1` (встроенный), `DP-1` (повёрнут), `HDMI-1`; масштабы 1.5 / 2.0 / 2.0 |
| Rust | 1.93.1, cargo 1.93.1, cargo registry ~744 МБ (не пустой) |
| Node | v22.16.0, pnpm 10.34.11 |
| Разработка Tauri | `libwebkit2gtk-4.1-dev` 2.52.6, `libsoup-3.0-dev`, `libgtk-3-dev` 3.24.52, `librsvg2-dev`, `libayatana-appindicator3-dev`, `poppler-utils` — **всё стоит** |
| sudo | без пароля (в рамках договорённости на машине) |

### 2.1. Что из системных утилит есть прямо сейчас

Проверено `command -v`:

```
notify-send                  /usr/bin/notify-send
wl-copy / wl-paste           /usr/bin/  (wl-clipboard 2.2.1, --clear умеет)
xclip                        /usr/bin/xclip
xdotool                      /usr/bin/xdotool
ydotool + ydotoold           /usr/bin/ydotool, /usr/bin/ydotoold (1.0.4)
cinnamon-screenshot          /usr/bin/cinnamon-screenshot
xrandr                       /usr/bin/xrandr
brightnessctl                /usr/bin/brightnessctl (0.5.1, видит amdgpu_bl2)
nmcli, ss, resolvectl, ping  /usr/bin/  (wlp3s0: connected)
plocate + locate             /usr/bin/  (база /var/lib/plocate/plocate.db, 16 МБ, 31.12 08:13)
gio, xdg-open, gtk-launch    /usr/bin/
wmctrl                       /usr/bin/wmctrl
systemctl, loginctl, upower  /usr/bin/
systemd-inhibit              /usr/bin/
powerprofilesctl             /usr/bin/
cinnamon-screensaver-command /usr/bin/
pactl, wpctl                 /usr/bin/
sensors, avahi-browse        /usr/bin/
lsblk, udisksctl, eject      /usr/bin/
python3 + pyatspi + gi       /usr/bin/python3  (AT-SPI работает, см. ниже)
pdftotext, pdftoppm          /usr/bin/
chromium, google-chrome(-stable)  /usr/bin/
gsettings, busctl, gdbus, xset, ip, free, lscpu, curl
```

Чего **нет** (и это важно для планирования):

```
wtype        — нет (apt: 0.4-3)
grim         — нет
wlr-randr    — нет
ddcutil      — нет  ⇒ яркость внешних мониторов недоступна
tesseract    — нет (apt: 5.5.0 + tesseract-ocr-rus 1:4.1.0)
playerctl    — нет (apt: 2.4.1)
```

### 2.2. Факты, которые уже проверены руками (не переоткрывать заново)

- **`cinnamon-screenshot -f /tmp/probe.png`** → отработал, PNG 8.2 МБ. Работает из CLI.
- **`org.cinnamon.Screenshot`** на сессионной шине есть и умеет больше CLI:
  `Screenshot(bsb)`, `ScreenshotArea(iiiibsb)`, `ScreenshotWindow(bbsb)`,
  `ScreenshotWindowById(tbbsb)`, `SelectArea`, `SelectWindow`. Это **предпочтительный**
  путь для «окно по id».
- **`org.cinnamon.Muffin.DisplayConfig`** на шине есть:
  `GetCurrentState()`, `ApplyMonitorsConfig(uua(iiduba(ssa{sv}))a{sv})`,
  `ApplyConfiguration`, `GetResources`, `ResetMonitorsConfig`, `PowerSaveMode`.
  Именно так на этой машине уже менялся масштаб 1.75 → 1.5. **xrandr под Wayland
  читает раскладку, но писать ею не надо** — только через этот интерфейс.
- **`xrandr --listmonitors`** отвечает (3 монитора, Xwayland).
- **`xdotool` и `wmctrl` под Wayland бесполезны**: `xdotool getactivewindow` →
  `XGetWindowProperty[_NET_ACTIVE_WINDOW] failed`, `wmctrl -l` → пусто. Xwayland не
  управляется X11-менеджером, нативные Wayland-окна ему не видны вообще. Никакого
  «списка окон» через X11-утилиты на этой сессии получить нельзя.
- **AT-SPI работает**: `python3 -c "import pyatspi; pyatspi.Registry.getDesktop(0)"`
  видит 29 приложений (cinnamon, csd-*, xapp-sn-watcher, ibus, clockenstein и т.д.).
  В шину подключился, несмотря на warning `dbind: Unable to open bus connection:
  /run/user/1000/at-spi2-*/socket` в stderr — в stderr шумит, в ответах всё живое.
  `at-spi-dbus-bus.service` в user-шине `active`.
  `gsettings org.cinnamon.desktop.a11y.applications screen-reader-enabled` = `false`
  (AT-SPI при этом всё равно поднят).
- **`ydotoold`** запускается без root (сокет создаёт), но ругается
  `unable to find device pointer:ydotoold virtual device`. Пользователь `mb` в группе
  `input`, `/dev/uinput` — `crw-rw---- root:input`, то есть **писать можно**, а
  `ydotoold` как systemd-user сервис ещё не заведён (юнита нет, сервис `inactive`).
- **Прокси:** Clash Verge (`verge-mihomo`, порт 7897) в системе с системным прокси
  через `gsettings`. Локальная сеть в `ignore-hosts`. Это влияет на `network http` и
  `webfetch` — при реализации `http` учитывать, что ответ может идти через прокси.
- **Порталы:** `xdg-desktop-portal` 1.21.1 + бэкенды `gtk`, `xapp`; интерфейс
  `org.freedesktop.portal.Screenshot` есть. `org.cinnamon.Screenshot` проще — он без
  портальных разрешений, но и портал тоже валидный путь.
- **NVIDIA/драйвер:** `modeset=1 fbdev=1 NVreg_EnableGpuFirmware=1` уже в
  `modprobe.d`, `nvidia-drm` в `modules-load.d`. Ничего в этой части не трогать.
- **plocate:** `locate -S` → `invalid option -- 'S'` (это plocate, не GNU locate).
  Флага `-S` нет, есть `-b`, `-n`. Индекс обновляется через `/etc/cron.daily/plocate`
  (anacron), `plocate.timer` в системе `not-found`. **Проверить**, покрывает ли индекс
  `$HOME` (`/etc/updatedb.conf`, `PRUNEPATHS`): запрос `plocate -b -n 3 zimage_gen` в
  домашней папке ничего не вернул.

---

## 3. Что работает, а что мертво

### 3.1. Работает (ядра не касается)

`fs_list/read/write/mkdir/copy/move/glob/grep/tree`, `edit_file`, `apply_patch`,
`read_many`, `search_code`, `index_workspace`, `git_*`, `bash`, `process`, `watch`,
`kill_tree`, `webfetch`, `websearch`, `browser` (с оговоркой — см. A1), `doc_read`,
`doc_write`, `image_read`, `memory_*`, `secret_*`, `skill_*`, `schedule_*`,
`history_search`, `artifact_read`, `activity`, `observe`, `project_overview`,
`knowledge_lookup`, `trash_paths`, `undo_list`, `restore_*`, `file_versions`,
`todowrite`, `todo_read`, `tool_load`, `ask`, `learn`, `mcp_list`, `mcp_tools`,
`settings`, `workspace`, `export`.

### 3.2. Мёртво: 18 методов трейта + 3 отдельных инструмента

Трейт `PlatformOps` (`src-tauri/src/platform/mod.rs`, 82 строки) — 18 методов:

```
name, ui, mouse, keyboard, screenshot, ocr, clipboard, apps, windows, display,
power, network, notify, file_index_search, autostart, script, permissions,
system_report
```

Потребители — `src-tauri/src/tools/mod.rs`:

- строки **1399–1447**: `screenshot`, `ocr`, `ui`, `mouse`, `keyboard`, `clipboard`,
  `apps`, `windows`, `display`, `power`, `network`, `notify`, `spotlight` (→
  `file_index_search`), `launchd` (→ `autostart`), `app_script`/`shortcut` (→ `script`),
  `permissions`, `system` (→ `system_report`);
- строка **1699**: `contacts`, `calendar`, `share` — вообще не в трейте, отбиваются
  строкой «системный бэкенд macOS/Linux ещё не подключён в этом срезе»;
- `macro` (строка **433**, `macro_tool`) формально жив, но каждый шаг идёт через тот же
  реестр (`macro_lang.rs` → `mouse`/`keyboard`/`ui`), то есть оживёт сам, когда
  заработают руки;
- `files` (строка **1690–1694**): `dmg_mount`/`dmg_unmount`/`dmg_eject` — маковские,
  `volumes` отдан на откуп `system`.

Все 18 отвечают текстом:

> `{feature}: системный бэкенд для этой ОС пока не подключён. Ядро и инструменты работают
> платформонезависимо; нативная реализация PlatformOps добавляется отдельно...`

### 3.3. Маковские остатки в не-платформенных местах

| Место | Что именно | Критичность |
|---|---|---|
| `src-tauri/src/tools/browser_cdp.rs:42` | `data_dir.join("HarnessBrowser.app/Contents/MacOS/Google Chrome for Testing")` — на Linux `.app` нет, `browser` отвечает «браузер не найден» | **высокая**, 10 строк кода |
| `src-tauri/src/tools/browser_cdp.rs:119` | текст ошибки ссылается на `HarnessBrowser.app` | средняя |
| `src-tauri/src/prompts/system.txt:1` | «…running natively on **macOS**» | **высокая** (модель читает это первым) |
| `src-tauri/src/tools/catalog.rs` | 17 описаний с macOS-лексикой (AX tree, TCC, AppleScript, Mission Control, Stage Manager, Spotlight, Shortcuts, FSEvents, Notification Center, `cmd+v`, DMG, login item, screen points) | **высокая** |
| `src-tauri/src/tools/mod.rs:1440` | `shortcut` жёстко уходит в `script("applescript", name)` | средняя |
| `src/main.ts:88–91`, `844` | подсказки `⌘⇧M`, `⌘,`, `⌘⇧P`, `⌘⇧K`, `⌘K` в палитре и пустом экране | средняя (косметика, но врет) |
| `index.html:15–19` | `title="Память (⌘⇧M)"` и т.п. — 5 мест | средняя |
| `src-tauri/tauri.conf.json` | секция `bundle.macOS` + `icon.icns`/`icon.ico`, нет секции `linux` | низкая |
| `src-tauri/Info.plist` | маковский, для Linux не используется | не трогать |
| `src-tauri/src/tools/catalog.rs`, `SWIFT_OLD/...` | генератор `scripts/gen_catalog.py` читает Swift-исходник | см. A3 |

Отдельно: **`#[cfg(target_os = ...)]` в `src-tauri/src` нет вообще** — ни одного. Rust-часть
уже платформонезависима кроме перечисленного. Есть только `#[cfg(windows)]` / `#[cfg(not(windows))]`
в `tools/mod.rs:1556–1559` (`ps`/`tasklist`), `1760–1781` (`cmd`/`sh`) — это правильно и
работает.

### 3.4. Лимиты одного прогона — что где зашито

Проверено чтением кода; знать обязательно, потому что агент в них упирается на живых
задачах (при переезде он встал именно на первом).

| Лимит | Где | Значение | Что это значит на практике |
|---|---|---|---|
| Суммарный вывод всех инструментов за прогон | `agent.rs:21` `RUN_OUTPUT_BUDGET` | **160 000 символов** | Хардкод. `AgentLoop::new` ставит `run_output_budget = RUN_OUTPUT_BUDGET`; в `lib.rs` (1288, 1552, 2158) его никто не переопределяет, в `settings.json` он не выведен. Исчерпан → модель получает `RUN_OUTPUT_STUB`; частичный остаток → обрезка `[обрезано: бюджет прогона]` (`agent.rs:221–228`) |
| Один результат инструмента | `agent.rs:217` `tool_content` | 30 000 символов | `take(30_000)` **до** всякого бюджета — два больших чтения подряд уже режутся |
| Шаги петли | `agent.rs:20` `MAX_STEPS` = 300 | **в Tauri выключен** | Во всех трёх точках создания петли `agent.max_steps = None`. В Swift было `var maxSteps: Int? = 300` и `nil` ставился только для пользовательского чата — тут снят везде |
| `bash` | `tools/mod.rs:783` | 20 000 / 200 000 символов | `max_output: true` поднимает потолок |
| `fs_read` селектор | `tools/mod.rs:2427` | 20 000 строк | 2 000 на один диапазон (`SELECTOR_OPEN_LIMIT`) |
| Индексация workspace | `tools/workspace_index.rs:25` | 3 000 файлов | 1200 символов на чанк |

**Рекомендация (ядро, без слова Миши не делать):** вывести `run_output_budget` хотя бы в
env, как уже сделано для `HARNESS_OLLAMA_URL`/`HARNESS_OLLAMA_EMBED_MODEL`
(`embeddings.rs:46–50`), — `HARNESS_RUN_OUTPUT_BUDGET`. На 160 КБ пять-шесть больших
чтений/грепов заканчиваются заглушками посреди работы, а пользователь видит, что агент
«перестал делать». Взводить ли `max_steps` — отдельный вопрос: в Tauri его сняли
сознательно, обратно ставить только по решению Миши.

---

## 4. Фаза A — быстрые правки, без бэкенда

Делать первыми: это часы работы, а «браузер» и «что за ОС» модель чувствует сразу.

### A1. `browser` — искать движок в системе (10 строк)

`src-tauri/src/tools/browser_cdp.rs`, функция `browser_executable(data_dir)`:

Сейчас: env `HARNESS_BROWSER_BIN` / `HARNESS_CHROME_BIN` → и всё, дальше `.app`-бандл.

Добавить после env-проверки обход **PATH** в таком порядке:

```
google-chrome-stable, google-chrome, chromium, chromium-browser, chrome
```

плюс на всякий случай типовые абсолютные пути `/usr/bin/...`, `/snap/bin/chromium`.
На машине есть `/usr/bin/chromium` и `/usr/bin/google-chrome`.

Плюс:

- `browser_cdp.rs:119` — переписать текст ошибки: вместо «не найден в
  `HarnessBrowser.app`» написать «не найден: перечислены проверенные пути и подсказка
  `HARNESS_BROWSER_BIN`, `HARNESS_CHROME_BIN`»;
- `cdp_hint()` — оставить, он полезный; упомянуть, что на Linux профиль можно
  переиспользовать (`~/.config/google-chrome` и т.п. — писать в `data_dir/browser-profile`,
  как сейчас);
- тест `tests/port_gaps_test.rs:238` (`browser_cdp_missing_engine_returns_hint...`) должен
  продолжать падать «на отсутствии движка» — проверь, что после правки он всё ещё проходит:
  он вызывает `browser_cdp::launch_arguments` и ждёт ошибку с `--remote-debugging-port=9222`,
  поиск по PATH на temp-каталоге к этому не относится.

### A2. Подсказки клавиш — по платформе

Два варианта, выбрать **первый**:

- **A2a (рекомендую):** в `src/main.ts` определить один раз
  `const MOD = navigator.platform.toLowerCase().includes("mac") ? "⌘" : "Ctrl+";`
  и подставлять во все 5 мест палитры: `Ctrl+⇧M`, `Ctrl+,`, `Ctrl+⇧P`, `Ctrl+⇧K`, `Ctrl+K`
  и в пустой экран (`line 844`).
- **A2b:** просто заменить `⌘` на `Ctrl+` в `src/main.ts` и `index.html` (5 `title`).
  Меньше кода, но маковская сборка начнёт врать.

Обработчик клавиш (`main.ts:2160`, `event.metaKey || event.ctrlKey`) **не трогать** — он
уже кросс-платформенный.

### A3. Описания инструментов — убрать маковскую лексику

`src-tauri/src/tools/catalog.rs` помечен «@generated by scripts/gen_catalog.py»,
генератор читает `SWIFT_OLD/Core/Agent/ToolDefinitions.swift` (его трогать нельзя).
Поэтому:

**Рекомендуемый путь:** в `scripts/gen_catalog.py` добавить словарь замен
(`, , по позиции в тексте`) и прогнать `python3 scripts/gen_catalog.py`. Замены
делать **нейтральными по ОС** (чтобы маковская часть не поехала):

| Было | Стало |
|---|---|
| `AX tree` | `accessibility tree` |
| `Needs Accessibility` / `Needs the Accessibility grant` | `Needs accessibility access` |
| `AX tree, search, press or focus by path` | `Accessibility tree, search, press or focus by path` |
| `TCC` / `System Events is refused by TCC` | `system permissions` |
| `Run macOS Shortcuts by name (list, run, view)` | `Run host automation shortcuts by name (list, run, view)` |
| `Run AppleScript or JXA against an application dictionary` | `Run a host automation script (macOS: AppleScript/JXA; Linux: shell) against an application` |
| `Vision` (OCR) | `host OCR engine` |
| `cmd+v` | `paste combo` |
| `Mission Control`, `Stage Manager`, `Spaces` | `virtual desktops` (для Linux — рабочие столы Cinnamon) |
| `Spotlight index` | `system file index` |
| `LaunchAgents`, `Login item`, `launch agents` | `autostart entries`, `autostart item` |
| `Time Machine` | `backup status` |
| `Notification Center` | `notification center` |
| `screen points` | `screen coordinates` |
| `DMG` | `disk image` |
| `bundle id` | `app id` |
| `SIP` | `system protection` |
| `Apple`, `Finder`, `Safari` в примерах | `файловый менеджер`, `браузер` |

Не переименовывать сами **имена** инструментов (`spotlight`, `launchd`, `app_script`,
`shortcut`) — на них завязаны `tests/parity.rs`, история вызовов и промпт. Они остаются
как есть, меняется только человеческий текст описания.

После генерации обязательно убедиться, что сохранены инварианты, которые проверяют тесты:

```rust
// tests/parity.rs:114-120
assert_eq!(ToolRegistry::exposure_counts(), (15, 11, 64));
assert_eq!(registry.schemas().len(), 26);
assert_eq!(ToolRegistry::all_schemas().len(), 90);   // 88 из catalog + 2 extra (ask, learn)
```

и `tools/mod.rs:2589`: `assert_eq!(DEFINITIONS.len(), 88);`

### A4. Системный промпт — «on macOS»

`src-tauri/src/prompts/system.txt` (123 строки, 10 926 байт) и **`tests/parity.rs:11-17`
пиннит его sha256 `c9096883…` и длину**. Менять файл — значит разломать тест, и наоборот.

**Рекомендуемый путь (без ломки теста и без маковского вранья):** файл не менять.
В местах, где промпт собирается (`lib.rs:1244`, `1482`, `2102` — `let mut system =
prompts::SYSTEM_PROMPT.to_string();`), сразу после делать

```rust
let system = system.replacen("running natively on macOS", "running natively on Linux", 1);
```

и следом добавлять блок платформы (рядом с `append_project_context` / `append_prompt_settings`):

```
# Среда
ОС: Linux Mint 27 (Ubuntu 26.04 base), ядро 7.0.0-56-generic
Сессия: Wayland (Xwayland :0), композитор Cinnamon/Muffin
Доступно: notify-send, wl-clipboard, ydotool, cinnamon-screenshot, nmcli, ss,
          loginctl, brightnessctl, plocate, AT-SPI (pyatspi), xdg-open/gio
Недоступно: список окон (Wayland), чтение центра уведомлений, яркость внешних
          мониторов (нет ddcutil), OCR (нет tesseract, пока не поставлен)
```

Состав блока **= правда**. Список «Доступно/Недоступно» лучше формировать на месте, а не
хардкодить: `platform::current().permissions()` уже будет возвращать эту сводку — её текст
и вставлять.

Альтернатива (если решишь менять файл напрямую) — тогда обновить `parity.rs` и написать
в коммите, что промпт осознанно изменён. Но первый путь чище: тест продолжает ловить
несанкционированные правки промпта.

### A5. Мелочи в репозитории

- `p_edp.png` (32 КБ, untracked) — удалить.
- `tools/dup_panels.py` (untracked) — перенести в `~/.local/bin/` или удалить; в
  репозитории ему делать нечего.
- `tauri.conf.json` — см. фазу C.

---

## 5. Фаза B — Linux-бэкенд `PlatformOps`

### 5.1. Как встроить, не сломав шов

Сейчас:

```rust
// src-tauri/src/platform/mod.rs
static PORTABLE: UnimplementedPlatformOps = UnimplementedPlatformOps;
pub fn current() -> &'static dyn PlatformOps { &PORTABLE }
```

Что сделать:

1. Добавить модуль `src-tauri/src/platform/linux.rs`, подключить его в `mod.rs` под
   `#[cfg(target_os = "linux")]`.
2. `current()` — `#[cfg(target_os = "linux")]` отдаёт `&LINUX`, иначе `&PORTABLE`.
   `UnimplementedPlatformOps` **оставить** (нужен для не-Linux сборок и тестов).
3. **Проблема, которую надо решить осознанно:** методу нужен `data_dir` (куда писать
   скриншоты, где профиль браузера), но в трейте 18 методов — и ни один не получает
   путей. Варианты:
   - **рекомендуемый:** добавить в трей методов с дефолтной реализацией:
     `fn configure(&self, data_dir: &Path) {}` (или `init`), вызывать один раз при старте
     в `lib.rs` там, где `AppState { data_dir }` собирается; Linux-реализация кладёт путь
     в `OnceLock<PathBuf>`. Тогда трей остаётся совместимым с заглушкой, а тесты могут
     вызывать `configure(tempdir())`;
   - альтернатива: `std::env::var("HARNESS_DATA_DIR")` / `$HOME/HARNES_S_DATA` внутри
     `linux.rs` — проще, но дублирует `storage::data_dir()` (а она уже умеет override!).
     Тогда лучше **вызвать** `crate::storage::data_dir()` напрямую — это самый дешёвый и
     неломающий путь. Использовать его, если не хочется трогать трей.
4. Трей синхронный. Все вызовы утилит — `std::process::Command` с **таймаутом ≤ 3 с**
   (кроме `ping`: `count` задаёт время, лимит 10 с). `tokio::process` тут не нужен: методы
   синхронные. Если операция потенциально длинная (`ydotool` с паузами, `nmcli` scan) —
   ограничивать `count`/`timeout_ms` и возвращать ошибку «не успел», а не висеть.
5. Общий помощник `run(cmd, args) -> Result<(String, String)>` + разбор JSON
   (`serde_json` уже есть, `ip -j`, `lsblk -J`, `nmcli -t` — всё даёт машиночитаемое).
6. Никаких `sh -c` с подстановкой пользовательского ввода. Аргументы — только массивами.

### 5.2. Таблица реализации: метод трейта → что делать

Формат: **метод** — что уже есть, какие действия инструмента закрываются, чем.
«Отказ» = вернуть `PlatformError` с внятным текстом (на русском, как остальные).

#### `name()`
`"linux-mint-wayland"` + версия сессии. Используется в отчётах.

#### Система и права: `permissions()`, `system_report()`

- `permissions()` → сводка «что доступно»: тип сессии (`XDG_SESSION_TYPE`,
  `WAYLAND_DISPLAY`, `DISPLAY`), наличие каждой утилиты из списка 2.1, доступ к
  `/dev/uinput`, статус `at-spi-dbus-bus`, статус `ydotoold`, статус Clash/прокси.
  На маке это TCC-грант, здесь аналог — «какие утилиты и права есть». Тот же текст
  уходит в промпт (см. A4).
- `system_report()` → секции из каталога (`info, cpu, memory, power, load, disk,
  volumes, processes`):
  - `info` — `/etc/os-release` (`PRETTY_NAME`), `uname -r`, `nvidia-smi --query-gpu=…`,
    `hostnamectl`, uptime;
  - `cpu` — `/proc/cpuinfo` (модель, кол-во), `/proc/loadavg`, `lscpu -J`;
  - `memory` — `/proc/meminfo` (всего/доступно/swap), `free -b`;
  - `power` — `upower -d` (BAT1: MSI BIF0_9), `powerprofilesctl get` (если служба
    `power-profiles-daemon` активна — проверить!);
  - `load`, `disk` — `df -h`, `lsblk -J`; `volumes` — то же по `MOUNTPOINT`;
  - `processes` — `ps -eo pid,ppid,rss,%cpu,comm --sort=-rss | head`;
  - `sensors` — `sensors` (есть).
  Действие `tcc_panels` — **отказ** с текстом «на Linux нет TCC, панелей разрешений нет;
  см. `permissions`».

#### `file_index_search()` → `spotlight`

`plocate -b -n <limit> <query>`, затем фильтр по `scope`:
`home` → префикс `$HOME`, `computer` → всё, `network` → **отказ** (нужен отдельный
индекс), абсолютный путь → префикс этой папки. Формат ответа как на маке: путь, размер
(`stat`), дата, тип.

**Обязательно проверить до реализации:** покрывает ли `plocate.db` домашний каталог
(см. 2.2). Если `PRUNEPATHS` в `/etc/updatedb.conf` его режет — добавить в ТЗ-пункт
настройки машины: поправить `PRUNEPATHS` и `sudo /etc/cron.daily/plocate`. Если и после
этого пусто — писать в `permissions()`, что индекс не покрывает home, и не делать вид,
что поиск работает.

#### `notify()`

- `send` → `notify-send -a HARNESS-S -u normal <title> <body>` (лимит длины — 500 симв.,
  обрезать).
- `read` / `dismiss` / `clear` → **исследовать** `org.x.NotificationMonitor` /
  `xapp-sn-watcher` (в системе запущен). Если API чтения истории нет — честный отказ:
  «на Linux центр уведомлений не отдаёт историю через D-Bus». Пустых успехов не делать.

#### `clipboard()`

- Wayland (`WAYLAND_DISPLAY` есть): `wl-copy` (write), `wl-paste --no-newline` (read),
  `wl-paste --list-types` (types), `wl-copy --clear` (clear).
- X11: `xclip -selection clipboard -i/-o` и `-l` для типов.
- Обязательно: не логировать содержимое; лимит на чтение (например 200 КБ, дальше
  «обрезано»); при `write` без `text` — ошибка.
- Внимание: `wl-copy` держит процесс-демон; запускать с `stdout/stderr` в `null`,
  иначе читалка подвиснет.

#### `mouse()`

Wayland → `ydotool` (`ydotoold` в `systemd --user`, сокет `$XDG_RUNTIME_DIR/.ydotool_socket`,
юнит `ydotoold.service` **надо добавить**, он сейчас `inactive`, `/dev/uinput` пользователю
доступен — уже в группе `input`).

Действия каталога: `move, click, double_click, right_click, drag, scroll`.
- `mousemove` с абсолютными координатами (проверить флаги `ydotool 1.0.4`: `-a`/`--absolute`);
- `click 0xC0` = левая, `0xC1` = правая; `double_click` = два `click 0xC0`;
- `drag` = move(зажать?) — в ydotool отдельной «зажать/отпустить» нет: держать кнопку нужно
  `click 0x40` (down) / `click 0x80` (up) — **проверить на 1.0.4**;
- `scroll` — `ydotool mousemove_relative`/`click 0x8`/`0x10` по колесу, либо `mousemove -w`;
  если не выходит — честный отказ.

**Координаты — самое больное место.** `ydotool` абсолютные координаты считает в своих
единицах (виртуальное устройство, диапазон 0..32767 по умолчанию в uinput?). Надо
проверить, что `move x=640,y=400` реально попадает в пиксель при 3 мониторах и масштабах
1.5/2.0/2.0. Если расхождение кратно — пересчитывать через раскладку из
`DisplayConfig.GetCurrentState` (суммарные размеры в логических пикселях). Итог
задокументировать в комментарии и проверить на `ui tree` → `click` по узлу.
X11-сессия → `xdotool mousemove/click/…` как fallback (на этой машине не нужен, но дешево).

#### `keyboard()`

- `type` — `ydotool type -- "<text>"`. **Риск:** `ydotool` печатает по keymap, и кириллица
  может не пойти (нужна локаль RU в раскладке и, возможно, `--key-delay`). Проверить
  первым делом: напечатать «Привет, это тест» в GTK-приложении.
  **План Б (обязательный):** `wl-copy` текста + `ydotool key 29:1 47:1 47:0 29:0`
  (Ctrl+V) — работает всегда и для любого Unicode. Если `type` не умеет кириллицу —
  оставить `type` только для ASCII, а для не-ASCII прозрачно использовать план Б и
  написать об этом в ответе.
- `key` — словарь (`return, tab, escape, arrows, f1..f12`) → скан-коды ydotool
  (`28, 15, 1, 103/105/106/108, 59..68`). Проверить по факту.
- `combo` — `ctrl+shift+4` → последовательность `key X:1` … `X:0`; `cmd` на Linux = `ctrl`.
- `expect_frontmost` — на Wayland «активное окно» не узнать ⇒ **игнорировать нельзя**,
  надо вернуть честную ошибку: «expect_frontmost не поддерживается под Wayland»; либо
  проверять через AT-SPI (`STATE_ACTIVE` у приложения) — это работает для AT-SPI-app.

#### `ui()`

Самое дорогое и самое ценное. Источник — **AT-SPI2**, уже работающий.

Рекомендуемая архитектура: маленький helper на Python (`platform/linux/atspi_helper.py`,
python3 + pyatspi уже стоят в системе; **питон не бандлить в deb**, это системная
зависимость) — он печатает JSON в stdout, Rust читает и разбирает. Причина: в Rust AT-SPI
тянуть нечем (нет `atspi`-крейта в зависимостях, а новые зависимости запрещены — см. 1.5;
единственный крейт `zbus` тоже пришлось бы добавлять). Python-хелпер — не новая зависимость,
а использование уже установленного.

Хелпер должен уметь:

- `tree --app NAME|--pid N|--front --depth D --max-nodes N` → узлы
  `{path:[i,j,k], role, name, states, bounds{x,y,w,h}, children_count}`;
- `find --query S [--regex] --limit N` → узлы;
- `click --path …` / `set_value` / `focus` → через AT-SPI-интерфейсы `Action`, `Value`,
  `Component.grabFocus()`; отказы (нет интерфейса) → понятная ошибка;
- `menu_list` / `menu_click` — через AT-SPI у панели Cinnamon
  (`cinnamon application` в дереве есть, но её меню — апплеты, доступность может отсутствовать;
  **проверить**, и если меню не читается — честный отказ «глобальное меню Cinnamon недоступно
  через AT-SPI», а не пустой список).

Ограничения (написать в описании и в ответе инструмента):
- окна нативных Wayland-приложений перечисляются AT-SPI как приложения, а не окна;
  заголовок окна и `window_id` — где есть, брать из `STATE_ACTIVE`/`STATE_FOCUSED` и
  координат;
- Cinnamon-панель, апплеты и десктоп — доступны частично;
- `screenshot` / `zoom` / `highlight` внутри `ui` — делегировать в `screenshot` (см. ниже),
  `zoom` = скрин + кроп по bounds, `highlight` — рисовать прямоугольник через
  `cinnamon-screenshot` + локальную обработку `image` или просто вернуть bounds (проще,
  честнее и без зависимостей).

#### `apps()`

- `open` → `xdg-open <target>` (URL, файл) или `gtk-launch <id>` (app id).
- `list` → **честная оговорка**: полноценного списка окон нет (см. 2.2).
  Разумный вариант — `systemd-cgls`/`ps -eo pid,comm` + разбор `.desktop` через
  `gtk-launch`? Нет: для `list` возвращать то, что реально знает AT-SPI-реестр
  (список приложений с доступностью) **и** добавить строку-оговорку «окна Wayland не
  видны; см. windows».
- `activate`, `hide` → на Wayland нет; отказ. (Можно попробовать `wmctrl -a` только для
  Xwayland-приложений и честно писать «применено к Xwayland-окну».)
- `quit` → по `pid` `kill -TERM` (нужен `confirm: true`), по имени — `pkill -f` только с
  `confirm`.

#### `windows()`

Действия: `list, apps, move, resize, minimize, close, fullscreen, to_display, spaces,
move_to_space, mission_control, stage_manager`.

Реальность Cinnamon-Wayland: Muffin не отдаёт список окон, нет протокола
foreign-toplevel. Поэтому:

- `list`, `move`, `resize`, `minimize`, `to_display` → **отказ** с текстом: «Cinnamon
  Wayland не публикует список окон; управление окнами недоступно (работает только в
  X11-сессии)». Дополнительно можно поддерживать Xwayland-окна через `wmctrl -lG` с
  пометкой «только X11».
- `close` — по `pid` из `apps.list` (kill, confirm).
- `fullscreen` — через AT-SPI (`STATE_…`)/`ydotool key`? Только как «отправить F11» — не
  делать вид, что это «сделать окно полноэкранным».
- `spaces` — рабочие столы Cinnamon: можно через `wmctrl -n` только X11; через AT-SPI —
  сомнительно. Скорее всего — отказ.
- `mission_control` / `stage_manager` — **отказ** (аналогов нет; описание в каталоге
  переделать на «виртуальные рабочие столы»).

**Важно:** отказы — это нормальный результат. Главное, чтобы `list` не возвращал пустой
список как успех.

#### `display()`

Источник истины — `org.cinnamon.Muffin.DisplayConfig` (`GetCurrentState`,
`ApplyMonitorsConfig`) через `busctl --user`/`gdbus`. Чтение (`list`) допустимо делать и
через `xrandr --listmonitors`, но лучше один путь — DBus.

Действия: `list, set_mode, arrangement, mirror, rotate, night_shift, restore_last`.
- `list` — коннекторы, режимы, текущий режим, масштаб, поворот, позиция (из
  `GetCurrentState`, где `(ssss)` = коннектор, вендор, продукт, серийник, `(siiddada{s}v)`
  = текущий режим с шириной/высотой/refresh/масштабом/трансформом/positией).
- `set_mode` / `arrangement` / `rotate` / `mirror` — собрать `a(iiduba(ssa{sv}))` и
  вызвать `ApplyMonitorsConfig(seq, persistent=1, …)`. **Уже проверено руками:**
  так менялся масштаб; сигнатура в 2.2. Нужен `confirm: true` (каталог требует).
  Ошибка валидации масштабов: Cinnamon принимает **только** 1, 1.25, 1.5, 2 —
  1.75/1.6/1.7/1.8 отбиваются «Scale not valid for resolution». Если пользователь
  просит недопустимый — вернуть список доступных, а не молча подставить другой.
- `night_shift` → `gsettings get/set org.cinnamon.settings-daemon.plugins.color`
  `night-light-enabled` / `night-light-temperature` (схема есть, сейчас `false`).
- `restore_last` → сохранять раскладку в `data_dir/settings.json` при каждом успешном
  применении и восстанавливать из неё. «Последняя» может быть недоступна (монитор
  отключён) → ошибка с перечнем.

#### `power()`

Действия: `status, sleep, lock, display_off, caffeinate, low_power, brightness, volume,
mute, media, audio, restart, shutdown`.

- `status` — `upower -d` (BAT1), `powerprofilesctl get`, `cat /sys/class/power_supply/BAT1/capacity`;
- `sleep` → `systemctl suspend` (`confirm: true`? каталог требует confirm для
  разрушительных — sleep/restart/shutdown да);
- `lock` → `cinnamon-screensaver-command -l`;
- `display_off` → проверить `org.cinnamon.SettingsDaemon.Power.Screen` (там есть
  `Brightness`, и, вероятно, `SetBrightness`); fallback `xset dpms force off`
  (под Xwayland может не сработать — проверить, иначе отказ);
- `caffeinate` → `systemd-inhibit --what=idle:sleep --who=HARNESS-S --why="…"
  --mode=block` и держать/убивать по id из `power status`? Проще: поднять
  `systemd-inhibit … sleep infinity` в фоне и запомнить pid; `value=off` — убить.
  Проверить, что `systemd-inhibit --list` показывает наш inhibit;
- `low_power` → `powerprofilesctl set power-saver|balanced` (проверить, активна ли служба);
- `brightness` → `brightnessctl -d amdgpu_bl2 set <0..100>%` (видит `amdgpu_bl2`,
  max 65535). Внешние мониторы — **отказ** «нет ddcutil»;
- `volume`, `mute` → `wpctl set-volume @DEFAULT_AUDIO_SINK@ <v>%`, `wpctl set-mute`;
  `audio` → `pactl list sinks`/`wpctl status`;
- `media` → `playerctl` (**не установлен**, apt 2.4.1) — либо поставить, либо честный
  отказ «playerctl не установлен»; не выдумывать;
- `restart`, `shutdown` → `systemctl reboot` / `systemctl poweroff`, только с
  `confirm: true`.

#### `network()`

Действия: `ports, interfaces, dns, ping, http, wifi, discover, vpn, proxy`.

- `ports` → `ss -tulpnH` (нужен `sudo`? без него `-p` показывает только свои процессы —
  писать в ответе, что чужие процессы не видны), фильтр по `port`/`filter`;
- `interfaces` → `ip -j addr` + `ip -j link`;
- `dns` → `resolvectl status --no-pager` (или `resolvectl dns`);
- `ping` → `ping -c <count> -W <sec> <host>`, парсить rtt;
- `http` → `curl -sS -o /dev/null -w '%{http_code} %{time_total}' [-X method] [-H …]`
  **с учётом системного прокси** (Clash на 7897, локальная сеть в ignore): уважать
  `HTTP(S)_PROXY`/`gsettings org.gnome.system.proxy`, но при цели в 127.0.0.1/10.x/192.168.x
  ходить напрямую (`--noproxy`). Секреты в заголовках (`secret_alias`) брать из
  `secret_get` и не печатать;
- `wifi` → `nmcli -t -f … device wifi list` (scan), `nmcli -f GENERAL.STATE …
  device show wlp3s0`, подключение — `nmcli device wifi connect <ssid> password <pw>`
  с паролем из секрета, `confirm: true`;
- `discover` → `avahi-browse -art --parsable`;
- `vpn` → `nmcli connection show --active` (тип vpn), плюс `ip -j tun`/`wg show`
  если поднят; **отдельно**: Clash Verge (`verge-mihomo`) — если активен, написать об этом
  («VPN нет, есть прокси-клиент Clash на 7897»);
- `proxy` → `gsettings get org.gnome.system.proxy mode`, `… .http host/port`,
  `env | grep -i proxy`, и признак, что ядро михомо слушает 7897 (`ss -ltnp | grep 7897`).

#### `autostart()` → инструмент `launchd`

- `login_item on|off` → создать/удалить `~/.config/autostart/harness.desktop`
  (содержимое — см. фазу C), проверить `desktop-file-validate`;
- `agents list` → `systemctl --user list-units --type=service --no-pager` +
  список `~/.config/autostart/*.desktop` + `~/.config/systemd/user/*.service`; фильтр
  по подстроке, лимит;
- `tm_status`, `tm_list`, `tm_exclusions` → **отказ**: «Time Machine нет; на Linux
  бэкапы делает Timeshift, он не настроен». Если когда-нибудь поставят Timeshift —
  отдельной задачей.

#### `script()` → `app_script`, `shortcut`

- `lang = "sh" | "bash"` → `bash -lc <source>` с таймаутом (10 с), вывод обрезать.
- `lang = "applescript" | "jxa"` → **отказ**: «AppleScript/JXA на Linux нет; передай
  language: sh». Обрати внимание: `shortcut` в `tools/mod.rs:1440` **всегда** подставляет
  `applescript` — то есть на Linux он гарантированно падает. Поправить: если `name`
  передан без `source` — либо `bash -lc`, либо лучше сделать явный отказ с подсказкой;
  но чтобы `shortcut` не был мёртвым, разумно трактовать `shortcut(action=run,
  name=…)` как «запустить одноимённый `.desktop`-файл» через `gtk-launch`, а `list` —
  как список `.desktop` в `/usr/share/applications` и `~/.local/share/applications`
  (у Cinnamon есть меню, `gtk-launch` есть). Это честная аналогия «Shortcuts» — и,
  в отличие от AppleScript, реально работает. Описание в каталоге поправить.

#### `ocr()` → `ocr`

`tesseract` не установлен (apt `tesseract-ocr` 5.5.0 + `tesseract-ocr-rus`).
Вариант по умолчанию: **честный отказ** «tesseract не установлен: `sudo apt install
tesseract-ocr tesseract-ocr-rus`». Если Миша разрешит поставить — реализовать
`tesseract <path> stdout -l rus+eng --psm 3`, а `coords=true` через `tsv`-вывод;
`hit=true` — пересчитать центры боксов в координаты монитора (как на маке).
До установки не притворяться.

#### `screenshot()`

Действия каталога: полный экран, окно (`window_id` / `window` по подстроке заголовка),
`clip {x,y,w,h}`, `scale_down`, `max_height`, `save_to`, `stream` + `duration_ms` +
`interval_ms`.

- Полный экран: `cinnamon-screenshot -f <tmp.png>` (проверено) **или**
  `org.cinnamon.Screenshot.Screenshot(include_pointer=false, interactive=false, file=…)`
  через DBus; второй путь предпочтительнее — не зависит от CLI-реализации.
- Окно по id: `ScreenshotWindowById(t id, …)`; по подстроке заголовка — тут проблема:
  на Wayland списка заголовков нет (см. `windows`), поэтому `window: "..."` → отказ
  «поиск окна по заголовку недоступен под Wayland».
- Область (`clip`) — снимать полный экран и **обрезать в Rust** крейтом `image` (он уже
  в зависимостях). Аналогично `scale_down`/`max_height` — ресайз в Rust, не в CLI.
- Вывод — файл в `data_dir/artifacts/screenshots/<timestamp>.png` (или `save_to`, если
  задан и путь в пределах разрешённых). Возвращать путь строкой (как ждёт `image_read`).
- `stream`/`interval_ms` — цикл снимков с паузой; ограничить `duration_ms` сверху
  (например 10 с) и числом кадров (≤ 20), иначе это способ повесить агента.
- Масштабирование координат: `DisplayConfig.GetCurrentState` отдаёт **логические**
  размеры; снимок — **физические** пиксели (3 монитора, масштабы 1.5/2.0/2.0).
  При `clip` и `hit` пересчитывать координаты по масштабу монитора. Прописать явно
  в коде и проверить: снимок `clip` 100×100 в углу монитора должен дать кроп ровно
  этого участка.

### 5.3. Честные отказы — сводка

Эти вещи на Cinnamon-Wayland **не работают**, и это нужно принять, а не имитировать:

| Что | Почему | Что вернуть |
|---|---|---|
| список окон / активация / перекрытие | Muffin не публикует окна, foreign-toplevel нет | ошибка + подсказка «только X11-сессия» |
| `expect_frontmost` | «активное окно» недоступно | ошибка |
| чтение центра уведомлений | D-Bus API истории нет | ошибка (если исслед. не подтвердит) |
| яркость внешних мониторов | нет `ddcutil` | ошибка + команда установки |
| Mission Control / Stage Manager | аналогов нет | ошибка |
| AppleScript / JXA | нет | ошибка + «передай language: sh» |
| Time Machine | нет | ошибка |
| OCR | нет `tesseract` | ошибка + команда установки |
| `files dmg_mount` | DMG на Linux не монтируется | ошибка (ISO — `udisksctl loop-setup`, отдельной задачей) |

---

## 6. Фаза C — сборка, пакет, автозапуск

### 6.1. `tauri.conf.json`

Сейчас (незакоммичено): `targets: "deb"`. Что добавить:

```jsonc
"bundle": {
  "active": true,
  "targets": "deb",
  "linux": {
    "deb": {
      "depends": [
        "libwebkit2gtk-4.1-0", "libgtk-3-0", "libayatana-appindicator3-1",
        "xdg-utils", "libnotify-bin"
      ]
    }
  },
  "macOS": { ... }          // оставить, для Linux-сборки не мешает
}
```

- `icon.icns` / `icon.ico` из `icon` убрать нельзя без ломки mac-сборки — оставить,
  Tauri на Linux игнорирует (в deb попали png-иконки — это видно по `dpkg -L harnes-s`).
- Проверить, что `pnpm tauri build` кладёт в deb то же, что сейчас:
  `/usr/bin/harness-tauri`, `/usr/share/applications/HARNES-S.desktop`,
  `/usr/share/icons/hicolor/*/apps/harness-tauri.png`, `/usr/lib/HARNES-S/gstreamer-1.0`.
  `.desktop` сейчас с `Categories=` **пустым** — стоит `Categories=Utility;Development;`
  и `Keywords=harness;agent;assistant;` (шаблон `bundle.linux.deb.desktopTemplate`,
  либо пост-патч — но шаблон чище).
- `StartupWMClass=harness-tauri` оставить (иначе иконка в панели не привяжется).

### 6.2. Версия

Поднять `2.10.1` → `2.11.0` в трёх местах: `package.json`, `src-tauri/Cargo.toml`,
`src-tauri/tauri.conf.json` (и `Cargo.lock` подтянется при сборке). Коммит — «выпустить
2.11.0» отдельно от кода.

### 6.3. Сборка

`src-tauri/target/` и `dist/` удалены при чистке диска — **сборка с нуля**.

```bash
cd ~/Документы/MY_PROJECTS_REPOSITORY/S-Projects/S-Harnes-S
pnpm install            # node_modules есть, но на всякий случай
pnpm build              # tsc && vite build → dist/
pnpm tauri build        # release, lto=true, codegen-units=1 → долго (десятки минут)
```

Профиль `release`: `lto = true`, `codegen-units = 1`, `opt-level = 3`, `panic = "abort"`,
`strip = true` — это осознанно медленная сборка. Не менять, не отключать LTO ради
скорости сборки: бинарь должен быть компактным.

Пакеты, которые могут понадобиться (проверены как доступные в apt):

```
tesseract-ocr, tesseract-ocr-rus   (если Миша разрешит OCR)
playerctl                          (media)
wtype                              (опционально, если ydotool не устроит)
```

Ставить **только по согласованию** — молча ничего не доустанавливать.

### 6.4. Автозапуск

Сейчас у HARNES-S автозапуска нет **вообще** (на маке был login item, при порте
потерялся). Добавить:

- файл `~/.config/autostart/harness.desktop`:

```ini
[Desktop Entry]
Type=Application
Name=HARNES-S
Exec=/usr/bin/harness-tauri
Terminal=false
X-GNOME-Autostart-enabled=true
X-GNOME-Autostart-Delay=8
StartupNotify=false
```

Задержка 8 с — чтобы Clash Verge (он стартует с delay=5) успел подняться раньше и агент
не пытался ходить к провайдеру напрямую. Проверить `desktop-file-validate`.
- `launchd login_item on|off` из фазы B должен создавать/удалять именно этот файл.
- Отдельного `systemd --user` юнита **не делать**: это GUI-приложение, оно должно жить в
  сессии. `systemctl --user` — только для `ydotoold` (см. ниже).

`ydotoold.service` (user):

```ini
[Unit]
Description=ydotoold virtual input daemon
After=graphical-session.target

[Service]
ExecStart=/usr/bin/ydotoold --socket-path=%t/.ydotool_socket --socket-own=%U:%G
Restart=on-failure

[Install]
WantedBy=default.target
```

`systemctl --user enable --now ydotoold` — и `ydotool` заработает (сокет
`$XDG_RUNTIME_DIR/.ydotool_socket`, 0600).

### 6.5. Трей: иконка в панели и «закрыть» = свернуть

Требование Михи: крестик не завершает HARNES-S — окно просто пропадает, процесс живёт
в фоне; в панели висит иконка приложения; клик по иконке возвращает окно на передний
план; выход — только отдельным действием.

Проверено на машине 31.12.2026:

- Панели Cinnamon 6.8.7, на всех трёх есть `systray@cinnamon.org` и
  `xapp-status@cinnamon.org`. `xapp-sn-watcher` (pl) держит имена
  `org.kde.StatusNotifierWatcher` и `org.x.StatusIcon.xapp_sn_watcher`, Clash Verge
  уже регистрирует свою SNI-иконку — значит трей в системе работает.
- В приложении трея **нет вообще**: ни `TrayIconBuilder`, ни `on_window_event`, ни
  `trayIcon` в `tauri.conf.json`. `lib.rs:2306` `run()` — только `.manage`, `.setup`
  (планировщик) и `.invoke_handler`.
- `Cargo.toml`: `tauri = { version = "2", features = [] }`. Крейты `tray-icon` 0.27.0
  и `muda` 0.22.3 уже в `Cargo.lock` (транзитивно от `tauri`), но бэкенд трея выключен.

**Главное — выбор бэкенда.** В `tray-icon` 0.27 на Linux два бэкенда:
`libappindicator` (по умолчанию) и `ksni`. В `libappindicator`-ветке
`TrayIconEvent::send` нет вообще — события клика шлют только `windows`, `macos` и
`ksni`. То есть при бэкенде по умолчанию клик по иконке до приложения не доходит
и «клик → окно» не сделать. Нужен `ksni`:

```toml
tauri = { version = "2", features = ["tray-icon", "linux-ksni", "image-png"] }
```

`image-png` нужен, чтобы загрузить иконку из PNG (`Image::from_bytes`); без него
остаётся только `default_window_icon()`, а это 512×512 `icons/icon.png` — для панели
жирно. Брать `icons/32x32.png`.

Особенности `ksni`, которые надо знать до реализации (иначе будете искать
несуществующий баг):

- `activate` → `TrayIconEvent::Click { button: Left }`; `secondary_activate` →
  `Click { button: Middle }` — **не Right**, это особенность 0.27.
- `menu_on_left_click` / `show_menu_on_left_click` на Linux **не поддерживаются**.
- `ksni` тянет `zbus 5`, `pastey 0.2`, `futures-util 0.3` — `zbus` и `pastey` уже в
  кэше cargo, сам crate `ksni` надо скачать (сеть до crates.io есть — проверено).
- Если включить и `libappindicator`, и `ksni`, cargo выдаст предупреждение и возьмёт
  `ksni`. Это нормально: `tauri` сам подмешивает `tray-icon/libappindicator`, снять
  это нельзя, feature не отключается.

**Меню и левый клик.** `xapp-sn-watcher` показывает dbusmenu по левому клику для
приложений, которых нет в `org.x.apps.statusicon left-click-activate-apps` (сейчас
там `['onboard']`). Значит:

- **вариант A (рекомендую):** иконка **без меню** — левый клик идёт как `Activate`
  → `Click { button: Left }` → показываем окно. Выход — пункт в самом окне и
  `harness-tauri --quit` / `pkill`;
- **вариант B:** меню из двух пунктов («Открыть HARNESS-S», «Выход») + добавить
  `HARNES-S` в `left-click-activate-apps`, тогда левый клик придёт как
  `Click { button: Middle }`, а меню откроется правым. Проверить руками, какое имя
  ждёт watcher (`xapp-sn-watcher` в терминале печатает, что видит) — это поле `Id`
  SNI-иконки, а его задаёт `tray-icon`, а не наше имя.

Выбор A или B — за Михой, но A проще и надёжнее; если нужен пункт «Выход» в панели
— B.

**Что писать.** В `run()` (`lib.rs:2306`), по аналогии с `on_window_event` из Tauri 2:

```rust
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{Manager, WindowEvent, image::Image,
            tray::{TrayIconBuilder, TrayIconEvent, MouseButton, MouseButtonState}};

static QUITTING: AtomicBool = AtomicBool::new(false);

fn show_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

// внутри tauri::Builder::default()
.on_window_event(|window, event| {
    if let WindowEvent::CloseRequested { api, .. } = event {
        if window.label() == "main" && !QUITTING.load(Ordering::SeqCst) {
            api.prevent_close();
            let _ = window.hide();
        }
    }
})
```

трей — в `.setup`:

```rust
let icon = Image::from_bytes(include_bytes!("../icons/32x32.png"))?;
let _tray = TrayIconBuilder::with_id("harness")
    .icon(icon)
    .tooltip("HARNES-S")
    .menu(&tauri::menu::Menu::new(app)?)   // ПУСТОЕ меню — обязательно, см. ниже
    .on_tray_icon_event(|tray, event| {
        if let TrayIconEvent::Click { button, button_state, .. } = event {
            if button_state == MouseButtonState::Up
                && matches!(button, MouseButton::Left | MouseButton::Middle)
            {
                show_main(tray.app_handle());
            }
        }
    })
    .build(app)?;
```

**Пустое меню — не украшение.** В исходниках Tauri (`tray/mod.rs:232`, `:254`) прямо
написано: «Linux: Sometimes the icon won't be visible unless a menu is set. Setting an
empty `Menu` is enough». Пустое меню ставится **один раз** и снять его потом нельзя
(`menu` в Tauri 2 на Linux не убирается). При варианте A меню пустое — левый клик
всё равно идёт как `Activate`.

(сигнатуры проверены по исходникам: `TrayIconBuilder::with_id`/`icon`/`tooltip`/
`on_tray_icon_event`/`build(&app)`, `Image::from_bytes` требует `image-png`,
`WindowEvent::CloseRequested { api }` + `api.prevent_close()`,
`WebviewWindow::show/hide/unminimize/set_focus`.)

**Выход из фона.** Пункт «Выход» (в окне или в трее) должен ставить
`QUITTING.store(true)` и звать `app.exit(0)` — `exit` не проходит через
`CloseRequested`, но флаг защищает от гонки. Убийство процесса системно
(`pkill harness-tauri`) должно оставаться рабочим.

**Старт в фоне (по желанию, но логично).** С автозапуска — не показывать окно:
`Exec=/usr/bin/harness-tauri --hidden` и в `run()` проверять
`std::env::args().any(|a| a == "--hidden")` → после `.setup` сразу `window.hide()`.
Без этого при входе в систему окно вылезает поверх всего.

**Чего не делать.** Не тащить `tauri-plugin-single-instance` и не изобретать свой
лок: повторный запуск при живом фоновом процессе просто поднимет второй экземпляр —
это отдельная задача, спросить Мишу. Не лезть в `systray`/`xapp-status` в
`~/.config/cinnamon` и не менять панели — они настроены (три панели, прозрачный фон).
Не вызывать `window.destroy()` вместо `hide()` — это снесёт webview и состояние
интерфейса.

**Проверка руками (обязательно):** (1) окно открыто → крестик → окно исчезло,
`pgrep -f harness-tauri` жив, в панели иконка; (2) клик по иконке → окно вернулось
и в фокусе; (3) свёрнутое окно (`minimize`) → клик тоже возвращает; (4) «Выход» →
процесса нет, иконки нет; (5) ребут/релогин → процесс поднялся сам, окно не висит
поверх (если включён `--hidden`).

---

## 7. Тесты и проверка

### 7.1. Автоматика

```bash
cd src-tauri
cargo test --release           # 90 тестов в tests/*.rs + 2 юнит-теста в tools/mod.rs
```

Текущее состояние тестов **не проверено** (после переезда не запускали) — первым делом
прогнать и зафиксировать базовую линию. Если что-то падает до наших правок — записать
в отчёт, не молча «починить» заодно.

Тесты, которые нельзя ломать (они пинят парити с Swift-версией):

- `tests/parity.rs:11` — sha256 и длина системного промпта (см. A4);
- `tests/parity.rs:114` — `exposure_counts() == (15, 11, 64)`, 26 схем в реестре,
  90 всего, `DEFINITIONS.len() == 88` (A3);
- `tests/port_gaps_test.rs` — browser, macro, journal, мыльные и прочие «дыры»;
- `tools/mod.rs:2589` — набор и порядок имён инструментов.

Добавить **новые** тесты (по образцу `port_gaps_test.rs`):

1. `platform_linux_reports_truthfully` — `permissions()` содержит `wayland` и имена
   найденных утилит, `name()` не `portable-stub`;
2. `platform_linux_honest_refusals` — `windows(list)`, `ocr`, `script("applescript")`,
   `power(brightness, display=1)` возвращают ошибки с внятным текстом (а не `Ok`);
3. `plocate_scope_filters_home` — при подставном `plocate` в `PATH` (фикстура-скрипт)
   проверяется фильтр `home` и `limit`;
4. `display_scale_validation` — 1.75 → ошибка со списком допустимых, 1.5 → ок;
5. `clipboard_roundtrip` и `screenshot_writes_png` — пометить
   `#[ignore = "требует живой графической сессии"]`, запускать руками.

### 7.2. Ручная проверка (обязательна — половина инструментов только в живую)

После установки новой сборки, в живой сессии, по одному:

| Инструмент | Проверка | Ожидание |
|---|---|---|
| `notify` | `notify send "тест"` | всплывает в панели |
| `clipboard` | write «Привет», read | «Привет»; `types` не пуст |
| `screenshot` | полный экран, потом `clip` 200×200 | PNG в `~/HARNES_S_DATA/artifacts/screenshots/`, кроп совпадает с областью |
| `keyboard` | `type "Привет, это тест"` в gedit | **кириллица** появляется (или сработал план Б) |
| `mouse` | `click` по координатам видимого элемента | попадание точное (3 монитора × масштабы!) |
| `ui` | `tree` в gedit/браузере, `click` по узлу | дерево с ролями/именами, клик работает |
| `apps` | `open https://ya.ru` | открылось в браузере |
| `display` | `list`, `set_mode`/масштаб | без поломки раскладки; «restore_last» возвращает |
| `power` | `status`, `brightness 50`, `mute` | яркость встроенного меняется; звук глушится |
| `network` | `ports`, `ping 192.168.1.122`, `http`, `wifi` | правда; локальная сеть мимо прокси |
| `spotlight` | `query "harness"` | находит файлы в `~/…` (или честно «индекс не покрывает home») |
| `system` | `text` | os-release, ядро, GPU, батарея, диск |
| `launchd` | `agents list`, `login_item on` | список сервисов; файл создан |
| `shortcut` | `list` | список `.desktop` |
| `ocr` | до установки tesseract | честная ошибка с командой установки |

Плюс проверка, что **старое не сломалось**: `bash`, `fs_read`, `git_status`, `memory_search`,
`webfetch`, `browser`, `doc_read`, `image_read`, `mcp_list`.

### 7.3. Проверка раскладки после `display`

`display` умеет переставлять мониторы — это то, что пользователь один раз уже сломал
(правка не того файла). После любых тестов `display` убедиться, что в
`~/.config/cinnamon/monitors-wayland.xml` остались три монитора и масштабы 1.5/2.0/2.0
(внешние — 2.0, встроенный — 1.5), а раскладка совпадает с картинкой на экране.

---

## 8. Приёмка

Задача считается сделанной, когда:

1. `platform::current()` на Linux возвращает **не** `portable-stub`, и ни один из 18
   методов не отвечает «бэкенд не подключён»;
2. Все инструменты из 3.2 либо работают, либо отказываются **внятной** ошибкой с
   причиной и подсказкой; нигде нет пустого «успеха» на месте отказа;
3. `browser` запускает системный Chromium/Chrome без `.app`;
4. Подсказки в UI не показывают `⌘` (если выбран A2a — показывают `Ctrl+` на Linux);
5. Промпт не утверждает «on macOS»; в промпт добавлен блок среды, соответствующий
   `permissions()`;
6. Описания 17 инструментов без маковской лексики; `gen_catalog.py` перегенерирован;
7. `cargo test --release` — все тесты зелёные (и базовые, и 5 новых);
8. `pnpm tauri build` проходит, deb собирается, ставится, стартует, версия 2.11.0;
9. Автозапуск `~/.config/autostart/harness.desktop` создаётся и валиден;
   `ydotoold.service` (user) работает, `ydotool` управляет курсором и клавиатурой;
10. Трей работает (см. 6.5): иконка в панели Cinnamon, крестик сворачивает в фон,
    клик по иконке возвращает окно, «Выход» завершает процесс — проверено руками по
    пяти пунктам из 6.5;
11. В отчёте — таблица «инструмент → работает / честный отказ / почему» и список
    того, что осталось недоделанным и требует решения Миши.

---

## 9. Чего не делать

- Не переписывать ядро, память, LLM-клиент, контекст, планировщик, MCP, `safety.rs`.
- Не менять схему БД и не мигрировать `harness.db`.
- Не трогать `SWIFT_OLD/` и `scripts/gen_mapping.py`.
- Не переименовывать инструменты (`spotlight`, `launchd`, `app_script`, `shortcut`,
  `windows`) — на них завязаны тесты и история.
- Не добавлять в `Cargo.toml`/`package.json` новых зависимостей (в том числе `zbus`,
  `atspi`, `enigo`): AT-SPI идёт через системный `python3 + pyatspi`, остальное — через
  CLI-утилиты. Если без новой зависимости не обойтись — спросить, а не тащить молча.
- Не включать debug-сборки и не оставлять `src-tauri/target/debug`.
- Не ходить в сеть из новых инструментов (кроме явного `network http`/`ping` по запросу)
  и не добавлять телеметрию.
- Не менять NVIDIA/драйвера/Wayland-сессию/Clash — это настроено и работает.
- Не пушить без слова Михи.

---

## 10. Порядок работы и отчёт

1. Прогнать `cargo test --release` на текущем дереве — зафиксировать базовую линию.
2. Фаза A целиком (A1…A5) — отдельный коммит, проверить тесты.
3. Фаза B по частям, коммит на группу:
   - `permissions` / `system_report` / `notify` / `clipboard` — самый дешёвый слой;
   - `spotlight` (plocate), `autostart`, `network`;
   - `display` (Muffin DBus), `power`;
   - `screenshot` + `ocr` (если разрешат tesseract);
   - `ydotoold` + `mouse` + `keyboard` (проверка кириллицы до реализации!);
   - `ui` (AT-SPI хелпер) — последним, самое долгое;
   - `windows` / `apps` / `script` / `shortcut` — с честными отказами.
4. Фаза C: `tauri.conf.json`, версия, сборка, **трей (6.5) — отдельным коммитом,
   чтобы сворачивание в фон не смешалось с Linux-бэкендом**, автозапуск.
5. Отчёт: что сделано, что работает, что честно отказано, что требует решения.

При любом сомнении «делать или не делать» — сначала прочитать этот файл и
`AGENTS.md`; если ответа нет, спросить Миха, не угадывать.

---

## 11. Статус после приёмки (31.12.2026, версия 2.11.3)

Порт принят и доведён по замечаниям приёмки; всё ниже проверено на машине.

### Исправлено
- **Единственный экземпляр** (`src-tauri/src/lib.rs`): старт берёт `flock(LOCK_EX|LOCK_NB)` на `harness.pid`; второй запуск не стартует GUI, а через Unix-сокет `harness.activate.sock` просит первый экземпляр показать окно и выходит с кодом 0 (с `--hidden` — тихо выходит). `SIGTERM`/`SIGINT` и штатный выход удаляют pid-файл и сокет; `--quit` идемпотентен и молчит при отсутствии процесса; неизвестные флаги печатают ошибку и выходят с кодом 2. `SIGUSR1` не используется: его занимает JavaScriptCore (GC).
- **`spotlight`**: код возврата `plocate` 1 без stdout/stderr считается пустым результатом («Ничего не найдено»), реальные ошибки остаются ошибками.
- **`launchd` на Linux**: из enum и описания схемы убраны `tm_status`, `tm_start`, `tm_list`, `tm_exclusions` и `path`; доступны только `login_item` и `agents`.
- **`deb`-зависимости**: `depends` в `tauri.conf.json` сокращён до `xdg-utils`, `libnotify-bin`; системные утилиты (буфер, `ydotool`, `brightnessctl`, `plocate`, OCR, `playerctl`, `ddcutil`) не навязываются через `Recommends`, а `permissions()` подсказывает `sudo apt install` для отсутствующих. Лишний `libayatana-appindicator3-1`, который bundler Tauri добавляет при `tray-icon`, вырезается `scripts/trim_deb_depends.py` (ksni его не использует, бинарь с ним не слинкован).
- **`MAX_STEPS`**: во всех трёх петлях агента включён предохранитель `Some(MAX_STEPS)` (300 шагов).
- **`screenshot`**: полный снимок с несколькими мониторами уменьшается до логического размера экрана (PNG вместо ~20 МБ становится в разы меньше); `clip`/`ocr hit` пересчитываются автоматически.
- **`/tmp`**: `harness-tauri.pid` и `harness-start.log` удалены; код их не создаёт.
- **Живые тесты**: 10 тестов `tests/platform_linux_test.rs` остаются `#[ignore]`; полный прогон:
  `cargo test --release --test platform_linux_test -- --ignored --test-threads=1`.
- **`mouse position`**: такого действия нет ни в схеме, ни в Swift-версии (есть только `move/click/double_click/right_click/drag/scroll`) — не добавлялось.
- **`windows list`**: честный отказ под Cinnamon Wayland остаётся; `permissions()` и блок среды это повторяют.

### Проверка
- `cargo test --release` — 53 юнит-теста + 98 интеграционных (включая 4 теста единственного экземпляра), 0 упавших; 10 живых `#[ignore]`-тестов зелёные отдельным прогоном с `--test-threads=1`.
- `pnpm tauri build` — release-deb `HARNES-S_2.11.3_amd64.deb`.
- Живой прогон единственного экземпляра: второй запуск выходит за <2 с, `pgrep -c -x harness-tauri` = 1, `--quit` гасит процесс и удаляет pid-файл.
- Не пушить и не делать GitHub release без слова Михи.
