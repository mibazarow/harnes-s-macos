import Foundation

extension ToolRegistry {
    /// R20.5 / R52: copy, move and mkdir without a shell. Overwrite is refused by
    /// default; replacing an existing destination always has a restore point, and the
    /// old destination is never removed before a verified copy exists.
    ///
    /// Symlinks: guards check the final target, while the operation itself acts on the
    /// named path (a copied symlink stays a symlink). Hardlinks are not preserved by a
    /// snapshot/restore: the restored path gets a new inode, other links keep the old
    /// content.
    func fileOperation(_ action: String, _ args: [String: Any]) async throws -> ToolResult {
        switch action {
        case "copy", "move":
            return try await transfer(action, args)
        case "mkdir":
            guard let path = args["path"] as? String else { return .fail("path обязателен") }
            let url = resolve(path)
            if let refusal = writeGuard(url) { return refusal }
            if FileManager.default.fileExists(atPath: url.path) {
                return .ok("Каталог уже существует: \(display(url))")
            }
            try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
            return .ok("Создан каталог: \(display(url))")
        default:
            return .fail("action: copy | move | mkdir")
        }
    }

    private func transfer(_ action: String, _ args: [String: Any]) async throws -> ToolResult {
        guard let from = args["from"] as? String, let to = args["to"] as? String else {
            return .fail("from и to обязательны")
        }
        let source = resolve(from)
        let destination = resolve(to)
        guard FileManager.default.fileExists(atPath: source.path) else {
            return .fail("Источник не найден: \(display(source))")
        }
        // Compare final paths, not the typed spelling: two symlinks can name one file.
        let sourceFinal = Self.finalTarget(source)
        let destinationFinal = Self.finalTarget(destination)
        if sourceFinal.path == destinationFinal.path {
            return .fail("from и to — один и тот же файл: \(display(source)).")
        }
        // A move changes the source too, so the source must also pass the guard.
        if action == "move", let refusal = writeGuard(source) { return refusal }
        if let refusal = writeGuard(destination) { return refusal }
        if Self.isDescendant(source, of: destination) {
            return .fail("Источник находится внутри назначения: копирование каталога в себя.")
        }
        if Self.isDescendant(destination, of: source) {
            return .fail("Назначение находится внутри источника: каталог скопировал бы себя.")
        }

        if action == "move", !isInsideWorkspace(destination),
           !(Self.bool(args, "confirm") ?? false) {
            return .fail("Перенос за пределы рабочей папки требует confirm: true "
                + "(\(display(destination))).")
        }

        let overwrite = Self.bool(args, "overwrite") ?? false
        let exists = FileManager.default.fileExists(atPath: destination.path)
        if exists, !overwrite {
            return .fail("Назначение уже существует: \(display(destination)). "
                + "Передай overwrite: true, если его можно заменить.")
        }

        let dryRun = Self.bool(args, "dry_run") ?? false
        let files = countFiles(source)
        if dryRun {
            return .ok("План: \(action == "copy" ? "скопировать" : "перенести") "
                + "\(display(source)) → \(display(destination)), файлов: \(files)"
                + (exists ? " (перезапись)" : ""))
        }

        // A version of the current destination is mandatory before it is replaced.
        if exists, let refusal = await snapshotForMutation(destination) { return refusal }

        try AppPaths.ensureDirectory(destination.deletingLastPathComponent())
        let staged = destination.deletingLastPathComponent()
            .appendingPathComponent(".harness-stage-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: staged) }

        do {
            if action == "copy" {
                try FileManager.default.copyItem(at: source, to: staged)
            } else {
                try FileManager.default.moveItem(at: source, to: staged)
            }
        } catch {
            return .fail("Подготовка копии не удалась, назначение не тронуто: "
                + error.localizedDescription)
        }
        if let problem = verifyStaging(source: source, staged: staged, wasMove: action == "move") {
            if action == "move" { try? FileManager.default.moveItem(at: staged, to: source) }
            return .fail(problem)
        }

        var backup: URL?
        do {
            if exists, !isDirectory(destination) {
                // Same-volume atomic replace for files. On failure the original stays.
                _ = try FileManager.default.replaceItemAt(destination, withItemAt: staged)
            } else {
                if exists {
                    let saved = destination.deletingLastPathComponent()
                        .appendingPathComponent(".harness-backup-\(UUID().uuidString)")
                    try FileManager.default.moveItem(at: destination, to: saved)
                    backup = saved
                }
                // Re-check immediately before the swap: a person may have created the
                // destination while the copy was being prepared.
                if FileManager.default.fileExists(atPath: destination.path) {
                    throw ConfigurationError.invalidArguments(
                        "Назначение появилось заново за время копирования: \(display(destination)). "
                        + "Ничего не заменено."
                    )
                }
                try FileManager.default.moveItem(at: staged, to: destination)
            }
        } catch {
            if let backup { try? FileManager.default.moveItem(at: backup, to: destination) }
            if action == "move", !FileManager.default.fileExists(atPath: source.path),
               FileManager.default.fileExists(atPath: staged.path) {
                try? FileManager.default.moveItem(at: staged, to: source)
            }
            return .fail("Замена не удалась, прежнее назначение сохранено: "
                + error.localizedDescription)
        }
        if let backup { try? FileManager.default.removeItem(at: backup) }

        return .ok("\(action == "copy" ? "Скопировано" : "Перенесено"): "
            + "\(display(source)) → \(display(destination)), файлов: \(files)"
            + (exists ? " (перезаписано)" : ""))
    }

    /// A staging copy is only trusted when it has the same shape as the source.
    private func verifyStaging(source: URL, staged: URL, wasMove: Bool) -> String? {
        let manager = FileManager.default
        guard manager.fileExists(atPath: staged.path) else {
            return "Staging-копия не создана, назначение не тронуто."
        }
        // A move is a rename of the source itself; there is no second copy to compare.
        if wasMove { return nil }
        if isDirectory(source) {
            guard countFiles(source) == countFiles(staged) else {
                return "Staging-копия не совпала по числу файлов, назначение не тронуто."
            }
        } else {
            let sourceSize = (try? manager.attributesOfItem(atPath: source.path))?[.size]
                as? NSNumber
            let stagedSize = (try? manager.attributesOfItem(atPath: staged.path))?[.size]
                as? NSNumber
            if let sourceSize, let stagedSize, sourceSize != stagedSize {
                return "Staging-копия не совпала по размеру, назначение не тронуто."
            }
            if sourceSize == nil || stagedSize == nil {
                return "Размер staging-копии не прочитан, назначение не тронуто."
            }
        }
        return nil
    }

    private func isDirectory(_ url: URL) -> Bool {
        var isDirectory: ObjCBool = false
        FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory)
        return isDirectory.boolValue
    }

    private static func isDescendant(_ child: URL, of parent: URL) -> Bool {
        let childPath = finalTarget(child).path
        let parentPath = finalTarget(parent).path
        return childPath != parentPath && childPath.hasPrefix(parentPath + "/")
    }

    private func isInsideWorkspace(_ url: URL) -> Bool {
        let root = workspace.standardizedFileURL.path
        let path = url.standardizedFileURL.path
        return path == root || path.hasPrefix(root + "/")
    }

    private func countFiles(_ url: URL) -> Int {
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory) else {
            return 0
        }
        guard isDirectory.boolValue else { return 1 }
        let enumerator = FileManager.default.enumerator(
            at: url, includingPropertiesForKeys: [.isRegularFileKey]
        )
        var count = 0
        while let item = enumerator?.nextObject() as? URL {
            let values = try? item.resourceValues(forKeys: [.isRegularFileKey])
            if values?.isRegularFile == true { count += 1 }
        }
        return count
    }
}
