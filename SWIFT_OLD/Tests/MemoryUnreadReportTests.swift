import XCTest
@testable import Harness

/// R49: the maintenance report is the manual pass over memory. It must name records that
/// were never read, and it must expose an index desync instead of hiding it.
final class MemoryUnreadReportTests: XCTestCase {
    private var database: AppDatabase!
    private var memory: MemoryService!

    override func setUpWithError() throws {
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    func testReportListsNeverReadRecordsWithAreaAndDate() async throws {
        let body = String(repeating: "Подробность о сервере. ", count: 8)
        let item = try await memory.add(body, area: "fact")

        let report = try await memory.maintenanceReport()

        XCTAssertTrue(report.contains("## Никогда не читалось"))
        XCTAssertTrue(report.contains("#\(item.id) [fact] \(item.createdAt)"), report)
        let prefix = String(item.content.prefix(80))
        XCTAssertTrue(report.contains(prefix), "первые 80 символов должны быть узнаваемы")
    }

    func testReportFlagsRecordsMissingFromTheFullTextIndex() async throws {
        let item = try await memory.add("Индексируемый факт про сервер", area: "fact")
        try await database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO memory_fts(memory_fts, rowid, content) VALUES ('delete', ?, ?)
                """, arguments: [item.id, item.content])
        }

        let report = try await memory.maintenanceReport()

        XCTAssertTrue(
            report.contains("Несинхронизированные с memory_fts: #\(item.id)"),
            report
        )
    }
}
