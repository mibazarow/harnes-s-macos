import XCTest
@testable import Harness

/// R66: the card is durable, one active goal, explicit transitions, and an old run
/// cannot overwrite the new one.
final class TaskCardTests: XCTestCase {
    private var database: AppDatabase!
    private var tasks: TaskStore!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        tasks = TaskStore(database: database)
    }

    func testQuestionWaitsAndDoesNotCompleteTheTask() async throws {
        let card = try await tasks.begin(goal: "Починить сборку", workspace: "/p", runID: "r1")
        let waiting = try await tasks.noteAnswer(
            question: true, runID: "r1", next: "ответить на уточнение"
        )
        XCTAssertEqual(waiting?.status, .waiting)
        XCTAssertEqual(waiting?.waitingFor, "ответ пользователя")
        let current = try await tasks.current()
        XCTAssertEqual(current?.status, .waiting)
        XCTAssertFalse(current?.status == .completed)
    }

    func testContinuationKeepsTheGoalAndNewGoalReplacesIt() async throws {
        _ = try await tasks.begin(goal: "Задача A", workspace: "/p", runID: "r1")
        let resumed = try await tasks.begin(
            goal: "продолжай", workspace: "/p", runID: "r2", continuation: true
        )
        XCTAssertEqual(resumed.goal, "Задача A")
        XCTAssertEqual(resumed.status, .running)
        XCTAssertEqual(resumed.runID, "r2")

        let replaced = try await tasks.begin(goal: "Задача B", workspace: "/p", runID: "r3")
        XCTAssertEqual(replaced.goal, "Задача B")
        let now = try await tasks.current()
        XCTAssertEqual(now?.goal, "Задача B")
    }

    func testOldRunCannotOverwriteTheNewState() async throws {
        _ = try await tasks.begin(goal: "A", workspace: "/p", runID: "old")
        _ = try await tasks.begin(goal: "B", workspace: "/p", runID: "new")
        let stale = try await tasks.update(runID: "old", lastStep: "старый результат")
        XCTAssertNil(stale)
        let current = try await tasks.current()
        XCTAssertNotEqual(current?.lastConfirmedStep, "старый результат")
    }

    func testInvalidTransitionIsRefused() async throws {
        _ = try await tasks.begin(goal: "A", workspace: "/p", runID: "r")
        _ = try await tasks.pause(runID: "r")
        let completed = try await tasks.update(runID: "r", status: .completed,
                                               evidence: "нет")
        XCTAssertEqual(completed?.status, .paused, "пауза не закрывает задачу")
    }

    @MainActor
    func testQueuedMessageSurvivesRestartAndIsNotInTheTranscript() async throws {
        let services = AppServices(database: database)
        _ = try await services.history.upsert(.init(
            clientID: "q1", role: .user, text: "очередь после краша",
            reasoning: nil, status: "queued", sequence: 1
        ))
        _ = try await services.tasks.begin(
            goal: "Незавершённая работа", workspace: "/p", runID: "r"
        )
        let chat = ChatStore(services: services)
        await chat.loadHistory()

        XCTAssertEqual(chat.queuedMessages.count, 1)
        XCTAssertFalse(chat.messages.contains { $0.text == "очередь после краша" })
        XCTAssertEqual(chat.activeTask?.goal, "Незавершённая работа")
        XCTAssertTrue(chat.activeTask?.summary.contains("Незавершённая работа") ?? false)
    }

    @MainActor
    func testReplacementPhrasesAreRecognised() {
        XCTAssertTrue(ChatStore.isReplacement("Стоп, вместо A сделай B"))
        XCTAssertTrue(ChatStore.isReplacement("stop, do B"))
        XCTAssertFalse(ChatStore.isReplacement("продолжай"))
        XCTAssertTrue(ChatStore.isContinuation("продолжай"))
    }
}
