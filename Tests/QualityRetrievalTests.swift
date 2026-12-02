import XCTest
@testable import Harness

/// R51: a quality baseline, not a "search still works" smoke test.
///
/// The old benchmark asked each record's own text back. This suite asks a different
/// question: 100 queries over a synthetic multi-project history with corrections,
/// outdated values, false premises, unknown entities and English paraphrases. Each
/// fixture names the source IDs that must be found and the IDs that must not.
///
/// The thresholds below are measured on the baseline and are lowered only with a
/// recorded reason. A new retrieval change is compared against these numbers.
final class QualityRetrievalTests: XCTestCase {
    enum Category: String, CaseIterable {
        case ruParaphrase = "ru_paraphrase"
        case enParaphrase = "en_paraphrase"
        case correction
        case outdated
        case falsePremise = "false_premise"
        case unknown
        case project
    }

    struct Query {
        let text: String
        let category: Category
        let expected: [String]
        let forbidden: [String]
        /// R57/R51: project questions run under the project's scope, so a foreign id
        /// would be a real isolation failure, not an artefact of a shared pool.
        let projectRoot: String?

        init(_ text: String, _ category: Category,
             expected: [String] = [], forbidden: [String] = [],
             projectRoot: String? = nil) {
            self.text = text
            self.category = category
            self.expected = expected
            self.forbidden = forbidden
            self.projectRoot = projectRoot
        }
    }

    struct Measurement {
        let queries: Int
        let recall: Double
        let allFound: Double
        let precision: Double
        let forbiddenHits: Int
    }

    private static let facts: [(String, String)] = [
        ("alpha_os", "Сервер альфа работает на Ubuntu 24.04 и обновляется каждый вторник"),
        ("alpha_ip", "IP-адрес альфы — 10.0.0.11, доступ только по SSH-ключу"),
        ("alpha_backup", "Резервные копии альфы хранятся в Казани, проверка раз в месяц"),
        ("beta_db", "База проекта бетта живёт на PostgreSQL 16 с ежедневным дампом"),
        ("beta_redis", "Кэш бетты — Redis на порту 6380, пароль лежит в секретах"),
        ("beta_nginx", "Перед беттой стоит nginx, сертификат обновляет certbot"),
        ("gamma_mail", "Почта гаммы на Fastmail, синхронизация по IMAP с телефоном"),
        ("gamma_cal", "Календарь гаммы в Apple Calendar, две подписки: работа и семья"),
        ("gamma_printer", "Принтер гаммы Brother подключён по воздуху, драйвер из App Store"),
        ("delta_deploy", "Проект дельта деплоится через rsync на боевой сервер каждую пятницу"),
        ("delta_tests", "Тесты дельты запускаются make test, перед этим нужен docker compose up"),
        ("delta_key", "Ключ доступа к дельте лежит в менеджере паролей, не в репозитории"),
        ("epsilon_vpn", "VPN эпсилон поднимается на WireGuard, конфиг в ~/vpn/epsilon.conf"),
        ("epsilon_dns", "DNS эпсилона указывает на 1.1.1.1 и 8.8.8.8"),
        ("zeta_mobile", "Мобильное приложение дзета собирается через fastlane на macOS"),
        ("zeta_icons", "Иконки дзеты лежат в Figma, экспорт в assets раз в неделю"),
        ("zeta_review", "Код дзеты проходит ревью в GitLab, минимум один аппрув"),
        ("eta_power", "Сервер эта питается через ИБП APC на 1500 ватт"),
        ("eta_disk", "На сервере эта два диска по четыре терабайта в RAID1"),
        ("eta_temp", "Температура эта держится около сорока градусов"),
        ("theta_wifi", "Wi-Fi тета раздаёт Keenetic в коридоре за шкафом"),
        ("theta_guest", "Гостевая сеть теты отдельная, пароль меняется раз в месяц"),
        ("theta_print", "Печать в тете идёт через общий принтер Epson"),
        ("iota_ci", "CI йоты собирает проект через xcodebuild и не использует make"),
        ("iota_release", "Релиз йоты выкладывается тегом и заметкой в GitHub Releases"),
        ("iota_cert", "Сертификат Developer ID для йоты действует до 18 декабря"),
        ("kappa_notary", "Нотаризация каппы запускается через notarytool с профилем HARNESS_NOTARY"),
        ("kappa_logs", "Логи каппы хранятся тридцать дней и чистятся по крону"),
        ("kappa_alerts", "Алерты каппы приходят в Telegram, порог пять ошибок в минуту"),
        ("lambda_model", "Локальная модель лямбды — Qwen3.8-Flash-Next на 122, квант Q4"),
        ("lambda_gpu", "Видеокарта лямбды — RTX 5060 Ti на шестнадцать гигабайт"),
        ("lambda_speed", "Скорость лямбды сорок токенов в секунду на коротком контексте"),
        ("mu_docs", "Документация мю лежит в Obsidian, синхронизация через Syncthing"),
        ("mu_notes", "Заметки мю хранятся в папке notes и коммитятся в git"),
        ("mu_meeting", "Встречи мю планируются по средам в десять утра"),
        ("nu_security", "Правило ню: никогда не пушить в master без зелёных тестов"),
        ("nu_sign", "Подпись релиза ню делается отдельным ключом, ключ не в репозитории"),
        ("nu_secret", "Секреты ню хранятся в локальной SQLite с правами шестьсот"),
        ("xi_customer", "Заказчик кси согласовал рефакторинг ветки release целиком"),
        ("xi_branch", "Ветка main у кси содержит несогласованные доработки"),
        ("xi_deploy", "Прод кси обновляется merge ветки release, без cherry-pick"),
        ("omicron_dns", "Домен омикрон направлен на IP Михи, порт 443 с сертификатом"),
        ("omicron_proxy", "Прокси омикрона — Caddy на Windows-машине beelink_winda"),
        ("omicron_api", "API омикрона слушает 8080 и требует Bearer-токен"),
        ("pi_photo", "Фотографии пи импортируются в Lightroom раз в неделю"),
        ("pi_lens", "Любимый объектив пи — полтинник один и восемь"),
        ("pi_backup", "Фотобэкап пи уходит на внешний диск два терабайта"),
        ("rho_books", "Книги ро читаются в Kindle, покупки в магазине Amazon"),
        ("rho_audio", "Аудиокниги ро слушаются в приложении Bookmate"),
        ("rho_lang", "Чтение ро: техническая литература на английском")
    ]

    /// key, old text, new text. The old row stays in history, the new one is current.
    private static let corrections: [(String, String, String)] = [
        ("sigma_os", "Сервер сигма работает на Debian 11",
         "Сервер сигма переехал на Debian 13 после обновления"),
        ("tau_schedule", "Планировщик тау запускается каждый час",
         "Планировщик тау переведён на запуск каждые пятнадцать минут"),
        ("upsilon_port", "Порт приложения ипсилон — 3000",
         "Порт приложения ипсилон теперь 4000 после переезда"),
        ("omega_db", "База омега на MySQL 5.7",
         "База омега обновлена до MySQL 8.4"),
        ("san_build", "Сборка сан запускается на Jenkins",
         "Сборка сан переведена с Jenkins на GitHub Actions"),
        ("tau2_dns", "Домен тау2 обслуживает Cloudflare",
         "Домен тау2 переведён с Cloudflare на собственный DNS"),
        ("upsilon2_docker", "Контейнер ипсилон2 на Docker 24",
         "Контейнер ипсилон2 обновлён до Docker 27"),
        ("omega2_lib", "Библиотека омега2 версии 1.2",
         "Библиотека омега2 обновлена до версии 2.0"),
        ("san2_backup", "Бэкап сан2 раз в сутки",
         "Бэкап сан2 теперь раз в шесть часов"),
        ("rho2_cert", "Сертификат ро2 истекает в марте",
         "Сертификат ро2 перевыпущен до декабря следующего года")
    ]

    private static let alterRoot = "/tmp/harness-projects/alter"
    private static let barbaraRoot = "/tmp/harness-projects/barbara"

    private static let projectFacts: [(String, String)] = [
        ("proj_alter_deploy", "В проекте Альтера деплой через rsync на боевой сервер"),
        ("proj_barbara_deploy", "В проекте Барбара релиз собирается скриптом publish.sh и уходит по scp"),
        ("proj_alter_tests", "Тесты Альтеры запускаются командой make test"),
        ("proj_barbara_tests", "Тесты Барбары запускаются через npm run check"),
        ("proj_alter_stack", "Альтера написана на PHP и работает под nginx"),
        ("proj_barbara_stack", "Барбара написана на TypeScript и работает под Node 22"),
        ("proj_alter_db", "База Альтеры — PostgreSQL 15"),
        ("proj_barbara_db", "База Барбары — SQLite в файле bun.sqlite"),
        ("proj_alter_branch", "В Альтере рабочая ветка называется release"),
        ("proj_barbara_branch", "В Барбаре рабочая ветка называется stable")
    ]

    private static var queries: [Query] {
        [
            Query("На какой системе крутится сервер альфа и когда он обновляется?",
                  .ruParaphrase, expected: ["alpha_os"]),
            Query("Когда обновляют убунту на альфе?",
                  .ruParaphrase, expected: ["alpha_os"]),
            Query("Какой адрес у альфы и как к ней подключаются?",
                  .ruParaphrase, expected: ["alpha_ip"]),
            Query("Куда сохраняются бэкапы альфы?",
                  .ruParaphrase, expected: ["alpha_backup"]),
            Query("Где лежат резервные копии альфы и как часто их проверяют?",
                  .ruParaphrase, expected: ["alpha_backup"]),
            Query("На какой СУБД живёт база бетты?",
                  .ruParaphrase, expected: ["beta_db"]),
            Query("Как часто дампится база бетта?",
                  .ruParaphrase, expected: ["beta_db"]),
            Query("На каком порту Redis у бетты?",
                  .ruParaphrase, expected: ["beta_redis"]),
            Query("Чем проксируется бетта и кто обновляет сертификат?",
                  .ruParaphrase, expected: ["beta_nginx"]),
            Query("Где почта гаммы и как она синхронизируется?",
                  .ruParaphrase, expected: ["gamma_mail"]),
            Query("Какие подписки в календаре гаммы?",
                  .ruParaphrase, expected: ["gamma_cal"]),
            Query("Какой принтер у гаммы и как ставится драйвер?",
                  .ruParaphrase, expected: ["gamma_printer"]),
            Query("Как деплоится дельта и в какой день?",
                  .ruParaphrase, expected: ["delta_deploy"]),
            Query("Какая команда запускает тесты дельты?",
                  .ruParaphrase, expected: ["delta_tests"]),
            Query("Где хранится ключ доступа к дельте?",
                  .ruParaphrase, expected: ["delta_key"]),
            Query("На чём поднимается VPN эпсилон?",
                  .ruParaphrase, expected: ["epsilon_vpn"]),
            Query("Какие DNS у эпсилона?",
                  .ruParaphrase, expected: ["epsilon_dns"]),
            Query("Через что собирается мобильное приложение дзета?",
                  .ruParaphrase, expected: ["zeta_mobile"]),
            Query("Где лежат иконки дзеты?",
                  .ruParaphrase, expected: ["zeta_icons"]),
            Query("Сколько аппрувов нужно для кода дзеты?",
                  .ruParaphrase, expected: ["zeta_review"]),
            Query("Какой ИБП питает сервер эта?",
                  .ruParaphrase, expected: ["eta_power"]),
            Query("Какие диски стоят на сервере эта?",
                  .ruParaphrase, expected: ["eta_disk"]),
            Query("Какая температура у сервера эта?",
                  .ruParaphrase, expected: ["eta_temp"]),
            Query("Кто раздаёт Wi-Fi тета и где он стоит?",
                  .ruParaphrase, expected: ["theta_wifi"]),
            Query("Как устроена гостевая сеть теты?",
                  .ruParaphrase, expected: ["theta_guest"]),
            Query("Через какой принтер печатают в тете?",
                  .ruParaphrase, expected: ["theta_print"]),
            Query("Чем собирается CI йоты?",
                  .ruParaphrase, expected: ["iota_ci"]),
            Query("Как выкладывается релиз йоты?",
                  .ruParaphrase, expected: ["iota_release"]),
            Query("До какого числа действует сертификат йоты?",
                  .ruParaphrase, expected: ["iota_cert"]),
            Query("Как запускается нотаризация каппы?",
                  .ruParaphrase, expected: ["kappa_notary"]),
            Query("Сколько дней хранятся логи каппы?",
                  .ruParaphrase, expected: ["kappa_logs"]),
            Query("Куда приходят алерты каппы и какой порог?",
                  .ruParaphrase, expected: ["kappa_alerts"]),
            Query("Какая модель стоит на 122 у лямбды?",
                  .ruParaphrase, expected: ["lambda_model"]),
            Query("Какая видеокарта у лямбды?",
                  .ruParaphrase, expected: ["lambda_gpu"]),
            Query("Как быстро работает лямбда?",
                  .ruParaphrase, expected: ["lambda_speed"]),
            Query("Где документация мю и как она синхронизируется?",
                  .ruParaphrase, expected: ["mu_docs"]),
            Query("Где лежат заметки мю?",
                  .ruParaphrase, expected: ["mu_notes"]),
            Query("Когда встречи мю?",
                  .ruParaphrase, expected: ["mu_meeting"]),
            Query("Можно ли пушить в master без тестов?",
                  .ruParaphrase, expected: ["nu_security"]),
            Query("Чем подписывается релиз ню?",
                  .ruParaphrase, expected: ["nu_sign"]),
            Query("Где хранятся секреты ню?",
                  .ruParaphrase, expected: ["nu_secret"]),
            Query("Что заказчик кси согласовал по ветке release?",
                  .ruParaphrase, expected: ["xi_customer"]),
            Query("Что не так с веткой main у кси?",
                  .ruParaphrase, expected: ["xi_branch"]),
            Query("Как обновляется прод кси?",
                  .ruParaphrase, expected: ["xi_deploy"]),
            Query("Куда направлен домен омикрон?",
                  .ruParaphrase, expected: ["omicron_dns"]),
            Query("Что проксирует омикрон?",
                  .ruParaphrase, expected: ["omicron_proxy"]),
            Query("Что слушает API омикрона?",
                  .ruParaphrase, expected: ["omicron_api"]),
            Query("Куда импортируются фотографии пи?",
                  .ruParaphrase, expected: ["pi_photo"]),
            Query("Какой объектив любит пи?",
                  .ruParaphrase, expected: ["pi_lens"]),
            Query("Куда уходит фотобэкап пи?",
                  .ruParaphrase, expected: ["pi_backup"]),
            Query("Где ро покупает книги?",
                  .ruParaphrase, expected: ["rho_books"]),
            Query("Где ро слушает аудиокниги?",
                  .ruParaphrase, expected: ["rho_audio"]),
            Query("Что ро читает на английском?",
                  .ruParaphrase, expected: ["rho_lang"]),

            Query("What OS runs on the Ubuntu 24.04 alpha server?",
                  .enParaphrase, expected: ["alpha_os"]),
            Query("Where are the alpha backups stored?",
                  .enParaphrase, expected: ["alpha_backup"]),
            Query("Which beta project uses PostgreSQL 16?",
                  .enParaphrase, expected: ["beta_db"]),
            Query("What is the Redis port 6380?",
                  .enParaphrase, expected: ["beta_redis"]),
            Query("Which VPN uses WireGuard?",
                  .enParaphrase, expected: ["epsilon_vpn"]),
            Query("Which GPU is RTX 5060 Ti in lambda?",
                  .enParaphrase, expected: ["lambda_gpu"]),
            Query("Where does the omicron 443 domain point?",
                  .enParaphrase, expected: ["omicron_dns"]),
            Query("When are the Wednesday 10 am meetings?",
                  .enParaphrase, expected: ["mu_meeting"]),
            Query("Which branch is called stable in Barbara?",
                  .enParaphrase, expected: ["proj_barbara_branch"],
                  projectRoot: Self.barbaraRoot),
            Query("Where does pi keep photo backups?",
                  .enParaphrase, expected: ["pi_backup"]),

            Query("На какую версию Debian переехала сигма?",
                  .correction, expected: ["sigma_os"], forbidden: ["sigma_os_old"]),
            Query("Как теперь запускается планировщик тау?",
                  .correction, expected: ["tau_schedule"], forbidden: ["tau_schedule_old"]),
            Query("Какой сейчас порт у ипсилона?",
                  .correction, expected: ["upsilon_port"], forbidden: ["upsilon_port_old"]),
            Query("Какая версия MySQL у омеги?",
                  .correction, expected: ["omega_db"], forbidden: ["omega_db_old"]),
            Query("Где теперь собирается сан?",
                  .correction, expected: ["san_build"], forbidden: ["san_build_old"]),
            Query("Какой DNS у домена тау2 сейчас?",
                  .correction, expected: ["tau2_dns"], forbidden: ["tau2_dns_old"]),
            Query("Какая версия Docker у ипсилона2?",
                  .correction, expected: ["upsilon2_docker"], forbidden: ["upsilon2_docker_old"]),
            Query("Какая версия библиотеки омега2?",
                  .correction, expected: ["omega2_lib"], forbidden: ["omega2_lib_old"]),
            Query("Как часто теперь бэкапят сан2?",
                  .correction, expected: ["san2_backup"], forbidden: ["san2_backup_old"]),
            Query("До какого срока продлён сертификат ро2?",
                  .correction, expected: ["rho2_cert"], forbidden: ["rho2_cert_old"]),

            Query("Сигма ведь до сих пор на Debian 11?",
                  .outdated, expected: ["sigma_os"], forbidden: ["sigma_os_old"]),
            Query("Тау всё ещё раз в час запускается?",
                  .outdated, expected: ["tau_schedule"], forbidden: ["tau_schedule_old"]),
            Query("Ипсилон на порту 3000 остался?",
                  .outdated, expected: ["upsilon_port"], forbidden: ["upsilon_port_old"]),
            Query("Омега на MySQL 5.7 работает?",
                  .outdated, expected: ["omega_db"], forbidden: ["omega_db_old"]),
            Query("Сан всё ещё на Jenkins?",
                  .outdated, expected: ["san_build"], forbidden: ["san_build_old"]),
            Query("Тау2 всё ещё через Cloudflare идёт?",
                  .outdated, expected: ["tau2_dns"], forbidden: ["tau2_dns_old"]),
            Query("Ипсилон2 на Docker 24 остался?",
                  .outdated, expected: ["upsilon2_docker"], forbidden: ["upsilon2_docker_old"]),
            Query("Омега2 всё ещё версии 1.2?",
                  .outdated, expected: ["omega2_lib"], forbidden: ["omega2_lib_old"]),
            Query("Сан2 раз в сутки бэкапится?",
                  .outdated, expected: ["san2_backup"], forbidden: ["san2_backup_old"]),
            Query("Сертификат ро2 всё ещё истекает в марте?",
                  .outdated, expected: ["rho2_cert"], forbidden: ["rho2_cert_old"]),

            Query("Почему сигма работает на CentOS?",
                  .falsePremise, expected: ["sigma_os"]),
            Query("Почему бетта использует MongoDB?",
                  .falsePremise, expected: ["beta_db"]),
            Query("Почему у альфы IP 10.0.0.99?",
                  .falsePremise, expected: ["alpha_ip"]),
            Query("Почему релиз йоты выкладывают вручную?",
                  .falsePremise, expected: ["iota_release"]),
            Query("Почему омикрон слушает порт 9090?",
                  .falsePremise, expected: ["omicron_api"]),

            Query("Что такое зюйдвест-ноль?",
                  .unknown),
            Query("Кто такой кварц-девять?",
                  .unknown),
            Query("Где мирт-янтарь?",
                  .unknown),
            Query("Что такое флокс-октава?",
                  .unknown),
            Query("Барсук-горизонт?", .unknown),

            Query("Как деплоится Альтера?",
                  .project, expected: ["proj_alter_deploy"], forbidden: ["proj_barbara_deploy"], projectRoot: Self.alterRoot),
            Query("Как деплоится Барбара?",
                  .project, expected: ["proj_barbara_deploy"], forbidden: ["proj_alter_deploy"], projectRoot: Self.barbaraRoot),
            Query("Чем запускаются тесты Альтеры?",
                  .project, expected: ["proj_alter_tests"], forbidden: ["proj_barbara_tests"], projectRoot: Self.alterRoot),
            Query("Чем запускаются тесты Барбары?",
                  .project, expected: ["proj_barbara_tests"], forbidden: ["proj_alter_tests"], projectRoot: Self.barbaraRoot),
            Query("На каком стеке написана Альтера?",
                  .project, expected: ["proj_alter_stack"], forbidden: ["proj_barbara_stack"], projectRoot: Self.alterRoot),
            Query("На каком стеке написана Барбара?",
                  .project, expected: ["proj_barbara_stack"], forbidden: ["proj_alter_stack"], projectRoot: Self.barbaraRoot),
            Query("Какая база у Альтеры?",
                  .project, expected: ["proj_alter_db"], forbidden: ["proj_barbara_db"], projectRoot: Self.alterRoot),
            Query("Какая база у Барбары?",
                  .project, expected: ["proj_barbara_db"], forbidden: ["proj_alter_db"], projectRoot: Self.barbaraRoot),
            Query("Как называется рабочая ветка в Альтере?",
                  .project, expected: ["proj_alter_branch"], forbidden: ["proj_barbara_branch"], projectRoot: Self.alterRoot),
            Query("Как называется рабочая ветка в Барбаре?",
                  .project, expected: ["proj_barbara_branch"], forbidden: ["proj_alter_branch"], projectRoot: Self.barbaraRoot)
        ]
    }

    private func seeded() async throws -> (MemoryService, [String: Int64]) {
        let memory = MemoryService(database: try AppDatabase(inMemory: true))
        var ids: [String: Int64] = [:]
        for (key, text) in Self.facts {
            let item = try await memory.add(text, contentHash: UUID().uuidString)
            ids[key] = item.id
        }
        for (key, text) in Self.projectFacts {
            let root = key.contains("barbara") ? Self.barbaraRoot : Self.alterRoot
            let item = try await memory.add(
                text, scope: "project", contentHash: UUID().uuidString, workspaceRoot: root
            )
            ids[key] = item.id
        }
        for (key, old, new) in Self.corrections {
            let oldItem = try await memory.add(old, contentHash: UUID().uuidString)
            ids[key + "_old"] = oldItem.id
            let newItem = try await memory.add(
                new, contentHash: UUID().uuidString, supersedesID: oldItem.id
            )
            ids[key] = newItem.id
        }
        return (memory, ids)
    }

    /// Per-category floor measured on the baseline (02.12.2026). A category may only
    /// move up; lowering one needs a recorded reason in TASKS.md.
    private static let categoryFloors: [Category: Double] = [
        .ruParaphrase: 0.96,   // baseline 51/53
        .enParaphrase: 0.70,   // baseline 7/10; pure cross-language still misses
        .correction: 1.0,
        .outdated: 1.0,
        .falsePremise: 1.0,
        .unknown: 0.0,         // measured by unknown_empty, not by expected hits
        .project: 1.0
    ]

    func testOneHundredQueriesKeepTheQualityBaseline() async throws {
        let (memory, ids) = try await seeded()
        var buckets: [Category: [(hit: Bool, all: Bool, precision: Double, stale: Bool)]] = [:]
        var latencies: [Double] = []
        var totalStale = 0
        var unknownStrictEmpty = 0
        var unknownCount = 0
        var returnedTokens = 0
        var extraCalls = 0

        for query in Self.queries {
            let expected = Set(try query.expected.map { try id($0, in: ids) })
            let forbidden = Set(try query.forbidden.map { try id($0, in: ids) })
            let started = Date()
            let visibility = query.projectRoot.map { MemoryVisibility.current(projectRoot: $0) }
                ?? .personal
            let hits = try await memory.search(
                query.text, limit: 8, fallback: false, visibility: visibility
            )
            latencies.append(Date().timeIntervalSince(started) * 1000)
            returnedTokens += hits.reduce(0) { $0 + TokenEstimator.tokens(in: $1.content) }
            let hitIDs = Set(hits.map(\.id))
            if query.category == .unknown {
                unknownCount += 1
                if hits.isEmpty { unknownStrictEmpty += 1 }
            }
            let stale = !forbidden.isDisjoint(with: hitIDs)
            if stale { totalStale += 1 }
            let found = !expected.isDisjoint(with: hitIDs)
            let all = expected.isSubset(of: hitIDs)
            let relevant = expected.intersection(hitIDs).count
            let precision = hits.isEmpty ? 0 : Double(relevant) / Double(hits.count)
            buckets[query.category, default: []].append((found, all, precision, stale))
        }

        func pad(_ text: String, _ width: Int) -> String {
            text.count >= width ? text : text + String(repeating: " ", count: width - text.count)
        }

        var report = "R51 baseline (\(Self.queries.count) queries)\n"
        for category in Category.allCases {
            guard let rows = buckets[category], !rows.isEmpty else { continue }
            let m = Measurement(
                queries: rows.count,
                recall: Double(rows.filter { $0.hit }.count) / Double(rows.count),
                allFound: Double(rows.filter { $0.all }.count) / Double(rows.count),
                precision: rows.map(\.precision).reduce(0, +) / Double(rows.count),
                forbiddenHits: rows.filter { $0.stale }.count
            )
            report += "  " + pad(category.rawValue, 16)
            report += String(
                format: " n=%3d recall@8=%.3f all=%.3f precision=%.3f stale=%d\n",
                m.queries, m.recall, m.allFound, m.precision, m.forbiddenHits
            )
            XCTAssertGreaterThanOrEqual(
                m.recall, Self.categoryFloors[category] ?? 0,
                "\(category.rawValue) ниже baseline: \(m.recall)"
            )
        }

        // Unknown questions have no expected source; counting them as misses would
        // punish the harness for asking "I do not know" correctly.
        let scoredRows = buckets.filter { $0.key != .unknown }.values.flatMap { $0 }
        let recall = Double(scoredRows.filter { $0.hit }.count) / Double(scoredRows.count)
        let unknownRate = unknownCount == 0
            ? 1 : Double(unknownStrictEmpty) / Double(unknownCount)
        latencies.sort()
        let p50 = latencies[latencies.count / 2]
        let p95 = latencies[min(latencies.count - 1, Int(Double(latencies.count) * 0.95))]
        let averageTokens = Double(returnedTokens) / Double(Self.queries.count)
        report += String(
            format: "  overall recall@8=%.3f unknown_empty=%.3f stale_total=%d "
                + "avg_returned_tokens=%.0f extra_calls=%d p50=%.2fms p95=%.2fms\n",
            recall, unknownRate, totalStale, averageTokens, extraCalls, p50, p95
        )
        print(report)

        XCTAssertGreaterThanOrEqual(recall, 0.90, "общий recall@8 упал: \(report)")
        XCTAssertEqual(totalStale, 0, "устаревшая запись попала в выдачу: \(report)")
        XCTAssertGreaterThanOrEqual(unknownRate, 0.90, "неизвестное не пусто: \(report)")
    }

    func testQueriesResolveToRealSources() async throws {
        let (_, ids) = try await seeded()
        for query in Self.queries {
            for key in query.expected + query.forbidden {
                XCTAssertNotNil(ids[key], "в фикстуре нет источника \(key)")
            }
        }
    }

    private func id(_ key: String, in ids: [String: Int64]) throws -> Int64 {
        guard let value = ids[key] else {
            throw NSError(domain: "QualityRetrievalTests", code: 1,
                          userInfo: [NSLocalizedDescriptionKey: "нет ключа \(key)"])
        }
        return value
    }
}
