import XCTest
@testable import Harness

/// R77: skills name real tools, install through staging with rollback, and carry a
/// version/hash fixed for the run.
final class SkillContractTests: XCTestCase {
    private var root: URL!

    override func setUp() async throws {
        root = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("skills-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    }

    override func tearDown() async throws {
        try? FileManager.default.removeItem(at: root)
    }

    private func skill(_ name: String, body: String = "Тело навыка", extra: String = "")
        -> String {
        """
        ---
        name: \(name)
        description: testing
        version: 1.2.3
        allowed-tools:
          - fs_read
          - bash
        \(extra)
        ---

        \(body)
        """
    }

    private func directory(_ name: String, text: String) throws -> URL {
        let url = root.appendingPathComponent("src-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        try text.write(to: url.appendingPathComponent("SKILL.md"), atomically: true,
                       encoding: .utf8)
        return url
    }

    func testBuiltinSkillsReferenceOnlyExistingTools() throws {
        let builtin = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Resources/skills/builtin", isDirectory: true)
        let names = Set(ToolRegistry.definitions.map(\.name))
        let folders = try FileManager.default.contentsOfDirectory(atPath: builtin.path)
        XCTAssertFalse(folders.isEmpty)
        for folder in folders {
            let manifestURL = builtin.appendingPathComponent(folder).appendingPathComponent("SKILL.md")
            let text = try String(contentsOf: manifestURL, encoding: .utf8)
            let manifest = try SkillManifest.parse(text, fallbackName: folder)
            for tool in manifest.allowedTools {
                XCTAssertTrue(names.contains(tool),
                              "\(folder) ссылается на несуществующий tool \(tool)")
            }
            XCTAssertFalse(text.contains("http_request"), "\(folder): старый transport")
            XCTAssertFalse(text.contains("skills_list"), "\(folder): старое имя tool")
        }
    }

    func testManifestContractFieldsAreParsed() throws {
        let manifest = try SkillManifest.parse(skill(
            "contract", extra: "source: regression\napplicability: when editing\n"
                + "result-criterion: tests pass\nhistory: v1 added"
        ), fallbackName: "fallback")
        XCTAssertEqual(manifest.source, "regression")
        XCTAssertEqual(manifest.applicability, "when editing")
        XCTAssertEqual(manifest.resultCriterion, "tests pass")
        XCTAssertEqual(manifest.history, "v1 added")
        XCTAssertEqual(manifest.version, "1.2.3")
    }

    func testBadForceInstallKeepsTheWorkingSkill() async throws {
        let importer = SkillImporter(userDirectory: root.appendingPathComponent("user"))
        let good = try directory("stage-test", text: skill("stage-test", body: "РАБОЧАЯ ВЕРСИЯ"))
        let installed = try await importer.install(source: good.path, force: false)
        XCTAssertEqual(installed.version, "1.2.3")
        XCTAssertNotNil(installed.contentHash)

        let bad = try directory("stage-test", text: """
        ---
        name: stage-test
        description: broken
        ---
        """)
        do {
            _ = try await importer.install(source: bad.path, force: true)
            XCTFail("пустое тело не должно устанавливаться")
        } catch {}
        let md = try String(
            contentsOf: installed.directory.appendingPathComponent("SKILL.md"), encoding: .utf8
        )
        XCTAssertTrue(md.contains("РАБОЧАЯ ВЕРСИЯ"), "прежний навык не уничтожен")

        let leftovers = try FileManager.default.contentsOfDirectory(
            atPath: installed.directory.deletingLastPathComponent().path
        ).filter { $0.hasPrefix(".staging") || $0.hasPrefix(".backup") }
        XCTAssertTrue(leftovers.isEmpty, "staging/backup не остаются: \(leftovers)")
    }

    func testGoodForceReplaceSwapsContent() async throws {
        let importer = SkillImporter(userDirectory: root.appendingPathComponent("user"))
        let first = try directory("swap-test", text: skill("swap-test", body: "ВЕРСИЯ 1"))
        let installed = try await importer.install(source: first.path, force: false)
        let second = try directory("swap-test", text: skill("swap-test", body: "ВЕРСИЯ 2"))
        let replaced = try await importer.install(source: second.path, force: true)
        XCTAssertEqual(replaced.directory, installed.directory)
        let md = try String(
            contentsOf: replaced.directory.appendingPathComponent("SKILL.md"), encoding: .utf8
        )
        XCTAssertTrue(md.contains("ВЕРСИЯ 2"))
    }
}
