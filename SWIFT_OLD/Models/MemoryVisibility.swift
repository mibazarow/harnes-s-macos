import Foundation
import GRDB

/// R57: one definition of "what memory is visible here".
///
/// Every read path (FTS, vectors, graph neighbours, prompt, list) builds its SQL from
/// this value, so a record cannot be current in one view and archived in another.
struct MemoryVisibility: Sendable, Equatable {
    enum Scope: Sendable, Equatable {
        /// Personal records plus the current project. `nil` means no project is known,
        /// so only personal memory is visible.
        case personalAndProject(projectRoot: String?)
        case personal
        case project(String)
        case all
    }

    var scope: Scope
    /// R57: history returns superseded and archived rows with an explicit mark; the
    /// normal view never does.
    var includeHistory: Bool = false
    /// Source filter (`chat`, `compaction`, `index`, ...).
    var source: String?
    /// R60: local-only records stay out of external requests by default.
    var allowLocalOnly: Bool = false

    static func current(projectRoot: String?) -> MemoryVisibility {
        MemoryVisibility(scope: .personalAndProject(projectRoot: projectRoot))
    }

    static let personal = MemoryVisibility(scope: .personal)
    static let all = MemoryVisibility(scope: .all)

    static func project(_ root: String) -> MemoryVisibility {
        MemoryVisibility(scope: .project(root))
    }

    /// SQL over `memory` with the given alias. Arguments are always strings so the
    /// caller can concatenate them with its own without type bookkeeping.
    func clause(alias: String = "m") -> (sql: String, arguments: [String]) {
        var parts: [String] = []
        var arguments: [String] = []
        switch scope {
        case .personal:
            parts.append("\(alias).scope = 'user'")
        case .personalAndProject(let root):
            if let root, !root.isEmpty {
                parts.append("((\(alias).scope = 'user') OR "
                    + "(\(alias).scope = 'project' AND \(alias).workspace_root = ?))")
                arguments.append(root)
            } else {
                parts.append("\(alias).scope = 'user'")
            }
        case .project(let root):
            parts.append("(\(alias).scope = 'project' AND \(alias).workspace_root = ?)")
            arguments.append(root)
        case .all:
            break
        }
        if !includeHistory {
            parts.append("\(alias).archived = 0")
            parts.append("\(alias).merged_into IS NULL")
            parts.append("\(alias).id NOT IN "
                + "(SELECT supersedes_id FROM memory WHERE supersedes_id IS NOT NULL)")
        }
        if let source, !source.isEmpty {
            parts.append("\(alias).source = ?")
            arguments.append(source)
        }
        if !allowLocalOnly {
            parts.append("\(alias).local_only = 0")
        }
        return (parts.isEmpty ? "1=1" : parts.joined(separator: " AND "), arguments)
    }
}
