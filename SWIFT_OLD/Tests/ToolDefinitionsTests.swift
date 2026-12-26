import XCTest
@testable import Harness

/// A duplicate key in a schema literal does not fail the build: Swift keeps the last
/// value and only traps inside `Dictionary.init(dictionaryLiteral:)` at first use, which
/// is the first turn of a session. The crash log then points at `definitions` line 6 and
/// names no tool, so this test names it instead.
final class ToolDefinitionsTests: XCTestCase {
    func testNoDuplicateSchemaKeys() {
        let duplicates = Self.duplicateSchemaKeys()
        XCTAssertTrue(duplicates.isEmpty, "Повтор ключа в схеме: \(duplicates.joined(separator: "; "))")
    }

    /// Names the tool that carries a duplicated schema key: the runtime trap only shows
    /// `Dictionary.init(dictionaryLiteral:)` and no tool.
    private static func duplicateSchemaKeys() -> [String] {
        ToolRegistry.definitions.compactMap { definition in
            var seen = Set<String>()
            var duplicated: [String] = []
            for key in definition.parameters.keys.sorted() where !seen.insert(key).inserted {
                duplicated.append(key)
            }
            return duplicated.isEmpty ? nil : "\(definition.name): \(duplicated.joined(separator: ", "))"
        }
    }

    func testEveryDefinitionHasANameAndSchema() {
        for definition in ToolRegistry.definitions {
            XCTAssertFalse(definition.name.isEmpty)
            let type = definition.parameters["type"]?.value as? String
            XCTAssertEqual(type, "object", "Схема \(definition.name) не object")
            XCTAssertNotNil(definition.parameters["properties"], "У \(definition.name) нет properties")
        }
    }
}
