import Foundation

/// R72: a checked source. `retrievedAt` is when we fetched it; `publishedAt` is only
/// what the page declared, never the fetch time.
struct KnowledgeObservation: Identifiable, Sendable, Equatable {
    enum Kind: String, Codable, Sendable, CaseIterable {
        case price, api, version, event, general

        var ttl: TimeInterval {
            switch self {
            case .price: return 6 * 3_600
            case .api: return 7 * 86_400
            case .version: return 30 * 86_400
            case .event: return 24 * 3_600
            case .general: return 30 * 86_400
            }
        }
    }

    let id: String
    let query: String?
    let kind: Kind
    let statement: String
    let url: String
    let finalURL: String?
    let title: String?
    let retrievedAt: String
    let publishedAt: String?
    let quote: String?
    let textHash: String
    let scope: String
    let workspaceRoot: String?
    let ttlSeconds: Int
    let revisionOf: String?

    func isFresh(now: Date = Date()) -> Bool {
        guard let date = ISO8601DateFormatter().date(from: retrievedAt) else { return false }
        return now.timeIntervalSince(date) <= Double(ttlSeconds)
    }

    func ageDescription(now: Date = Date()) -> String {
        guard let date = ISO8601DateFormatter().date(from: retrievedAt) else { return "дата неизвестна" }
        let hours = Int(now.timeIntervalSince(date) / 3_600)
        return hours < 1 ? "меньше часа" : "\(hours) ч"
    }
}

/// HTML metadata parsed without inventing a publication date.
struct WebMetadata: Equatable, Sendable {
    let title: String?
    let publishedAt: String?
    let finalURL: String?

    static func parse(html: String, finalURL: String?) -> WebMetadata {
        let title = firstMatch(html, #"<title[^>]*>(.*?)</title>"#)
        var published: String?
        for pattern in [
            #"<meta[^>]+property=["']article:published_time["'][^>]+content=["']([^"']+)"#,
            #"<meta[^>]+name=["']datePublished["'][^>]+content=["']([^"']+)"#,
            #"<meta[^>]+itemprop=["']datePublished["'][^>]+content=["']([^"']+)"#,
            #""datePublished"\s*:\s*"([^"]+)""#
        ] {
            if let value = firstMatch(html, pattern), !value.isEmpty {
                published = value
                break
            }
        }
        return WebMetadata(title: title, publishedAt: published, finalURL: finalURL)
    }

    private static func firstMatch(_ text: String, _ pattern: String) -> String? {
        guard let regex = try? NSRegularExpression(pattern: pattern,
                                                   options: [.caseInsensitive, .dotMatchesLineSeparators]),
              let match = regex.firstMatch(in: text, range: NSRange(text.startIndex..., in: text)),
              match.numberOfRanges > 1,
              let range = Range(match.range(at: 1), in: text) else { return nil }
        return String(text[range]).trimmingCharacters(in: .whitespacesAndNewlines)
    }
}
