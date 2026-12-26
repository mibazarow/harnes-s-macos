import CryptoKit
import Foundation

struct SkillManifest: Sendable, Equatable {
    var name: String
    var summary: String
    var version: String?
    var triggers: [String]
    var allowedTools: [String]
    /// R77 contract: where it came from, when it applies, what proves success, changes.
    var source: String?
    var applicability: String?
    var resultCriterion: String?
    var history: String?
    var body: String

    static func parse(_ text: String, fallbackName: String) throws -> SkillManifest {
        let normalized = text.replacingOccurrences(of: "\r\n", with: "\n")
        let lines = normalized.components(separatedBy: "\n")

        var metadata: [String: String] = [:]
        var listValues: [String: [String]] = [:]
        var bodyLines: [String] = lines

        if let first = lines.first?.trimmingCharacters(in: .whitespaces),
           first == "---",
           let closing = lines.dropFirst().firstIndex(where: { $0.trimmingCharacters(in: .whitespaces) == "---" }) {
            let frontmatter = Array(lines[1..<closing])
            bodyLines = Array(lines[(closing + 1)...])
            parseFrontmatter(frontmatter, into: &metadata, lists: &listValues)
        } else {
            bodyLines = lines
        }

        let name = metadata["name"]?.trimmingCharacters(in: .whitespacesAndNewlines) ?? fallbackName
        guard !name.isEmpty else {
            throw ConfigurationError.invalidManifest("не указано имя скилла")
        }

        let body = bodyLines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !body.isEmpty else {
            throw ConfigurationError.invalidManifest("пустое тело скилла")
        }

        return SkillManifest(
            name: name,
            summary: metadata["description"] ?? metadata["summary"] ?? "",
            version: metadata["version"],
            triggers: listValues["triggers"] ?? [],
            allowedTools: listValues["allowed-tools"] ?? listValues["allowed_tools"] ?? [],
            source: metadata["source"] ?? metadata["provenance"],
            applicability: metadata["applicability"],
            resultCriterion: metadata["result-criterion"] ?? metadata["result_criterion"],
            history: metadata["history"],
            body: body
        )
    }

    private static func parseFrontmatter(
        _ lines: [String],
        into metadata: inout [String: String],
        lists: inout [String: [String]]
    ) {
        var currentListKey: String?
        var blockKey: String?
        var blockLines: [String] = []

        func flushBlock() {
            guard let key = blockKey else { return }
            let joined = blockLines
                .map { $0.trimmingCharacters(in: .whitespaces) }
                .filter { !$0.isEmpty }
                .joined(separator: " ")
            if !joined.isEmpty {
                metadata[key] = joined
            }
            blockKey = nil
            blockLines = []
        }

        for rawLine in lines {
            if blockKey != nil,
               rawLine.hasPrefix(" ") || rawLine.hasPrefix("\t") || rawLine.isEmpty {
                blockLines.append(rawLine)
                continue
            }
            flushBlock()

            let trimmed = rawLine.trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty { continue }

            if trimmed.hasPrefix("- ") {
                guard let key = currentListKey else { continue }
                lists[key, default: []].append(unquote(String(trimmed.dropFirst(2))))
                continue
            }

            guard let colon = trimmed.firstIndex(of: ":") else { continue }
            let key = String(trimmed[..<colon]).trimmingCharacters(in: .whitespaces).lowercased()
            var value = String(trimmed[trimmed.index(after: colon)...]).trimmingCharacters(in: .whitespaces)
            currentListKey = nil

            if value == ">" || value == "|" || value == ">-" || value == "|-" {
                blockKey = key
                blockLines = []
                continue
            }

            if value.isEmpty {
                currentListKey = key
                continue
            }

            if value.hasPrefix("["), value.hasSuffix("]") {
                let inner = String(value.dropFirst().dropLast())
                let items = inner
                    .split(separator: ",")
                    .map { unquote(String($0).trimmingCharacters(in: .whitespaces)) }
                    .filter { !$0.isEmpty }
                lists[key] = items
            } else {
                value = unquote(value)
                metadata[key] = value
            }
        }

        flushBlock()
    }

    private static func unquote(_ value: String) -> String {
        var value = value
        if value.count >= 2,
           (value.hasPrefix("\"") && value.hasSuffix("\"")) ||
           (value.hasPrefix("'") && value.hasSuffix("'")) {
            value = String(value.dropFirst().dropLast())
        }
        return value
    }
}

enum SkillScope: String, Sendable {
    case builtin
    case user
}

struct SkillRecord: Identifiable, Sendable, Equatable {
    let name: String
    let summary: String
    /// Frontmatter triggers, used to surface a skill for a matching request.
    let triggers: [String]
    let scope: SkillScope
    let directory: URL
    let enabled: Bool
    /// R77: the version/hash is fixed for a run; an update applies to the next one.
    var version: String? = nil
    var contentHash: String? = nil

    var id: String { "\(scope.rawValue):\(name)" }
}
extension SkillManifest {
    static func contentHash(_ text: String) -> String {
        SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
    }
}
