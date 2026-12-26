import Foundation

/// Milliseconds between an instant and now, without `Date` arithmetic.
enum Elapsed {
    static func millis(since start: ContinuousClock.Instant) -> Int {
        let elapsed = ContinuousClock.now - start
        return Int(elapsed.components.seconds * 1_000)
            + Int(elapsed.components.attoseconds / 1_000_000_000_000_000)
    }
}
