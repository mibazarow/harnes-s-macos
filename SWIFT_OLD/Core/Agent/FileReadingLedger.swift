import Foundation

/// Remembers which files the agent has actually read, and when.
///
/// A write is no longer refused for an unread or stale file; the ledger exists so
/// `fs_read` can warn that line numbers may have moved since the last read.
actor FileReadingLedger {
    struct Stamp: Sendable, Equatable {
        let modified: Date
        let size: Int
    }

    enum Status: Sendable, Equatable {
        case fresh
        case neverRead
        case changed
    }

    private var stamps: [String: Stamp] = [:]

    func note(_ url: URL) {
        stamps[url.standardizedFileURL.path] = Self.stamp(of: url)
    }

    func forget(_ url: URL) {
        stamps.removeValue(forKey: url.standardizedFileURL.path)
    }

    func status(of url: URL) -> Status {
        let key = url.standardizedFileURL.path
        guard let stamp = stamps[key] else { return .neverRead }
        guard let current = Self.stamp(of: url) else { return .changed }
        return current == stamp ? .fresh : .changed
    }

    private static func stamp(of url: URL) -> Stamp? {
        guard let attributes = try? FileManager.default.attributesOfItem(atPath: url.path),
              let modified = attributes[.modificationDate] as? Date,
              let size = attributes[.size] as? NSNumber else { return nil }
        return Stamp(modified: modified, size: size.intValue)
    }
}
