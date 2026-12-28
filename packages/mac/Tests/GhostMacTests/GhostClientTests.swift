import Foundation
import GhostCore
import XCTest

private final class MockURLProtocol: URLProtocol {
    static let lock = NSLock()
    static var handler: ((URLRequest, Data?) throws -> (Int, [String: String], Data))?

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let currentHandler: ((URLRequest, Data?) throws -> (Int, [String: String], Data))? = {
            Self.lock.lock()
            defer { Self.lock.unlock() }
            return Self.handler
        }()

        guard let currentHandler else {
            client?.urlProtocol(self, didFailWithError: NSError(domain: "MockURLProtocol", code: -1))
            return
        }

        let body = readBody(from: request)
        do {
            let (status, headers, data) = try currentHandler(request, body)
            guard let url = request.url,
                  let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1", headerFields: headers)
            else {
                client?.urlProtocol(self, didFailWithError: NSError(domain: "MockURLProtocol", code: -2))
                return
            }
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}

    private func readBody(from request: URLRequest) -> Data? {
        if let direct = request.httpBody {
            return direct
        }
        guard let stream = request.httpBodyStream else { return nil }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable {
            let read = stream.read(&buffer, maxLength: buffer.count)
            if read <= 0 { break }
            data.append(buffer, count: read)
        }
        return data
    }
}

final class GhostClientTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-client-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        MockURLProtocol.lock.lock()
        MockURLProtocol.handler = nil
        MockURLProtocol.lock.unlock()
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    // MARK: - SSE Parser & Event Decoding

    func testSSEParserFragmentedChunksAndTurnEvents() throws {
        var parser = SSEParser()
        let raw = [
            ": keepalive\r\n\r\n",
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            "id: 7\ndata: {\"type\":\"start\",\"lane\":\"main\",\"runningCount\":1}\n\n",
            "data: {\"type\":\"text_delta\",\"contentIndex\":0,\"delta\":\"Hello \"}\n\n",
            "data: {\"type\":\"tool_execution_start\",\"id\":\"t1\",\"toolName\":\"bash\",\"arguments\":{\"command\":\"icloud mail list --quiet\"}}\n\n",
            "data: {\"type\":\"sources\",\"cited\":[{\"app\":\"icloud\",\"id\":\"mail:1\",\"read\":true,\"title\":\"Invoice\"}],\"also\":[]}\n\n",
            "data: {\"type\":\"done\"}\n\n",
        ].joined()

        // Feed 7 bytes at a time to exercise chunk boundaries.
        let bytes = Array(raw.utf8)
        var frames: [SSEFrame] = []
        var i = 0
        while i < bytes.count {
            let end = min(i + 7, bytes.count)
            frames.append(contentsOf: parser.feed(Data(bytes[i..<end])))
            i = end
        }
        frames.append(contentsOf: parser.finish())

        XCTAssertEqual(frames.count, 6)
        XCTAssertEqual(frames[0].event, "ping")
        XCTAssertEqual(GhostInvalidationEvent.decode(from: Data(frames[0].data.utf8)), .ping)

        XCTAssertEqual(frames[1].id, "7")
        XCTAssertEqual(
            try GhostTurnEvent.decode(from: Data(frames[1].data.utf8)),
            .start(lane: "main", runningCount: 1, deduplicated: false)
        )
        XCTAssertEqual(
            try GhostTurnEvent.decode(from: Data(frames[2].data.utf8)),
            .textDelta(contentIndex: 0, delta: "Hello ")
        )
        XCTAssertEqual(
            try GhostTurnEvent.decode(from: Data(frames[3].data.utf8)),
            .toolStart(id: "t1", toolName: "bash", command: "icloud mail list --quiet")
        )
        if case .sources(let cited, _) = try GhostTurnEvent.decode(from: Data(frames[4].data.utf8)) {
            XCTAssertEqual(cited.count, 1)
            XCTAssertEqual(cited[0].app, "icloud")
            XCTAssertEqual(cited[0].title, "Invoice")
        } else {
            XCTFail("Expected sources event")
        }
        XCTAssertEqual(try GhostTurnEvent.decode(from: Data(frames[5].data.utf8)), .done(deduplicated: false))
    }

    // MARK: - Config & Token Discovery

    func testConfigAndTokenDiscoverySecurity() throws {
        let ghostToken = String(repeating: "a", count: 64)
        let forYouToken = String(repeating: "b", count: 64)

        let stateDir = tempDir.appendingPathComponent(".local/state", isDirectory: true)
        let configDir = tempDir.appendingPathComponent(".config", isDirectory: true)
        try FileManager.default.createDirectory(at: stateDir.appendingPathComponent("ghost"), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: stateDir.appendingPathComponent("for-you"), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: configDir.appendingPathComponent("ghost"), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: configDir.appendingPathComponent("for-you"), withIntermediateDirectories: true)

        let ghostTokenFile = stateDir.appendingPathComponent("ghost/api-token")
        try Data("\(ghostToken)\n".utf8).write(to: ghostTokenFile)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: ghostTokenFile.path)

        let forYouTokenFile = stateDir.appendingPathComponent("for-you/api-token")
        try Data("\(forYouToken)\n".utf8).write(to: forYouTokenFile)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: forYouTokenFile.path)

        try Data("{\"port\": 7811}".utf8).write(to: configDir.appendingPathComponent("ghost/config.json"))
        try Data("{\"port\": 7819}".utf8).write(to: configDir.appendingPathComponent("for-you/config.json"))

        let ghost = try GhostConfigResolver.resolveGhost(environment: [:], homeDirectory: tempDir)
        XCTAssertEqual(ghost.baseURL.absoluteString, "http://127.0.0.1:7811")
        XCTAssertEqual(ghost.token, ghostToken)
        XCTAssertEqual(ghost.stateFileURL.path, stateDir.appendingPathComponent("ghost/state.json").path)
        XCTAssertNil(ghost.remoteMachine)

        let forYou = try GhostConfigResolver.resolveForYou(environment: [:], homeDirectory: tempDir)
        XCTAssertEqual(forYou.baseURL.absoluteString, "http://127.0.0.1:7819")
        XCTAssertEqual(forYou.token, forYouToken)

        // XDG_RUNTIME_DIR overrides state.json and populates unix socket path.
        let runtimeDir = "/tmp/run-test"
        let withRuntime = try GhostConfigResolver.resolveGhost(
            environment: ["XDG_RUNTIME_DIR": runtimeDir, "GHOSTD_PORT": "7717"],
            homeDirectory: tempDir
        )
        XCTAssertEqual(withRuntime.baseURL.absoluteString, "http://127.0.0.1:7717")
        XCTAssertEqual(withRuntime.stateFileURL.path, "\(runtimeDir)/ghost/state.json")
        XCTAssertEqual(withRuntime.unixSocketPath, "\(runtimeDir)/ghost/ghostd.sock")

        // Remote Tailscale host skips local token file completely.
        let remote = try GhostConfigResolver.resolveGhost(
            environment: ["GHOST_AT": "studio.tailnet.ts.net"],
            homeDirectory: tempDir
        )
        XCTAssertEqual(remote.baseURL.absoluteString, "https://studio.tailnet.ts.net")
        XCTAssertEqual(remote.remoteMachine, "studio")
        XCTAssertNil(remote.token)

        // Mode 0644 token file is rejected.
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: ghostTokenFile.path)
        XCTAssertThrowsError(try GhostConfigResolver.resolveGhost(environment: [:], homeDirectory: tempDir)) { error in
            guard case GhostConfigError.insecureTokenPermissions = error else {
                return XCTFail("Expected insecureTokenPermissions, got \(error)")
            }
        }
    }

    // MARK: - HTTP & SSE Round-Trips via MockURLProtocol

    func testGhostAndForYouClientRoundTrips() async throws {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MockURLProtocol.self]
        let session = URLSession(configuration: config)

        let ghostToken = String(repeating: "c", count: 64)
        let forYouToken = String(repeating: "d", count: 64)
        let ghostEP = GhostEndpoint(
            baseURL: URL(string: "http://127.0.0.1:7717")!,
            unixSocketPath: nil,
            tokenPath: nil,
            token: ghostToken,
            stateFileURL: tempDir.appendingPathComponent("state.json"),
            remoteMachine: nil
        )
        let forYouEP = ForYouEndpoint(
            baseURL: URL(string: "http://127.0.0.1:7719")!,
            tokenPath: tempDir.appendingPathComponent("fy-token"),
            token: forYouToken
        )

        let seenLock = NSLock()
        var seenRequests: [(String, String, String?)] = []
        MockURLProtocol.lock.lock()
        MockURLProtocol.handler = { req, body in
            let method = req.httpMethod ?? "GET"
            let path = req.url?.path ?? ""
            let auth = req.value(forHTTPHeaderField: "Authorization")
            seenLock.lock()
            seenRequests.append((method, path, auth))
            seenLock.unlock()

            switch (method, path) {
            case ("GET", "/api/ghost"):
                let json = #"{"owner":"alice","machine":"mac","model":{"where":"local","runtime":"litert-lm","name":"gemma-4-e2b","chosen":null},"modelOrder":["local","agy"],"runtimes":[{"id":"local","available":true,"active":true,"exhausted":false,"signedOut":false}],"accounts":[{"target":"claude@summonghost","id":"summonghost","provider":"claude","label":"SummonGhost","auth":"sub","plan":"Team 5x","primary":false,"omarchyManaged":false,"available":true,"active":false,"exhausted":false,"signedOut":false,"remainingPercent":82}],"decisionModel":{"where":"local","name":"ghost-decision-0.8b"}}"#
                return (200, ["Content-Type": "application/json"], Data(json.utf8))
            case ("PUT", "/api/ghost/model"):
                let json = #"{"model":{"where":"cloud","name":"claude-sonnet-4-6","chosen":"api:anthropic","provider":"anthropic","account":"Work","auth":"api"},"accounts":[{"target":"api:anthropic","id":"anthropic","provider":"anthropic","label":"Work","auth":"api","defaultModel":"claude-sonnet-4-6","available":true,"active":true,"exhausted":false,"signedOut":false}]}"#
                return (200, ["Content-Type": "application/json"], Data(json.utf8))
            case ("GET", "/api/ghost/models"):
                let json = #"{"models":[{"id":"api:anthropic/claude-sonnet-4-6","name":"Claude Sonnet 4.6","where":"cloud","runtime":"api:anthropic","auth":"api"}]}"#
                return (200, ["Content-Type": "application/json"], Data(json.utf8))
            case ("GET", "/api/accounts"):
                let json = #"{"accounts":[{"target":"claude@summonghost","id":"summonghost","provider":"claude","label":"SummonGhost","auth":"sub","plan":"Team 5x","primary":false,"omarchyManaged":false,"available":true,"active":false,"exhausted":false,"signedOut":false,"remainingPercent":82}]}"#
                return (200, ["Content-Type": "application/json"], Data(json.utf8))
            case ("POST", "/api/accounts/api"):
                XCTAssertNotNil(body)
                let json = #"{"account":{"target":"api:anthropic","id":"anthropic","provider":"anthropic","label":"Work","auth":"api","defaultModel":"claude-sonnet-4-6"}}"#
                return (201, ["Content-Type": "application/json"], Data(json.utf8))
            case ("DELETE", "/api/accounts/api/anthropic"):
                return (200, ["Content-Type": "application/json"], Data(#"{"removed":"anthropic"}"#.utf8))
            case ("DELETE", "/api/accounts/sub/claude@summonghost"):
                return (200, ["Content-Type": "application/json"], Data(#"{"removed":"claude@summonghost"}"#.utf8))
            case ("GET", "/api/conversation"):
                let json = #"{"messageCount":2,"unread":false,"failed":false,"running":false,"runningCount":0,"activeLanes":[],"openLanes":[],"unreadLanes":[]}"#
                return (200, ["Content-Type": "application/json"], Data(json.utf8))
            case ("GET", "/api/conversation/transcript"):
                let json = #"{"messages":[{"entryId":"e1","role":"user","content":[{"type":"text","text":"status?"}]}],"total":1,"offset":0,"truncated":false}"#
                return (200, ["Content-Type": "application/json"], Data(json.utf8))
            case ("POST", "/api/messages"):
                let sse = "data: {\"type\":\"start\",\"lane\":\"main\",\"runningCount\":1}\n\ndata: {\"type\":\"text_delta\",\"contentIndex\":0,\"delta\":\"All clear.\"}\n\ndata: {\"type\":\"done\"}\n\n"
                return (200, ["Content-Type": "text/event-stream"], Data(sse.utf8))
            case ("GET", "/api/events"):
                let sse = "event: ping\ndata: {\"type\":\"ping\"}\n\nid: 9\ndata: {\"type\":\"changed\",\"rev\":9}\n\n"
                return (200, ["Content-Type": "text/event-stream"], Data(sse.utf8))
            case ("POST", "/api/conversation/answer"), ("POST", "/api/conversation/stop"), ("DELETE", "/api/conversation"):
                return (200, ["Content-Type": "application/json"], Data(#"{"ok":true}"#.utf8))
            case ("GET", "/api/for-you"):
                let json = #"{"filtered":0,"total":1,"items":[{"id":"mail:1","kind":"mail","source":"apple-mail","title":"Flight check-in","from":"Airline","snippet":"Check in now","at":1760000000000,"action":"handle","priority":1.0,"confidence":0.95,"safetyRisk":0.0,"actions":["archive","trash"]}],"recentActions":[],"unavailable":false}"#
                return (200, ["Content-Type": "application/json"], Data(json.utf8))
            case ("POST", "/api/for-you/done"), ("POST", "/api/for-you/snooze"), ("POST", "/api/for-you/dismiss"), ("POST", "/api/for-you/undo"):
                XCTAssertNotNil(body)
                return (200, ["Content-Type": "application/json"], Data(#"{"ok":true}"#.utf8))
            case ("POST", "/api/for-you/act"):
                let json = #"{"ok":true,"entry":{"id":"act-1","itemId":"mail:1","source":"apple-mail","action":"archive","title":"Flight check-in","undone":false,"canUndo":true}}"#
                return (200, ["Content-Type": "application/json"], Data(json.utf8))
            default:
                return (404, ["Content-Type": "application/json"], Data(#"{"error":{"code":"not_found","message":"missing"}}"#.utf8))
            }
        }
        MockURLProtocol.lock.unlock()

        let client = GhostClient(ghostEndpoint: ghostEP, forYouEndpoint: forYouEP, session: session)

        let summary = try await client.fetchGhost()
        XCTAssertEqual(summary.owner, "alice")
        XCTAssertEqual(summary.model.info?.isANE, true)
        XCTAssertEqual(summary.model.info?.badgeLabel, "ANE · gemma-4-e2b")
        XCTAssertEqual(summary.accounts.count, 1)
        XCTAssertEqual(summary.accounts[0].displayTitle, "Claude · SummonGhost")
        XCTAssertEqual(summary.accounts[0].statusDetail, "Team 5x · 82% left")
        XCTAssertEqual(summary.accounts[0].canRemoveInApp, true)

        let savedApi = try await client.saveApiAccount(provider: "anthropic", apiKey: "sk-ant-test", label: "Work", defaultModel: "claude-sonnet-4-6")
        XCTAssertEqual(savedApi.target, "api:anthropic")
        let updatedModel = try await client.setModel("api:anthropic")
        XCTAssertEqual(updatedModel.model.info?.badgeLabel, "claude-sonnet-4-6 · Work · API")
        let listedModels = try await client.fetchModels()
        XCTAssertEqual(listedModels.first?.id, "api:anthropic/claude-sonnet-4-6")
        let listedAccounts = try await client.fetchAccounts()
        XCTAssertEqual(listedAccounts.first?.target, "claude@summonghost")
        try await client.removeApiAccount(id: "anthropic")
        try await client.removeSubAccount(target: "claude@summonghost")

        let conv = try await client.fetchConversation()
        XCTAssertEqual(conv.messageCount, 2)

        let transcript = try await client.fetchTranscript(limit: 20)
        XCTAssertEqual(transcript.messages.count, 1)
        XCTAssertEqual(transcript.messages[0].plainText, "status?")

        var events: [GhostTurnEvent] = []
        for try await ev in client.sendMessage(prompt: "status?") {
            events.append(ev)
        }
        XCTAssertEqual(events, [
            .start(lane: "main", runningCount: 1, deduplicated: false),
            .textDelta(contentIndex: 0, delta: "All clear."),
            .done(deduplicated: false),
        ])

        var invalidations: [GhostInvalidationEvent] = []
        for try await inv in client.subscribeEvents() {
            invalidations.append(inv)
        }
        XCTAssertEqual(invalidations, [.ping, .changed(rev: 9)])

        try await client.answerQuestion(selected: ["1"])
        try await client.stopTurn(lane: "main")
        try await client.deleteConversation()

        let fy = try await client.fetchForYou()
        XCTAssertEqual(fy.items.count, 1)
        XCTAssertEqual(fy.items[0].id, "mail:1")

        try await client.markForYouDone(id: "mail:1")
        try await client.snoozeForYou(id: "mail:1", hours: 4)
        try await client.dismissForYou(id: "mail:1")
        let actionEntry = try await client.actOnForYou(id: "mail:1", action: "archive")
        XCTAssertEqual(actionEntry?.id, "act-1")
        try await client.undoForYouAction(actionID: "act-1")

        // Verify ghostd routes received ghostToken and for-youd routes received forYouToken.
        seenLock.lock()
        let snapshot = seenRequests
        seenLock.unlock()
        XCTAssertTrue(snapshot.contains(where: { $0.0 == "GET" && $0.1 == "/api/ghost" && $0.2 == "Bearer \(ghostToken)" }))
        XCTAssertTrue(snapshot.contains(where: { $0.0 == "GET" && $0.1 == "/api/for-you" && $0.2 == "Bearer \(forYouToken)" }))
    }
}
