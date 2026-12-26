import ApplicationServices
import Foundation

/// A snapshot of an accessibility subtree. Pure data so rendering and search are
/// testable without a window server (R18.2).
struct AXNode: Sendable, Equatable {
    var role: String
    var title: String
    var value: String
    var identifier: String
    var position: CGPoint?
    var size: CGSize?
    var enabled: Bool
    var path: [Int]
    var children: [AXNode]
    /// F1: password/secure text field. Its value is never rendered or searched.
    var isSecure: Bool = false

    var center: CGPoint? {
        guard let position, let size else { return nil }
        return CGPoint(x: position.x + size.width / 2, y: position.y + size.height / 2)
    }

    /// `depth` counts from this node; decorative leaves are dropped to keep the tree
    /// small enough for a model to read.
    func lines(depth: Int, maxNodes: Int, budget: inout Int) -> [String] {
        guard budget > 0 else { return [] }
        budget -= 1
        var text = "\(String(repeating: "  ", count: depth))\(path.description) \(role)"
        if isSecure {
            text += " value=••••"
        } else if !value.isEmpty {
            text += " value=\(value.prefix(80))"
        }
        if !title.isEmpty { text += " «\(title)»" }
        if !identifier.isEmpty { text += " #\(identifier)" }
        if let position, let size {
            text += " \(Int(position.x)),\(Int(position.y)) \(Int(size.width))×\(Int(size.height))"
        }
        if !enabled { text += " disabled" }
        var result = [text]
        guard depth < 7 else { return result }
        for child in children where budget > 0 {
            result += child.lines(depth: depth + 1, maxNodes: maxNodes, budget: &budget)
        }
        return result
    }

    /// Depth-first search over role/title/value/identifier. `regex` switches matching
    /// mode; an invalid pattern matches nothing.
    func search(_ query: String, regex: Bool, limit: Int, budget: inout Int) -> [AXNode] {
        guard budget > 0, limit > 0 else { return [] }
        budget -= 1
        var found: [AXNode] = []
        if isMatch(query, regex: regex) { found.append(self) }
        for child in children {
            guard found.count < limit else { break }
            found += child.search(query, regex: regex, limit: limit - found.count, budget: &budget)
        }
        return found
    }

    private func isMatch(_ query: String, regex: Bool) -> Bool {
        // F1: a secure field's value is not indexed; only its role, title, id.
        let fields = isSecure ? [role, title, identifier] : [role, title, value, identifier]
        if regex {
            guard let expression = try? NSRegularExpression(pattern: query, options: [.caseInsensitive]) else {
                return false
            }
            return fields.contains { field in
                expression.firstMatch(in: field, range: NSRange(field.startIndex..., in: field)) != nil
            }
        }
        return fields.contains { $0.localizedCaseInsensitiveContains(query) }
    }
}

enum AXBridge {
    /// Свой собственный процесс.
    ///
    /// К нему AX-запросы идут не через сервер доступности, а прямо внутри
    /// процесса — и попадают в SwiftUI, который к AX относится как к чему-то,
    /// что спрашивают только с главного потока. Мы спрашиваем из фонового
    /// (агент работает в cooperative-пуле), AttributeGraph не потокобезопасен,
    /// и `swift_beginAccess` падает с SIGSEGV. Поэтому себя не опрашиваем.
    static var ownPID: pid_t { ProcessInfo.processInfo.processIdentifier }

    static func isSelf(_ pid: pid_t) -> Bool { pid == ownPID }

    static func attribute(_ element: AXUIElement, _ key: String) -> CFTypeRef? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, key as CFString, &value) == .success else {
            return nil
        }
        return value
    }

    static func string(_ element: AXUIElement, _ key: String) -> String {
        (attribute(element, key) as? String) ?? ""
    }

    static func frame(_ element: AXUIElement) -> (CGPoint, CGSize)? {
        var point = CGPoint.zero
        var size = CGSize.zero
        var hasPoint = false
        var hasSize = false
        // Каст только после проверки типа: приложение вправе вернуть на месте AXValue
        // что угодно, и слепой `as!` — падение всего агента из-за одного чужого окна.
        if let raw = attribute(element, kAXPositionAttribute),
           CFGetTypeID(raw) == AXValueGetTypeID() {
            hasPoint = AXValueGetValue(raw as! AXValue, .cgPoint, &point)
        }
        if let raw = attribute(element, kAXSizeAttribute),
           CFGetTypeID(raw) == AXValueGetTypeID() {
            hasSize = AXValueGetValue(raw as! AXValue, .cgSize, &size)
        }
        return hasPoint && hasSize ? (point, size) : nil
    }

    static func children(_ element: AXUIElement) -> [AXUIElement] {
        (attribute(element, kAXChildrenAttribute) as? [AXUIElement]) ?? []
    }

    static func snapshot(_ element: AXUIElement, path: [Int] = [], depth: Int = 0,
                         budget: inout Int) -> AXNode {
        budget -= 1
        // Себя не обходим: AX-запрос к своему же процессу остаётся внутри
        // процесса и падает в SwiftUI (см. комментарий в `uiTool`).
        var owner: pid_t = 0
        if AXUIElementGetPid(element, &owner) == .success, owner == ownPID {
            return AXNode(role: "self", title: "", value: "", identifier: "",
                          position: nil, size: nil, enabled: true, path: path, children: [])
        }
        let role = string(element, kAXRoleAttribute)
        let title = string(element, kAXTitleAttribute)
        let isSecure = SecureInput.isSecure(element: element)
        // Never keep the password in the snapshot at all, even if a caller later
        // reads the node directly instead of `lines`.
        let value = isSecure ? "" : string(element, kAXValueAttribute)
        let identifier = string(element, kAXIdentifierAttribute)
        let enabled = (attribute(element, kAXEnabledAttribute) as? Bool) ?? true
        var node = AXNode(
            role: role, title: title, value: value, identifier: identifier,
            position: nil, size: nil, enabled: enabled, path: path, children: [],
            isSecure: isSecure
        )
        if let frame = frame(element) {
            node.position = frame.0
            node.size = frame.1
        }
        guard depth < 8, budget > 0 else { return node }
        var index = 0
        for child in children(element) {
            guard budget > 0 else { break }
            node.children.append(snapshot(child, path: path + [index], depth: depth + 1, budget: &budget))
            index += 1
        }
        return node
    }

    static func element(at path: [Int], in root: AXUIElement) -> AXUIElement? {
        var current = root
        for index in path {
            let kids = children(current)
            guard index >= 0, index < kids.count else { return nil }
            current = kids[index]
        }
        return current
    }
}
