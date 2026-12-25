import CryptoKit
import Foundation
import GhostCore
import XCTest

private final class MockRangeURLProtocol: URLProtocol {
    private static let lock = NSLock()
    private static var routes: [URL: Data] = [:]
    private static var receivedRanges: [String] = []
    private static var requestCount: Int = 0

    static func reset() {
        lock.lock()
        routes = [:]
        receivedRanges = []
        requestCount = 0
        lock.unlock()
    }

    static func register(url: URL, data: Data) {
        lock.lock()
        routes[url] = data
        lock.unlock()
    }

    static func snapshot() -> (count: Int, ranges: [String]) {
        lock.lock()
        defer { lock.unlock() }
        return (requestCount, receivedRanges)
    }

    override class func canInit(with request: URLRequest) -> Bool {
        true
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest {
        request
    }

    override func startLoading() {
        guard let url = request.url else {
            client?.urlProtocol(self, didFailWithError: URLError(.badURL))
            return
        }

        Self.lock.lock()
        Self.requestCount += 1
        let rangeHeader = request.value(forHTTPHeaderField: "Range")
        if let rangeHeader {
            Self.receivedRanges.append(rangeHeader)
        }
        let payload = Self.routes[url]
        Self.lock.unlock()

        guard let payload else {
            let resp = HTTPURLResponse(url: url, statusCode: 404, httpVersion: "HTTP/1.1", headerFields: nil)!
            client?.urlProtocol(self, didReceive: resp, cacheStoragePolicy: .notAllowed)
            client?.urlProtocolDidFinishLoading(self)
            return
        }

        if let rangeHeader, rangeHeader.hasPrefix("bytes="),
           let dash = rangeHeader.firstIndex(of: "-") {
            let startStr = String(rangeHeader[rangeHeader.index(rangeHeader.startIndex, offsetBy: 6)..<dash])
            let offset = Int(startStr) ?? 0
            if offset >= payload.count {
                let resp = HTTPURLResponse(url: url, statusCode: 416, httpVersion: "HTTP/1.1", headerFields: nil)!
                client?.urlProtocol(self, didReceive: resp, cacheStoragePolicy: .notAllowed)
                client?.urlProtocolDidFinishLoading(self)
                return
            }
            let slice = payload.subdata(in: offset..<payload.count)
            let headers = [
                "Content-Range": "bytes \(offset)-\(payload.count - 1)/\(payload.count)",
                "Content-Length": "\(slice.count)",
            ]
            let resp = HTTPURLResponse(url: url, statusCode: 206, httpVersion: "HTTP/1.1", headerFields: headers)!
            client?.urlProtocol(self, didReceive: resp, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: slice)
            client?.urlProtocolDidFinishLoading(self)
            return
        }

        let headers = ["Content-Length": "\(payload.count)"]
        let resp = HTTPURLResponse(url: url, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: headers)!
        client?.urlProtocol(self, didReceive: resp, cacheStoragePolicy: .notAllowed)
        // Deliver in two chunks to exercise streaming writes.
        let mid = payload.count / 2
        if mid > 0 {
            client?.urlProtocol(self, didLoad: payload.subdata(in: 0..<mid))
        }
        client?.urlProtocol(self, didLoad: payload.subdata(in: mid..<payload.count))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}

final class ModelsLockTests: XCTestCase {
    private var tempDir: URL!

    private var macRootURL: URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // GhostMacTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // packages/mac
    }

    override func setUpWithError() throws {
        MockRangeURLProtocol.reset()
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-models-lock-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        MockRangeURLProtocol.reset()
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    func testCheckedInModelsLockParsesCleanly() throws {
        let lockURL = macRootURL.appendingPathComponent("Resources/models.lock")
        XCTAssertTrue(FileManager.default.fileExists(atPath: lockURL.path))
        let entries = try ModelsLockParser.parse(fileURL: lockURL)
        XCTAssertEqual(entries.count, 1)
        let entry = try XCTUnwrap(entries.first)
        XCTAssertEqual(entry.id, "ghost-agent-e2b")
        XCTAssertEqual(entry.dest, "ghost-agent-e2b.litertlm")
        XCTAssertTrue(entry.url.contains("47eef18c3e47d5a949bd285c4db847263ab647ff"))
        XCTAssertEqual(entry.sha256, "e626b6ecb6c51827291435fd92a45a3a7abee4348d2ca224e80d141bf8f6f716")
        XCTAssertEqual(entry.bytes, 3_336_781_824)
        XCTAssertEqual(entry.license, "Apache-2.0")
        XCTAssertFalse(entry.gated)
    }

    func testModelsLockParserValidatesCommitPinAndRejectsFloatingRefs() throws {
        let sha = String(repeating: "a", count: 64)
        let commit = "0123456789abcdef0123456789abcdef01234567"
        let validText = """
        # Pinned model
        [model]
        id = "ghost-agent-e2b"
        name = "Ghost Agent E2B (ANE)"
        dest = "ghost-agent-e2b.litertlm"
        url = "https://huggingface.co/ferdous/ghost-agent-e2b-litertlm/resolve/\(commit)/ghost-agent-e2b.litertlm"
        sha256 = "\(sha)"
        bytes = 3_200_000_000
        license = "Apache-2.0"
        gated = false
        """

        let entries = try ModelsLockParser.parse(text: validText)
        XCTAssertEqual(entries.count, 1)
        XCTAssertEqual(entries[0].id, "ghost-agent-e2b")
        XCTAssertEqual(entries[0].bytes, 3_200_000_000)
        XCTAssertFalse(entries[0].gated)

        // Reject floating /resolve/main/ URL.
        let floating = validText.replacingOccurrences(of: commit, with: "main")
        XCTAssertThrowsError(try ModelsLockParser.parse(text: floating)) { error in
            guard case ModelsLockError.floatingRefForbidden = error else {
                return XCTFail("Expected floatingRefForbidden, got \(error)")
            }
        }

        // Reject non-HTTPS URL.
        let insecure = validText.replacingOccurrences(of: "https://", with: "http://")
        XCTAssertThrowsError(try ModelsLockParser.parse(text: insecure)) { error in
            guard case ModelsLockError.insecureURL = error else {
                return XCTFail("Expected insecureURL, got \(error)")
            }
        }

        // Reject URL lacking a 40-hex commit SHA.
        let unpinned = validText.replacingOccurrences(of: commit, with: "v1.0.0")
        XCTAssertThrowsError(try ModelsLockParser.parse(text: unpinned)) { error in
            guard case ModelsLockError.unpinnedURL = error else {
                return XCTFail("Expected unpinnedURL, got \(error)")
            }
        }

        // Reject malformed SHA-256.
        let badSHA = validText.replacingOccurrences(of: sha, with: "deadbeef")
        XCTAssertThrowsError(try ModelsLockParser.parse(text: badSHA)) { error in
            guard case ModelsLockError.invalidSHA256 = error else {
                return XCTFail("Expected invalidSHA256, got \(error)")
            }
        }

        // Reject path traversal in dest.
        let badDest = validText.replacingOccurrences(of: "ghost-agent-e2b.litertlm\"", with: "../escape.litertlm\"")
        XCTAssertThrowsError(try ModelsLockParser.parse(text: badDest)) { error in
            guard case ModelsLockError.unsafeDestination = error else {
                return XCTFail("Expected unsafeDestination, got \(error)")
            }
        }
    }

    func testResumableDownloadSHA256VerificationAndRemove() async throws {
        let payload = Data(String(repeating: "Ghost ANE model weights block 0123456789.\n", count: 250).utf8)
        let digest = SHA256.hash(data: payload).map { String(format: "%02x", $0) }.joined()
        let commit = "abcdef0123456789abcdef0123456789abcdef01"
        let urlString = "https://huggingface.co/ferdous/test-model/resolve/\(commit)/test.litertlm"
        let remoteURL = try XCTUnwrap(URL(string: urlString))
        MockRangeURLProtocol.register(url: remoteURL, data: payload)

        let entry = ModelsLockEntry(
            id: "test-model",
            name: "Test Model",
            dest: "test.litertlm",
            url: urlString,
            sha256: digest,
            bytes: Int64(payload.count),
            license: "Apache-2.0",
            gated: false
        )

        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MockRangeURLProtocol.self]

        let modelsDir = tempDir.appendingPathComponent("models", isDirectory: true)
        let manager = ModelDownloadManager(modelsDirectory: modelsDir, safetyMarginBytes: 0)

        // Pre-seed a .part file with the first 300 bytes to test HTTP Range resumption.
        try FileManager.default.createDirectory(at: modelsDir, withIntermediateDirectories: true)
        let partURL = manager.partialURL(for: entry)
        try payload.subdata(in: 0..<300).write(to: partURL)

        let before = manager.status(for: entry)
        XCTAssertFalse(before.installed)
        XCTAssertEqual(before.partialBytes, 300)

        let downloadedURL = try await manager.download(entry, sessionConfiguration: config)
        XCTAssertEqual(downloadedURL, manager.destinationURL(for: entry))
        XCTAssertEqual(try Data(contentsOf: downloadedURL), payload)
        XCTAssertFalse(FileManager.default.fileExists(atPath: partURL.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: LiteRTCacheDirectory.cacheURL(forModel: downloadedURL).path))

        let stats = MockRangeURLProtocol.snapshot()
        XCTAssertEqual(stats.count, 1)
        XCTAssertEqual(stats.ranges, ["bytes=300-"])

        // Idempotent re-download performs zero network requests when SHA-256 already matches.
        _ = try await manager.download(entry, sessionConfiguration: config)
        XCTAssertEqual(MockRangeURLProtocol.snapshot().count, 1)

        // Status reflects installed state; removeModel cleans up completely.
        let installedStatus = manager.status(for: entry)
        XCTAssertTrue(installedStatus.installed)
        XCTAssertEqual(installedStatus.installedBytes, Int64(payload.count))

        try manager.removeModel(entry)
        XCTAssertFalse(manager.status(for: entry).installed)
    }

    func testDownloadDeletesCorruptPartOnChecksumMismatchAndChecksDiskSpace() async throws {
        let payload = Data("corrupted payload bytes".utf8)
        let wrongSHA = String(repeating: "f", count: 64)
        let commit = "1111111111111111111111111111111111111111"
        let urlString = "https://huggingface.co/ferdous/test-model/resolve/\(commit)/bad.litertlm"
        let remoteURL = try XCTUnwrap(URL(string: urlString))
        MockRangeURLProtocol.register(url: remoteURL, data: payload)

        let badEntry = ModelsLockEntry(
            id: "bad-model",
            name: "Bad Model",
            dest: "bad.litertlm",
            url: urlString,
            sha256: wrongSHA,
            bytes: Int64(payload.count),
            license: "Apache-2.0",
            gated: false
        )

        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MockRangeURLProtocol.self]
        let manager = ModelDownloadManager(
            modelsDirectory: tempDir.appendingPathComponent("models-bad", isDirectory: true),
            safetyMarginBytes: 0
        )

        do {
            _ = try await manager.download(badEntry, sessionConfiguration: config)
            XCTFail("Expected checksumMismatch error")
        } catch let err as ModelDownloadError {
            guard case .checksumMismatch(let expected, _) = err else {
                return XCTFail("Expected checksumMismatch, got \(err)")
            }
            XCTAssertEqual(expected, wrongSHA)
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: manager.destinationURL(for: badEntry).path))
        XCTAssertFalse(FileManager.default.fileExists(atPath: manager.partialURL(for: badEntry).path))

        // Disk-space guard rejects impossibly huge download requirement.
        XCTAssertThrowsError(
            try ModelDownloadManager.checkFreeDiskSpace(at: tempDir, requiredBytes: Int64.max / 2, safetyMarginBytes: 0)
        ) { error in
            guard case ModelDownloadError.insufficientDiskSpace = error else {
                return XCTFail("Expected insufficientDiskSpace, got \(error)")
            }
        }
    }
}
