import Foundation
import Observation

@MainActor
@Observable
final class AppSettings {
    private enum Key {
        static let fontSize = "fontSize"

        static let showTimestamps = "showTimestamps"
        static let compactionThresholdPercent = "compactionThresholdPercent"
        static let autopilot = "autopilot"
        static let answerLength = "answerLength"
        static let dryRunGUI = "dryRunGUI"
    }

    private let defaults: UserDefaults

    var fontSize: Double {
        didSet { defaults.set(fontSize, forKey: Key.fontSize) }
    }

    var fontFamily: String {
        didSet { defaults.set(fontFamily, forKey: AppFont.familyKey) }
    }

    /// Step 3: off by default. When on, the interface uses Nordwand Mono again.
    var monoInterface: Bool {
        didSet { defaults.set(monoInterface, forKey: AppFont.monoInterfaceKey) }
    }

    var showTimestamps: Bool {
        didSet { defaults.set(showTimestamps, forKey: Key.showTimestamps) }
    }

    var compactionThresholdPercent: Double {
        didSet { defaults.set(compactionThresholdPercent, forKey: Key.compactionThresholdPercent) }
    }

    var autopilot: Bool {
        didSet { defaults.set(autopilot, forKey: Key.autopilot) }
    }

    /// F4: show what mouse/keyboard/UI calls would do without posting any event.
    var dryRunGUI: Bool {
        didSet { defaults.set(dryRunGUI, forKey: Key.dryRunGUI) }
    }

    /// R75: brevity is a content instruction, not sampling temperature.
    var answerLength: String {
        didSet { defaults.set(answerLength, forKey: Key.answerLength) }
    }

    /// Raw "provider id + model" from the Providers tab. Empty means "not chosen yet".
    var mainModel: String {
        didSet { defaults.set(mainModel, forKey: ModelSelection.mainModelKey) }
    }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        let storedFontSize = defaults.double(forKey: Key.fontSize)
        self.fontSize = storedFontSize > 0 ? storedFontSize : FontSize.transcriptDefault

        self.fontFamily = defaults.string(forKey: AppFont.familyKey) ?? AppFont.bundledFamily
        self.monoInterface = defaults.bool(forKey: AppFont.monoInterfaceKey)

        if defaults.object(forKey: Key.showTimestamps) == nil {
            self.showTimestamps = true
        } else {
            self.showTimestamps = defaults.bool(forKey: Key.showTimestamps)
        }

        let storedThreshold = defaults.double(forKey: Key.compactionThresholdPercent)
        self.compactionThresholdPercent = storedThreshold > 0 ? storedThreshold : 80
        self.autopilot = defaults.bool(forKey: Key.autopilot)
        self.dryRunGUI = defaults.bool(forKey: Key.dryRunGUI)
        self.answerLength = defaults.string(forKey: Key.answerLength) ?? "balanced"
        self.mainModel = defaults.string(forKey: ModelSelection.mainModelKey) ?? ""
    }
}
