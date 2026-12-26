import Foundation

enum AppPaths {
    #if DEBUG
    /// R56: an in-memory test database does not stop a test from writing reports,
    /// artifacts or logs into the user's real data folder. Every XCTest run gets its
    /// own throwaway profile instead, so parallel and repeated runs cannot collide.
    private static let testProfileDirectory: URL = {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("harness-tests", isDirectory: true)
            .appendingPathComponent(
                String(ProcessInfo.processInfo.processIdentifier), isDirectory: true
            )
    }()

    private static var isRunningTests: Bool {
        ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil
    }
    #endif

    static var dataDirectory: URL {
        #if DEBUG
        // Demo and screenshot runs use a throwaway folder instead of the real one.
        // Not compiled into Release, so a shipped build always uses the real path.
        if let override = ProcessInfo.processInfo.environment["HARNESS_DATA_DIR"],
           !override.trimmingCharacters(in: .whitespaces).isEmpty {
            return URL(fileURLWithPath: override, isDirectory: true)
        }
        // An explicit profile always wins; otherwise tests never touch the real folder.
        if isRunningTests {
            return testProfileDirectory
        }
        #endif
        return realDataDirectory
    }

    /// The shipped folder. Tests never write here; only the shared, read-only model
    /// weights are read from it.
    private static var realDataDirectory: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("HARNES_S_DATA", isDirectory: true)
    }

    static var databaseDirectory: URL {
        dataDirectory.appendingPathComponent("database", isDirectory: true)
    }

    static var databaseURL: URL {
        databaseDirectory.appendingPathComponent("harness.db")
    }

    static var configDirectory: URL {
        dataDirectory.appendingPathComponent("config", isDirectory: true)
    }

    static var userSkillsDirectory: URL {
        configDirectory.appendingPathComponent("skills", isDirectory: true)
    }

    static var mcpConfigURL: URL {
        configDirectory.appendingPathComponent("mcp.json")
    }

    static var modelsDirectory: URL {
        dataDirectory.appendingPathComponent("models", isDirectory: true)
    }

    /// Where the EmbeddingGemma 2 files live. Downloaded after install, not shipped
    /// inside the app bundle, so the data folder stays the one movable unit.
    ///
    /// Tests read the installed model instead of downloading a second copy: weights are
    /// reproducible and R55 explicitly allows not duplicating them. An isolated profile
    /// that does contain its own model wins, so a test can install one locally.
    static var embeddingModelDirectory: URL {
        #if DEBUG
        if isRunningTests {
            let isolated = testProfileDirectory
                .appendingPathComponent("models/embeddinggemma-2", isDirectory: true)
            if FileManager.default.fileExists(atPath: isolated.path) {
                return isolated
            }
            let installed = realDataDirectory
                .appendingPathComponent("models/embeddinggemma-2", isDirectory: true)
            if FileManager.default.fileExists(atPath: installed.path) {
                return installed
            }
        }
        #endif
        return modelsDirectory.appendingPathComponent("embeddinggemma-2", isDirectory: true)
    }

    /// The folder tools treat as the project root. R20.4: the user can switch it with
    /// the `workspace` tool; the choice lives in `config/workspaces.json` and falls back
    /// to the default folder when the chosen one disappeared.
    static var workspaceDirectory: URL {
        WorkspaceBookmarks.current()
    }

    /// The folder a fresh install starts in; also the fallback for a missing bookmark.
    static var defaultWorkspaceDirectory: URL {
        dataDirectory.appendingPathComponent("workspace", isDirectory: true)
    }

    static var artifactsDirectory: URL {
        dataDirectory.appendingPathComponent("artifacts", isDirectory: true)
    }

    static var versionsDirectory: URL {
        dataDirectory.appendingPathComponent("versions", isDirectory: true)
    }

    static var trashDirectory: URL {
        dataDirectory.appendingPathComponent("trash", isDirectory: true)
    }

    static var logsDirectory: URL {
        dataDirectory.appendingPathComponent("logs", isDirectory: true)
    }

    static var backupsDirectory: URL {
        dataDirectory.appendingPathComponent("backups", isDirectory: true)
    }

    static func bootstrap() throws {
        for directory in [
            dataDirectory,
            databaseDirectory,
            configDirectory,
            userSkillsDirectory,
            modelsDirectory,
            defaultWorkspaceDirectory,
            artifactsDirectory,
            versionsDirectory,
            trashDirectory,
            logsDirectory,
            backupsDirectory
        ] {
            try ensureDirectory(directory)
        }
    }

    static func ensureDirectory(_ url: URL) throws {
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    }
}