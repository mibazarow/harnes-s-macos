import XCTest
@testable import Harness

/// R56: the export explains search/cost state without a single message from the chat.
@MainActor
final class DiagnosticsTests: XCTestCase {
    func testSnapshotHasStateButNoDialogue() async throws {
        let services = AppServices(database: try AppDatabase(inMemory: true))
        _ = try await services.memory.add("Секретный текст диалога: канарейка")
        _ = try await services.history.upsert(.init(
            clientID: "m", role: .user, text: "личная реплика канарейка",
            reasoning: nil, status: "complete", sequence: 1
        ))
        _ = await services.usage.add(promptTokens: 10, completionTokens: 2,
                                     cachedTokens: 0, cost: nil, basis: .unknown)

        let report = await Diagnostics.snapshot(services: services)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let json = String(decoding: try encoder.encode(report), as: UTF8.self)

        XCTAssertFalse(json.contains("канарейка"), json)
        XCTAssertEqual(report.extraction, "not-recorded")
        XCTAssertGreaterThanOrEqual(report.counts["memory"] ?? 0, 1)
        XCTAssertGreaterThanOrEqual(report.counts["messages"] ?? 0, 1)
        XCTAssertEqual(report.usage.unpricedRequests, 1)
        XCTAssertEqual(report.usage.coverage, 0, accuracy: 0.0001)
        XCTAssertGreaterThanOrEqual(report.index.memoryActive, 1)
        XCTAssertEqual(report.index.memoryMissingFromFTS, 0)
    }

    func testExportWritesJSONToTheGivenDirectory() async throws {
        let services = AppServices(database: try AppDatabase(inMemory: true))
        let report = await Diagnostics.snapshot(services: services)
        let directory = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("diag-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }

        let url = try Diagnostics.export(report, directory: directory)
        XCTAssertTrue(FileManager.default.fileExists(atPath: url.path))
        let decoded = try JSONDecoder().decode(
            DiagnosticsReport.self, from: Data(contentsOf: url)
        )
        XCTAssertEqual(decoded.schemaVersion, report.schemaVersion)
        let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
        XCTAssertEqual((attributes[.posixPermissions] as? NSNumber)?.intValue, 0o600)
    }
}
