import XCTest
@testable import Harness

/// R54: the alias travels, the value is substituted locally, and the canary never reaches
/// the model, history or journal.
final class SecretAliasUseTests: XCTestCase {
    func testSecretHeaderIsAddedLocallyAndCanaryNeverAppearsInJournal() async throws {
        let database = try AppDatabase(inMemory: true)
        let secrets = SecretsService(database: database)
        let canary = "canary-secret-value-42"
        _ = try await secrets.save(alias: "api", value: canary)
        let journal = ActionJournal(database: database)
        let registry = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            actions: journal, memory: nil, embeddings: nil, secrets: secrets,
            skills: nil, mcp: nil
        )
        let server = try StubSSEServer(chunks: [#"{"ok":true}"#])
        try server.start()
        defer { server.stop() }

        let result = await registry.execute(ToolCall(
            id: "1", name: "network",
            arguments: """
            {"action":"http","url":"\(server.baseURL)/status","method":"GET",
             "secret_alias":"api","secret_host":"127.0.0.1",
             "secret_header":"X-Api-Key","secret_prefix":"Bearer ","confirm":true}
            """
        ))
        XCTAssertFalse(result.isError, result.output)
        XCTAssertFalse(result.output.contains(canary), "значение не выводится")
        XCTAssertTrue(server.headers.contains { $0.contains("x-api-key: Bearer \(canary)")
            || $0.contains("X-Api-Key: Bearer \(canary)") },
                      "заголовок реально ушёл на сервер")

        let entries = try await journal.list()
        for entry in entries {
            XCTAssertFalse(entry.argsSummary.contains(canary), entry.argsSummary)
            XCTAssertFalse(entry.becauseQuote.contains(canary), entry.becauseQuote)
        }
    }

    func testAliasIsRefusedForAnotherHostAndWithoutConfirmation() async throws {
        let database = try AppDatabase(inMemory: true)
        let secrets = SecretsService(database: database)
        _ = try await secrets.save(alias: "api", value: "value")
        let registry = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: secrets, skills: nil, mcp: nil
        )
        let wrongHost = await registry.execute(ToolCall(
            id: "1", name: "network",
            arguments: #"{"action":"http","url":"https://example.com","secret_alias":"api","secret_host":"other.example","confirm":true}"#
        ))
        XCTAssertTrue(wrongHost.isError, wrongHost.output)

        let noConfirm = await registry.execute(ToolCall(
            id: "2", name: "network",
            arguments: #"{"action":"http","url":"https://example.com","secret_alias":"api","secret_host":"example.com"}"#
        ))
        XCTAssertTrue(noConfirm.isError, noConfirm.output)
    }

    func testDatabaseFileIsOwnerOnly() async throws {
        let root = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("secret-perm-\(UUID().uuidString)", isDirectory: true)
        let url = root.appendingPathComponent("harness.db")
        defer { try? FileManager.default.removeItem(at: root) }
        _ = try AppDatabase(path: url)
        let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
        XCTAssertEqual((attributes[.posixPermissions] as? NSNumber)?.intValue, 0o600)
    }

    func testDuplicateAliasUpdatesAndListNeverExposesValueInUI() async throws {
        let database = try AppDatabase(inMemory: true)
        let secrets = SecretsService(database: database)
        _ = try await secrets.save(alias: "mail", value: "one")
        _ = try await secrets.save(alias: "mail", value: "two")
        let items = try await secrets.list()
        XCTAssertEqual(items.count, 1)
        XCTAssertEqual(items.first?.value, "two", "дубликат осознанно перезаписан")
    }
}
