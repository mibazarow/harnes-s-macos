import Foundation

/// Timing and budget numbers that used to be literals in the streaming, markdown and
/// guard code. One place, each with the reason it holds that value.
enum Tuning {
    /// Markdown re-parse cadence while streaming. Slower than a display frame on
    /// purpose: parsing re-renders every block and re-runs text layout, and doing that
    /// sixteen times a second kept the main thread busy enough to starve animations.
    /// Formatting lagging the words by a tenth of a second is invisible; a frozen
    /// spinner is not.
    static let markdownParseInterval: TimeInterval = 0.12

    /// New characters to accumulate before asking the repetition guard.
    static let repetitionCheckStep = 250

    /// Text handed to the guard. It inspects the last 1,200 bytes, so a 2,000-character
    /// tail keeps the check proportional to the tail instead of the whole answer.
    static let repetitionTail = 2_000

    /// Token price of one image in a request. Estimation, not measurement: providers
    /// bill by tile and the exact value depends on the model.
    /// Fallback only: `ImageCost` prices a real image by its tiles. This number is used
    /// when the attachment cannot be parsed as an image at all.
    static let imageTokenEstimate = 1_100

    /// Ceiling for the serialized tool catalog, used by the schema budget test.
    static let schemaTokenBudget = 7_000

    /// R30.8: the memory block is bounded by tokens, not by a row count. Forty rows cut
    /// a third of a 57-record base while the newest records stayed invisible; 3 000
    /// tokens fit roughly the same text but spend it by area priority.
    static let memoryPromptBudgetTokens = 3_000

    /// One memory line in the prompt. 200 characters cut most records mid-thought.
    static let memoryPromptBodyChars = 600

    /// R46: the query section is appended after the stable memory block, so its budget
    /// is separate. The 3 000-token block keeps its byte-stable order and stays cacheable;
    /// 600 extra tokens for the current question are cheaper than a cold prefix on every
    /// turn.
    static let memoryQuerySectionTokens = 600

    /// R46: at most one record per answer sentence. Eight is enough to cover the topic of
    /// a question without turning the tail into a second memory dump.
    static let memoryQuerySectionLimit = 8

    /// R30.7: how many earlier user messages the trust checker may quote.
    static let trustCandidateMessages = 10

    /// How aggressively finished tool output is replaced by a stub in the request.
    /// `budget` decides on its own: no dependency on compaction, so the chain
    /// "savings depend on compaction, compaction on threshold, threshold on calibration"
    /// is broken. `reactive`/`always` stay for tests and experiments.
    static let toolOutputPruning: ToolOutputPruner.Mode = .budget

    /// A batch must free at least this much before the cache reset is worth it.
    static let toolOutputPruneBatchTokens = 4_000

    /// The newest tool-calling steps are never pruned.
    static let toolOutputPruneProtectedSteps = 6

    /// User messages from the folded range kept verbatim in the checkpoint.
    static let retainedUserTokens = 8_000

    /// A closed task longer than this is folded into the checkpoint at its boundary.
    static let taskBoundarySummaryMessages = 40

    /// F2: one jittery trackpad move is not "the person took over". Activity is a key or
    /// button press, or more than this many points of pointer movement in one series.
    static let humanTakeoverMoveDistance: CGFloat = 12

    /// F5: how long `ui highlight` stays on screen before auto-dismissing.
    static let annotationSeconds: TimeInterval = 6
}
