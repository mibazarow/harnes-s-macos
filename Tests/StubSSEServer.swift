import Foundation
import Network

/// Minimal HTTP/1.1 server for integration tests: serves a scripted SSE response.
final class StubSSEServer: @unchecked Sendable {
    private let listener: NWListener
    /// One entry per request; the last entry is reused once the list runs out.
    private let responses: [[String]]
    /// Artificial latency before the response is sent. Used by tests that need to prove
    /// two calls overlap in time.
    private let delayMs: Int
    /// Per-request status codes; the last one is reused. Empty means 200 for every reply.
    private let statusCodes: [Int]
    private var requestCount = 0
    private let queue = DispatchQueue(label: "stub-sse")
    private(set) var port: UInt16 = 0
    private(set) var receivedBodies: [String] = []
    private(set) var receivedHeaders: [String] = []
    private let lock = NSLock()

    convenience init(chunks: [String], delayMs: Int = 0) throws {
        try self.init(responses: [chunks], delayMs: delayMs)
    }

    init(responses: [[String]], delayMs: Int = 0, statusCodes: [Int] = []) throws {
        self.responses = responses
        self.delayMs = delayMs
        self.statusCodes = statusCodes
        self.listener = try NWListener(using: .tcp, on: .any)
    }

    func start() throws {
        let ready = DispatchSemaphore(value: 0)
        listener.stateUpdateHandler = { [weak self] state in
            if case .ready = state {
                self?.port = self?.listener.port?.rawValue ?? 0
                ready.signal()
            }
        }
        listener.newConnectionHandler = { [weak self] connection in
            self?.handle(connection)
        }
        listener.start(queue: queue)
        guard ready.wait(timeout: .now() + 5) == .success else {
            throw NSError(domain: "StubSSEServer", code: 1, userInfo: [NSLocalizedDescriptionKey: "server did not start"])
        }
    }

    func stop() {
        listener.cancel()
    }

    var baseURL: String {
        "http://127.0.0.1:\(port)/v1"
    }

    var bodies: [String] {
        lock.lock(); defer { lock.unlock() }
        return receivedBodies
    }

    var headers: [String] {
        lock.lock(); defer { lock.unlock() }
        return receivedHeaders
    }

    private func handle(_ connection: NWConnection) {
        connection.start(queue: queue)
        receiveRequest(connection, accumulated: Data())
    }

    private func receiveRequest(_ connection: NWConnection, accumulated: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 65_536) { [weak self] data, _, isComplete, error in
            guard let self else { connection.cancel(); return }
            var buffer = accumulated
            if let data { buffer.append(data) }

            if let headerEnd = buffer.range(of: Data("\r\n\r\n".utf8)) {
                let headerText = String(data: buffer[..<headerEnd.lowerBound], encoding: .utf8) ?? ""
                self.lock.lock()
                self.receivedHeaders.append(headerText)
                self.lock.unlock()
                let contentLength = Self.contentLength(in: headerText)
                let body = buffer[headerEnd.upperBound...]
                if body.count >= contentLength {
                    self.lock.lock()
                    self.receivedBodies.append(String(data: body.prefix(contentLength), encoding: .utf8) ?? "")
                    self.lock.unlock()
                    self.respond(connection)
                    return
                }
            }

            if isComplete || error != nil {
                connection.cancel()
                return
            }
            self.receiveRequest(connection, accumulated: buffer)
        }
    }

    private func respond(_ connection: NWConnection) {
        lock.lock()
        let index = min(requestCount, max(responses.count - 1, 0))
        requestCount += 1
        lock.unlock()

        let status = statusCodes.isEmpty ? 200 : statusCodes[min(index, statusCodes.count - 1)]
        var head = "HTTP/1.1 \(status) \(status == 200 ? "OK" : "Error")\r\n"
        if status == 200 {
            head += "Content-Type: text/event-stream\r\n"
        } else {
            head += "Content-Type: application/json\r\n"
        }
        head += "Cache-Control: no-cache\r\n"
        head += "Connection: close\r\n"
        head += "\r\n"

        let chunks = responses.isEmpty ? [] : responses[index]
        let body = chunks.map { "data: \($0)\n\n" }.joined() + "data: [DONE]\n\n"

        var payload = Data(head.utf8)
        payload.append(Data(body.utf8))

        let send = {
            connection.send(content: payload, isComplete: true, completion: .contentProcessed { _ in
                connection.cancel()
            })
        }
        if delayMs > 0 {
            // Delayed off the receive path on purpose: blocking this serial queue would
            // serialize the connections and hide the very overlap the test measures.
            queue.asyncAfter(deadline: .now() + .milliseconds(delayMs), execute: send)
        } else {
            send()
        }
    }

    private static func contentLength(in headers: String) -> Int {
        for line in headers.split(separator: "\r\n") {
            let parts = line.split(separator: ":", maxSplits: 1)
            guard parts.count == 2,
                  parts[0].trimmingCharacters(in: .whitespaces).lowercased() == "content-length" else { continue }
            return Int(parts[1].trimmingCharacters(in: .whitespaces)) ?? 0
        }
        return 0
    }
}