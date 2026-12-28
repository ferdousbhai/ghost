import Foundation

// MARK: - Errors

public enum GhostClientError: Error, LocalizedError, Equatable, Sendable {
    case invalidURL(String)
    case unauthorized(String)
    case httpStatus(Int, String)
    case protocolError(String)
    case transport(String)

    public var errorDescription: String? {
        switch self {
        case .invalidURL(let s): return "Invalid URL: \(s)"
        case .unauthorized(let s): return s
        case .httpStatus(let code, let msg): return "HTTP \(code): \(msg)"
        case .protocolError(let msg): return msg
        case .transport(let msg): return msg
        }
    }
}

// MARK: - SSE Frame Parser

public struct SSEFrame: Equatable, Sendable {
    public let event: String?
    public let id: String?
    public let data: String

    public init(event: String?, id: String?, data: String) {
        self.event = event
        self.id = id
        self.data = data
    }
}

/// Incremental RFC 8895 / WHATWG Server-Sent Events parser operating on arbitrary byte chunks.
public struct SSEParser: Sendable {
    private var rawBuffer = Data()
    private var currentEvent: String?
    private var currentID: String?
    private var dataLines: [String] = []

    public init() {}

    public mutating func feed(_ chunk: Data) -> [SSEFrame] {
        guard !chunk.isEmpty else { return [] }
        rawBuffer.append(chunk)
        var frames: [SSEFrame] = []

        while let newlineIdx = rawBuffer.firstIndex(of: UInt8(ascii: "\n")) {
            var lineBytes = rawBuffer[rawBuffer.startIndex..<newlineIdx]
            rawBuffer.removeSubrange(rawBuffer.startIndex...newlineIdx)
            if lineBytes.last == UInt8(ascii: "\r") {
                lineBytes = lineBytes.dropLast()
            }
            let line = String(decoding: lineBytes, as: UTF8.self)
            if let frame = processLine(line) {
                frames.append(frame)
            }
        }
        return frames
    }

    public mutating func finish() -> [SSEFrame] {
        var frames: [SSEFrame] = []
        if !rawBuffer.isEmpty {
            var lineBytes = rawBuffer[...]
            rawBuffer.removeAll(keepingCapacity: false)
            if lineBytes.last == UInt8(ascii: "\r") {
                lineBytes = lineBytes.dropLast()
            }
            let line = String(decoding: lineBytes, as: UTF8.self)
            if let frame = processLine(line) {
                frames.append(frame)
            }
        }
        if let flushed = flushFrame() {
            frames.append(flushed)
        }
        return frames
    }

    private mutating func processLine(_ line: String) -> SSEFrame? {
        if line.isEmpty {
            return flushFrame()
        }
        if line.hasPrefix(":") {
            // Comment / keepalive line (e.g. `: keepalive`).
            return nil
        }
        let field: String
        let value: String
        if let colon = line.firstIndex(of: ":") {
            field = String(line[..<colon])
            var rest = line[line.index(after: colon)...]
            if rest.first == " " {
                rest = rest.dropFirst()
            }
            value = String(rest)
        } else {
            field = line
            value = ""
        }

        switch field {
        case "event":
            currentEvent = value
        case "id":
            if !value.contains("\0") {
                currentID = value
            }
        case "data":
            dataLines.append(value)
        default:
            break
        }
        return nil
    }

    private mutating func flushFrame() -> SSEFrame? {
        defer {
            currentEvent = nil
            currentID = nil
            dataLines.removeAll(keepingCapacity: true)
        }
        guard !dataLines.isEmpty else { return nil }
        return SSEFrame(
            event: currentEvent,
            id: currentID,
            data: dataLines.joined(separator: "\n")
        )
    }
}

// MARK: - HTTP + SSE Client

/// Async URLSession client for `ghostd` (`127.0.0.1:7717` or Tailscale Serve) and `for-youd` (`127.0.0.1:7719`).
public final class GhostClient: @unchecked Sendable {
    public let ghostEndpoint: GhostEndpoint
    public let forYouEndpoint: ForYouEndpoint?
    private let session: URLSession
    private let decoder: JSONDecoder

    public init(
        ghostEndpoint: GhostEndpoint,
        forYouEndpoint: ForYouEndpoint? = nil,
        session: URLSession? = nil
    ) {
        self.ghostEndpoint = ghostEndpoint
        self.forYouEndpoint = forYouEndpoint
        if let session {
            self.session = session
        } else {
            let config = URLSessionConfiguration.ephemeral
            config.timeoutIntervalForRequest = 30
            config.timeoutIntervalForResource = 0
            config.waitsForConnectivity = false
            self.session = URLSession(configuration: config)
        }
        self.decoder = JSONDecoder()
    }

    public convenience init(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        session: URLSession? = nil
    ) throws {
        let ghost = try GhostConfigResolver.resolveGhost(environment: environment, homeDirectory: homeDirectory)
        let forYou = try? GhostConfigResolver.resolveForYou(environment: environment, homeDirectory: homeDirectory)
        self.init(ghostEndpoint: ghost, forYouEndpoint: forYou, session: session)
    }

    // MARK: - ghostd Control Routes

    public func fetchGhost() async throws -> GhostSummary {
        let data = try await requestGhost(method: "GET", path: "/api/ghost")
        return try decode(GhostSummary.self, from: data)
    }

    public func setModel(_ target: String) async throws -> GhostModelUpdateResponse {
        let payload = try JSONSerialization.data(withJSONObject: ["model": target])
        let data = try await requestGhost(method: "PUT", path: "/api/ghost/model", body: payload)
        return try decode(GhostModelUpdateResponse.self, from: data)
    }

    public func setModelOrder(_ order: [String]) async throws {
        let payload = try JSONSerialization.data(withJSONObject: ["order": order])
        _ = try await requestGhost(method: "PUT", path: "/api/ghost/model-order", body: payload)
    }

    public func resetModelOrder() async throws {
        let payload = try JSONSerialization.data(withJSONObject: ["order": "default"])
        _ = try await requestGhost(method: "PUT", path: "/api/ghost/model-order", body: payload)
    }

    public func fetchModels(query: String? = nil) async throws -> [GhostListedModel] {
        var queryItems: [URLQueryItem] = []
        if let query, !query.isEmpty {
            queryItems.append(URLQueryItem(name: "q", value: query))
        }
        let data = try await requestGhost(method: "GET", path: "/api/ghost/models", queryItems: queryItems)
        struct Envelope: Decodable { let models: [GhostListedModel] }
        return try decode(Envelope.self, from: data).models
    }

    public func fetchAccounts() async throws -> [GhostAccountSummary] {
        let data = try await requestGhost(method: "GET", path: "/api/accounts")
        struct Envelope: Decodable { let accounts: [GhostAccountSummary] }
        return try decode(Envelope.self, from: data).accounts
    }

    public func saveApiAccount(
        provider: String,
        apiKey: String,
        label: String? = nil,
        baseURL: String? = nil,
        apiProtocol: String? = nil,
        defaultModel: String? = nil,
        verify: Bool = true
    ) async throws -> GhostAccountSummary {
        var body: [String: Any] = [
            "provider": provider,
            "apiKey": apiKey,
            "verify": verify,
        ]
        if let label, !label.isEmpty { body["label"] = label }
        if let baseURL, !baseURL.isEmpty { body["baseUrl"] = baseURL }
        if let apiProtocol, !apiProtocol.isEmpty { body["protocol"] = apiProtocol }
        if let defaultModel, !defaultModel.isEmpty { body["defaultModel"] = defaultModel }
        let payload = try JSONSerialization.data(withJSONObject: body)
        let data = try await requestGhost(method: "POST", path: "/api/accounts/api", body: payload)
        struct Envelope: Decodable { let account: GhostAccountSummary }
        return try decode(Envelope.self, from: data).account
    }

    public func removeApiAccount(id: String) async throws {
        let encoded = id.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? id
        _ = try await requestGhost(method: "DELETE", path: "/api/accounts/api/\(encoded)")
    }

    public func removeSubAccount(target: String) async throws {
        let encoded = target.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? target
        _ = try await requestGhost(method: "DELETE", path: "/api/accounts/sub/\(encoded)")
    }

    public func fetchStatus() async throws -> GhostStatus {
        let data = try await requestGhost(method: "GET", path: "/api/status")
        return try decode(GhostStatus.self, from: data)
    }

    public func fetchConversation(includeClosed: Bool = false) async throws -> GhostConversation {
        let path = includeClosed ? "/api/conversation?closed=1" : "/api/conversation"
        let data = try await requestGhost(method: "GET", path: path)
        return try decode(GhostConversation.self, from: data)
    }

    public func fetchTranscript(
        limit: Int = 60,
        offset: Int? = nil,
        tail: Bool = true,
        lane: String? = nil
    ) async throws -> GhostTranscriptPage {
        var queryItems = [URLQueryItem(name: "limit", value: String(limit))]
        if let offset {
            queryItems.append(URLQueryItem(name: "offset", value: String(offset)))
        } else if tail {
            queryItems.append(URLQueryItem(name: "tail", value: "1"))
        }
        if let lane, !lane.isEmpty {
            queryItems.append(URLQueryItem(name: "lane", value: lane))
            queryItems.append(URLQueryItem(name: "view", value: "messages"))
        }
        let data = try await requestGhost(method: "GET", path: "/api/conversation/transcript", queryItems: queryItems)
        return try decode(GhostTranscriptPage.self, from: data)
    }

    public func answerQuestion(
        text: String? = nil,
        selected: [String]? = nil,
        other: String? = nil,
        answers: [String: Any]? = nil,
        cancel: Bool = false
    ) async throws {
        var body: [String: Any] = [:]
        if cancel {
            body["cancel"] = true
        } else if let answers {
            body["answers"] = answers
        } else if let selected {
            body["selected"] = selected
            if let other, !other.isEmpty {
                body["other"] = other
            }
        } else if let text {
            body["text"] = text
        }
        let payload = try JSONSerialization.data(withJSONObject: body)
        _ = try await requestGhost(method: "POST", path: "/api/conversation/answer", body: payload)
    }

    public func stopTurn(lane: String? = nil, all: Bool = false) async throws {
        var body: [String: Any] = ["all": all]
        if let lane, !lane.isEmpty {
            body["lane"] = lane
        }
        let payload = try JSONSerialization.data(withJSONObject: body)
        _ = try await requestGhost(method: "POST", path: "/api/conversation/stop", body: payload)
    }

    public func deleteConversation() async throws {
        _ = try await requestGhost(method: "DELETE", path: "/api/conversation")
    }

    public func markRead(lane: String? = nil) async throws {
        var body: [String: Any] = [:]
        if let lane, !lane.isEmpty {
            body["lane"] = lane
        }
        let payload = try JSONSerialization.data(withJSONObject: body)
        _ = try await requestGhost(method: "PUT", path: "/api/conversation/read", body: payload)
    }

    // MARK: - ghostd SSE Streams

    /// Streams turn events from `POST /api/messages`.
    public func sendMessage(
        prompt: String,
        lane: String? = nil,
        viewingLane: String? = nil,
        aside: Bool = false,
        queueIfBusy: Bool = false,
        requestId: String? = nil
    ) -> AsyncThrowingStream<GhostTurnEvent, Error> {
        var body: [String: Any] = [
            "prompt": prompt,
            "aside": aside,
            "queueIfBusy": queueIfBusy,
        ]
        if let lane, !lane.isEmpty { body["lane"] = lane }
        if let viewingLane, !viewingLane.isEmpty { body["viewingLane"] = viewingLane }
        if let requestId, !requestId.isEmpty { body["requestId"] = requestId }

        return AsyncThrowingStream { continuation in
            let task = Task {
                do {
                    let payload = try JSONSerialization.data(withJSONObject: body)
                    let req = try buildRequest(
                        baseURL: ghostEndpoint.baseURL,
                        token: ghostEndpoint.token,
                        method: "POST",
                        path: "/api/messages",
                        accept: "text/event-stream",
                        body: payload
                    )
                    try await streamSSE(request: req) { frame in
                        let data = Data(frame.data.utf8)
                        let event = try GhostTurnEvent.decode(from: data)
                        continuation.yield(event)
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in
                task.cancel()
            }
        }
    }

    /// Subscribes to passive coalesced invalidations from `GET /api/events`.
    public func subscribeEvents() -> AsyncThrowingStream<GhostInvalidationEvent, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                do {
                    let req = try buildRequest(
                        baseURL: ghostEndpoint.baseURL,
                        token: ghostEndpoint.token,
                        method: "GET",
                        path: "/api/events",
                        accept: "text/event-stream",
                        body: nil
                    )
                    try await streamSSE(request: req) { frame in
                        let event = GhostInvalidationEvent.decode(from: Data(frame.data.utf8))
                        continuation.yield(event)
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in
                task.cancel()
            }
        }
    }

    // MARK: - for-youd Routes (direct to for-youd :7719 when local token present, else ghostd proxy)

    public func fetchForYou(refresh: Bool = false) async throws -> ForYouSnapshot {
        let query = refresh ? [URLQueryItem(name: "refresh", value: "1")] : []
        let data = try await requestForYou(method: "GET", path: "/api/for-you", queryItems: query)
        return try decode(ForYouSnapshot.self, from: data)
    }

    public func markForYouDone(id: String, undo: Bool = false) async throws {
        let payload = try JSONSerialization.data(withJSONObject: ["id": id, "undo": undo])
        _ = try await requestForYou(method: "POST", path: "/api/for-you/done", body: payload)
    }

    public func snoozeForYou(id: String, hours: Double = 24, undo: Bool = false) async throws {
        let payload = try JSONSerialization.data(withJSONObject: ["id": id, "hours": hours, "undo": undo])
        _ = try await requestForYou(method: "POST", path: "/api/for-you/snooze", body: payload)
    }

    public func dismissForYou(id: String, undo: Bool = false) async throws {
        let payload = try JSONSerialization.data(withJSONObject: ["id": id, "undo": undo])
        _ = try await requestForYou(method: "POST", path: "/api/for-you/dismiss", body: payload)
    }

    /// Executes a reversible action (`archive`, `spam`, `trash`, `block`) on a For you item.
    public func actOnForYou(id: String, action: String) async throws -> ForYouActionEntry? {
        let payload = try JSONSerialization.data(withJSONObject: ["id": id, "action": action])
        let data = try await requestForYou(method: "POST", path: "/api/for-you/act", body: payload)
        struct Envelope: Decodable { let entry: ForYouActionEntry? }
        return (try? decoder.decode(Envelope.self, from: data))?.entry
    }

    public func undoForYouAction(actionID: String) async throws {
        let payload = try JSONSerialization.data(withJSONObject: ["id": actionID])
        _ = try await requestForYou(method: "POST", path: "/api/for-you/undo", body: payload)
    }

    /// Reads local `state.json` directly from disk (fast offline/menu-bar snapshot).
    public func readCachedStateFile() -> GhostDaemonState? {
        guard let data = try? Data(contentsOf: ghostEndpoint.stateFileURL) else {
            return nil
        }
        return try? decoder.decode(GhostDaemonState.self, from: data)
    }

    // MARK: - Internal Transport

    private func requestGhost(
        method: String,
        path: String,
        queryItems: [URLQueryItem] = [],
        body: Data? = nil
    ) async throws -> Data {
        let req = try buildRequest(
            baseURL: ghostEndpoint.baseURL,
            token: ghostEndpoint.token,
            method: method,
            path: path,
            queryItems: queryItems,
            accept: "application/json",
            body: body
        )
        return try await execute(request: req)
    }

    private func requestForYou(
        method: String,
        path: String,
        queryItems: [URLQueryItem] = [],
        body: Data? = nil
    ) async throws -> Data {
        // Direct to local for-youd when local and token is available; else proxy via ghostd.
        let useDirect = ghostEndpoint.remoteMachine == nil && forYouEndpoint?.token != nil
        let targetBase = useDirect ? (forYouEndpoint?.baseURL ?? ghostEndpoint.baseURL) : ghostEndpoint.baseURL
        let targetToken = useDirect ? forYouEndpoint?.token : ghostEndpoint.token
        let req = try buildRequest(
            baseURL: targetBase,
            token: targetToken,
            method: method,
            path: path,
            queryItems: queryItems,
            accept: "application/json",
            body: body
        )
        return try await execute(request: req)
    }

    private func buildRequest(
        baseURL: URL,
        token: String?,
        method: String,
        path: String,
        queryItems: [URLQueryItem] = [],
        accept: String,
        body: Data?
    ) throws -> URLRequest {
        guard var comps = URLComponents(url: baseURL, resolvingAgainstBaseURL: false) else {
            throw GhostClientError.invalidURL(baseURL.absoluteString)
        }
        comps.path = path
        if !queryItems.isEmpty {
            comps.queryItems = queryItems
        }
        guard let url = comps.url else {
            throw GhostClientError.invalidURL("\(baseURL.absoluteString)\(path)")
        }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.setValue(accept, forHTTPHeaderField: "Accept")
        if let token, !token.isEmpty {
            request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        if let body {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = body
        }
        return request
    }

    private func execute(request: URLRequest) async throws -> Data {
        let data: Data
        let response: URLResponse
        do {
            (data, response) = try await session.data(for: request)
        } catch {
            throw GhostClientError.transport(error.localizedDescription)
        }
        guard let http = response as? HTTPURLResponse else {
            throw GhostClientError.protocolError("Non-HTTP response from daemon.")
        }
        try checkStatus(http.statusCode, body: data)
        return data
    }

    private func streamSSE(
        request: URLRequest,
        onFrame: (SSEFrame) throws -> Void
    ) async throws {
        let bytes: URLSession.AsyncBytes
        let response: URLResponse
        do {
            (bytes, response) = try await session.bytes(for: request)
        } catch {
            throw GhostClientError.transport(error.localizedDescription)
        }
        guard let http = response as? HTTPURLResponse else {
            throw GhostClientError.protocolError("Non-HTTP response from daemon.")
        }
        if !(200..<300).contains(http.statusCode) {
            var errBytes = Data()
            for try await b in bytes {
                errBytes.append(b)
                if errBytes.count >= 65_536 { break }
            }
            try checkStatus(http.statusCode, body: errBytes)
        }

        var parser = SSEParser()
        var lineChunk = Data()
        lineChunk.reserveCapacity(512)
        for try await byte in bytes {
            if Task.isCancelled { break }
            lineChunk.append(byte)
            if byte == UInt8(ascii: "\n") || lineChunk.count >= 4096 {
                let frames = parser.feed(lineChunk)
                lineChunk.removeAll(keepingCapacity: true)
                for frame in frames {
                    try onFrame(frame)
                }
            }
        }
        if !lineChunk.isEmpty {
            for frame in parser.feed(lineChunk) {
                try onFrame(frame)
            }
        }
        for frame in parser.finish() {
            try onFrame(frame)
        }
    }

    private func checkStatus(_ statusCode: Int, body: Data) throws {
        guard !(200..<300).contains(statusCode) else { return }
        let message = extractErrorMessage(from: body) ?? "Daemon returned HTTP \(statusCode)"
        if statusCode == 401 {
            throw GhostClientError.unauthorized(message)
        }
        throw GhostClientError.httpStatus(statusCode, message)
    }

    private func extractErrorMessage(from data: Data) -> String? {
        guard let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let err = obj["error"] as? [String: Any],
              let msg = err["message"] as? String,
              !msg.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        else {
            return nil
        }
        return msg
    }

    private func decode<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
        do {
            return try decoder.decode(type, from: data)
        } catch {
            throw GhostClientError.protocolError("Failed to decode \(T.self): \(error.localizedDescription)")
        }
    }
}
