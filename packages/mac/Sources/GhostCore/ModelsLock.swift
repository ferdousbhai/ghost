import CryptoKit
import Foundation

// MARK: - Models Lock Schema & Validation

public enum ModelsLockError: Error, LocalizedError, Equatable, Sendable {
    case invalidSyntax(line: Int, reason: String)
    case missingField(section: Int, field: String)
    case invalidID(String)
    case unsafeDestination(String)
    case insecureURL(String)
    case floatingRefForbidden(String)
    case unpinnedURL(String)
    case invalidSHA256(String)
    case invalidBytes(String)
    case duplicateID(String)

    public var errorDescription: String? {
        switch self {
        case .invalidSyntax(let line, let reason):
            return "models.lock line \(line): \(reason)"
        case .missingField(let section, let field):
            return "models.lock [model] #\(section) missing required field '\(field)'."
        case .invalidID(let id):
            return "models.lock invalid model id: \(id)"
        case .unsafeDestination(let dest):
            return "models.lock unsafe model destination path: \(dest)"
        case .insecureURL(let url):
            return "models.lock URL must use https://: \(url)"
        case .floatingRefForbidden(let url):
            return "models.lock forbids floating branch refs (/resolve/main/, etc.): \(url)"
        case .unpinnedURL(let url):
            return "models.lock URL must be commit-pinned with a 40-hex commit SHA: \(url)"
        case .invalidSHA256(let hash):
            return "models.lock sha256 must be 64 hexadecimal characters: \(hash)"
        case .invalidBytes(let raw):
            return "models.lock bytes must be a positive integer: \(raw)"
        case .duplicateID(let id):
            return "models.lock duplicate model id: \(id)"
        }
    }
}

public struct ModelsLockEntry: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let name: String
    public let dest: String
    public let url: String
    public let sha256: String
    public let bytes: Int64
    public let license: String
    public let gated: Bool

    public init(
        id: String,
        name: String,
        dest: String,
        url: String,
        sha256: String,
        bytes: Int64,
        license: String,
        gated: Bool
    ) {
        self.id = id
        self.name = name
        self.dest = dest
        self.url = url
        self.sha256 = sha256
        self.bytes = bytes
        self.license = license
        self.gated = gated
    }
}

public enum ModelsLockParser {
    private static let floatingMarkers: [String] = [
        "/resolve/main/",
        "/resolve/master/",
        "/resolve/head/",
        "/blob/main/",
        "/blob/master/",
        "/raw/main/",
        "/raw/master/",
    ]

    public static func parse(fileURL: URL) throws -> [ModelsLockEntry] {
        let text = try String(contentsOf: fileURL, encoding: .utf8)
        return try parse(text: text)
    }

    public static func parse(text: String) throws -> [ModelsLockEntry] {
        var sections: [[String: String]] = []
        var current: [String: String]?

        let lines = text.components(separatedBy: .newlines)
        for (idx, rawLine) in lines.enumerated() {
            let lineNo = idx + 1
            let trimmed = stripComment(rawLine).trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty { continue }

            if trimmed == "[model]" || trimmed == "[[model]]" {
                if let existing = current {
                    sections.append(existing)
                }
                current = [:]
                continue
            }

            if trimmed.hasPrefix("[") && trimmed.hasSuffix("]") {
                throw ModelsLockError.invalidSyntax(line: lineNo, reason: "Unsupported section header \(trimmed); expected [model].")
            }

            guard var active = current else {
                throw ModelsLockError.invalidSyntax(line: lineNo, reason: "Key-value pair outside [model] section.")
            }
            guard let eqIdx = trimmed.firstIndex(of: "=") else {
                throw ModelsLockError.invalidSyntax(line: lineNo, reason: "Expected key = value.")
            }
            let key = String(trimmed[..<eqIdx]).trimmingCharacters(in: .whitespaces).lowercased()
            let rawVal = String(trimmed[trimmed.index(after: eqIdx)...]).trimmingCharacters(in: .whitespaces)
            guard !key.isEmpty else {
                throw ModelsLockError.invalidSyntax(line: lineNo, reason: "Empty key.")
            }
            active[key] = unquote(rawVal)
            current = active
        }
        if let existing = current {
            sections.append(existing)
        }

        var entries: [ModelsLockEntry] = []
        var seenIDs: Set<String> = []

        for (index, dict) in sections.enumerated() {
            let sectionNum = index + 1
            func req(_ field: String) throws -> String {
                guard let val = dict[field]?.trimmingCharacters(in: .whitespacesAndNewlines), !val.isEmpty else {
                    throw ModelsLockError.missingField(section: sectionNum, field: field)
                }
                return val
            }

            let id = try req("id")
            let name = try req("name")
            let dest = try req("dest")
            let url = try req("url")
            let sha256 = try req("sha256").lowercased()
            let bytesRaw = try req("bytes").replacingOccurrences(of: "_", with: "")
            let license = try req("license")
            let gatedRaw = (dict["gated"] ?? "false").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()

            guard let bytes = Int64(bytesRaw), bytes > 0 else {
                throw ModelsLockError.invalidBytes(bytesRaw)
            }
            let gated: Bool
            switch gatedRaw {
            case "true", "1", "yes": gated = true
            case "false", "0", "no": gated = false
            default:
                throw ModelsLockError.invalidSyntax(line: sectionNum, reason: "Invalid boolean for gated: \(gatedRaw)")
            }

            let entry = ModelsLockEntry(
                id: id,
                name: name,
                dest: dest,
                url: url,
                sha256: sha256,
                bytes: bytes,
                license: license,
                gated: gated
            )
            try validate(entry)
            guard seenIDs.insert(entry.id).inserted else {
                throw ModelsLockError.duplicateID(entry.id)
            }
            entries.append(entry)
        }
        return entries
    }

    public static func validate(_ entry: ModelsLockEntry) throws {
        guard !entry.id.isEmpty,
              entry.id.utf8.allSatisfy({ b in
                  (b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9")) ||
                  (b >= UInt8(ascii: "A") && b <= UInt8(ascii: "Z")) ||
                  (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "z")) ||
                  b == UInt8(ascii: "-") || b == UInt8(ascii: "_") || b == UInt8(ascii: ".")
              })
        else {
            throw ModelsLockError.invalidID(entry.id)
        }

        try validateSafeRelativePath(entry.dest)
        try validateCommitPinnedHTTPSURL(entry.url)

        guard isValidHex(entry.sha256, count: 64) else {
            throw ModelsLockError.invalidSHA256(entry.sha256)
        }
        guard entry.bytes > 0 else {
            throw ModelsLockError.invalidBytes(String(entry.bytes))
        }
    }

    public static func validateCommitPinnedHTTPSURL(_ rawURL: String) throws {
        guard let parsed = URL(string: rawURL),
              parsed.scheme?.lowercased() == "https",
              let host = parsed.host, !host.isEmpty
        else {
            throw ModelsLockError.insecureURL(rawURL)
        }

        let lower = rawURL.lowercased()
        for marker in floatingMarkers {
            if lower.contains(marker) {
                throw ModelsLockError.floatingRefForbidden(rawURL)
            }
        }

        let pathSegments = parsed.pathComponents
        let hasCommitSHA = pathSegments.contains { segment in
            isValidHex(segment, count: 40)
        }
        guard hasCommitSHA else {
            throw ModelsLockError.unpinnedURL(rawURL)
        }
    }

    public static func validateSafeRelativePath(_ dest: String) throws {
        let trimmed = dest.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              !trimmed.hasPrefix("/"),
              !trimmed.hasPrefix("~"),
              !trimmed.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) })
        else {
            throw ModelsLockError.unsafeDestination(dest)
        }
        let segments = trimmed.split(separator: "/")
        guard !segments.isEmpty else {
            throw ModelsLockError.unsafeDestination(dest)
        }
        for segment in segments {
            if segment == "." || segment == ".." {
                throw ModelsLockError.unsafeDestination(dest)
            }
        }
    }

    public static func isValidHex(_ value: String, count: Int) -> Bool {
        guard value.utf8.count == count else { return false }
        return value.utf8.allSatisfy { b in
            (b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9")) ||
            (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "f")) ||
            (b >= UInt8(ascii: "A") && b <= UInt8(ascii: "F"))
        }
    }

    private static func stripComment(_ line: String) -> String {
        var inDoubleQuotes = false
        var escaped = false
        var out = ""
        for ch in line {
            if escaped {
                out.append(ch)
                escaped = false
                continue
            }
            if ch == "\\" && inDoubleQuotes {
                out.append(ch)
                escaped = true
                continue
            }
            if ch == "\"" {
                inDoubleQuotes.toggle()
                out.append(ch)
                continue
            }
            if ch == "#" && !inDoubleQuotes {
                break
            }
            out.append(ch)
        }
        return out
    }

    private static func unquote(_ value: String) -> String {
        guard value.count >= 2, value.hasPrefix("\""), value.hasSuffix("\"") else {
            return value
        }
        let inner = String(value.dropFirst().dropLast())
        return inner
            .replacingOccurrences(of: "\\\"", with: "\"")
            .replacingOccurrences(of: "\\\\", with: "\\")
    }
}

// MARK: - Resumable SHA-256 Model Downloader

public enum ModelDownloadError: Error, LocalizedError, Equatable, Sendable {
    case invalidEntry(String)
    case insufficientDiskSpace(required: Int64, available: Int64)
    case httpError(statusCode: Int)
    case networkError(String)
    case ioError(String)
    case checksumMismatch(expected: String, actual: String)

    public var errorDescription: String? {
        switch self {
        case .invalidEntry(let msg):
            return "Invalid model lock entry: \(msg)"
        case .insufficientDiskSpace(let required, let available):
            return "Insufficient disk space: need \(required) bytes, only \(available) bytes available."
        case .httpError(let code):
            return "Model download HTTP error (status \(code))."
        case .networkError(let msg):
            return "Model download failed: \(msg)"
        case .ioError(let msg):
            return "Model filesystem error: \(msg)"
        case .checksumMismatch(let expected, let actual):
            return "Model SHA-256 mismatch (expected \(expected), got \(actual)); deleted corrupt partial file."
        }
    }
}

public struct LocalModelStatus: Codable, Equatable, Sendable, Identifiable {
    public var id: String { entry.id }
    public let entry: ModelsLockEntry
    public let installed: Bool
    public let localPath: String
    public let partialBytes: Int64
    public let installedBytes: Int64
    public let cacheDirectory: String
    public let cacheWarm: Bool

    public init(
        entry: ModelsLockEntry,
        installed: Bool,
        localPath: String,
        partialBytes: Int64,
        installedBytes: Int64,
        cacheDirectory: String,
        cacheWarm: Bool
    ) {
        self.entry = entry
        self.installed = installed
        self.localPath = localPath
        self.partialBytes = partialBytes
        self.installedBytes = installedBytes
        self.cacheDirectory = cacheDirectory
        self.cacheWarm = cacheWarm
    }
}

public struct ModelDownloadManager: Sendable {
    public let modelsDirectory: URL
    public let safetyMarginBytes: Int64

    public init(
        modelsDirectory: URL = defaultModelsDirectory(),
        safetyMarginBytes: Int64 = 256 * 1024 * 1024
    ) {
        self.modelsDirectory = modelsDirectory
        self.safetyMarginBytes = safetyMarginBytes
    }

    public static func defaultModelsDirectory(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> URL {
        homeDirectory
            .appendingPathComponent("Library/Application Support/Ghost/models", isDirectory: true)
    }

    public func destinationURL(for entry: ModelsLockEntry) -> URL {
        modelsDirectory.appendingPathComponent(entry.dest)
    }

    public func partialURL(for entry: ModelsLockEntry) -> URL {
        let final = destinationURL(for: entry)
        return final.appendingPathExtension("part")
    }

    public func status(for entry: ModelsLockEntry, fileManager: FileManager = .default) -> LocalModelStatus {
        let finalURL = destinationURL(for: entry)
        let partURL = partialURL(for: entry)
        let cacheURL = LiteRTCacheDirectory.cacheURL(forModel: finalURL)

        let installedBytes = Self.fileSize(at: finalURL, fileManager: fileManager)
        let partialBytes = Self.fileSize(at: partURL, fileManager: fileManager)
        let installed = installedBytes > 0 && fileManager.fileExists(atPath: finalURL.path)
        let warm = LiteRTCacheDirectory.isCacheWarm(at: cacheURL, fileManager: fileManager)

        return LocalModelStatus(
            entry: entry,
            installed: installed,
            localPath: finalURL.path,
            partialBytes: partialBytes,
            installedBytes: installedBytes,
            cacheDirectory: cacheURL.path,
            cacheWarm: warm
        )
    }

    public func statuses(for entries: [ModelsLockEntry], fileManager: FileManager = .default) -> [LocalModelStatus] {
        entries.map { status(for: $0, fileManager: fileManager) }
    }

    /// Removes the installed model file and any `.part` download artifact cleanly.
    public func removeModel(_ entry: ModelsLockEntry, fileManager: FileManager = .default) throws {
        do {
            try ModelsLockParser.validate(entry)
        } catch {
            throw ModelDownloadError.invalidEntry(error.localizedDescription)
        }
        let finalURL = destinationURL(for: entry)
        let partURL = partialURL(for: entry)
        if fileManager.fileExists(atPath: finalURL.path) {
            try fileManager.removeItem(at: finalURL)
        }
        if fileManager.fileExists(atPath: partURL.path) {
            try fileManager.removeItem(at: partURL)
        }
    }

    /// Streams `fileURL` in fixed-size chunks through `CryptoKit.SHA256` with O(1) RAM.
    public static func streamingSHA256(of fileURL: URL, chunkSize: Int = 1_048_576) throws -> String {
        let handle: FileHandle
        do {
            handle = try FileHandle(forReadingFrom: fileURL)
        } catch {
            throw ModelDownloadError.ioError("Cannot read \(fileURL.path): \(error.localizedDescription)")
        }
        defer { try? handle.close() }

        var hasher = SHA256()
        while true {
            let chunk: Data?
            do {
                chunk = try handle.read(upToCount: chunkSize)
            } catch {
                throw ModelDownloadError.ioError("Read failed for \(fileURL.path): \(error.localizedDescription)")
            }
            guard let chunk, !chunk.isEmpty else { break }
            hasher.update(data: chunk)
        }
        let digest = hasher.finalize()
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    public static func availableDiskBytes(at directory: URL) -> Int64? {
        var probe = directory
        let fm = FileManager.default
        while !fm.fileExists(atPath: probe.path) && probe.path != "/" {
            probe = probe.deletingLastPathComponent()
        }
        if let vals = try? probe.resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey]),
           let important = vals.volumeAvailableCapacityForImportantUsage,
           important > 0 {
            return important
        }
        if let vals = try? probe.resourceValues(forKeys: [.volumeAvailableCapacityKey]),
           let regular = vals.volumeAvailableCapacity {
            return Int64(regular)
        }
        return nil
    }

    public static func checkFreeDiskSpace(
        at directory: URL,
        requiredBytes: Int64,
        safetyMarginBytes: Int64 = 256 * 1024 * 1024
    ) throws {
        let needed = requiredBytes.addingReportingOverflow(safetyMarginBytes).overflow
            ? Int64.max
            : (requiredBytes + safetyMarginBytes)
        if let available = availableDiskBytes(at: directory), available < needed {
            throw ModelDownloadError.insufficientDiskSpace(required: needed, available: available)
        }
    }

    /// Downloads `entry` into `<dest>.part` using HTTP `Range` resumption, verifies streaming `SHA256`,
    /// and atomically moves into `modelsDirectory/<dest>`.
    public func download(
        _ entry: ModelsLockEntry,
        bearerToken: String? = nil,
        sessionConfiguration: URLSessionConfiguration = .default,
        onProgress: (@Sendable (Int64, Int64) -> Void)? = nil
    ) async throws -> URL {
        do {
            try ModelsLockParser.validate(entry)
        } catch {
            throw ModelDownloadError.invalidEntry(error.localizedDescription)
        }
        guard let remoteURL = URL(string: entry.url) else {
            throw ModelDownloadError.invalidEntry("Malformed URL: \(entry.url)")
        }

        let fm = FileManager.default
        let finalURL = destinationURL(for: entry)
        let partURL = partialURL(for: entry)
        let parentDir = finalURL.deletingLastPathComponent()

        do {
            try fm.createDirectory(at: parentDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        } catch {
            throw ModelDownloadError.ioError("Cannot create models directory \(parentDir.path): \(error.localizedDescription)")
        }

        // Idempotent fast path: already installed and verified.
        if fm.fileExists(atPath: finalURL.path),
           let existingHash = try? Self.streamingSHA256(of: finalURL),
           existingHash == entry.sha256.lowercased() {
            onProgress?(entry.bytes, entry.bytes)
            return finalURL
        }

        var existingOffset = Self.fileSize(at: partURL, fileManager: fm)
        if existingOffset > entry.bytes {
            try? fm.removeItem(at: partURL)
            existingOffset = 0
        }

        let remainingBytes = max(0, entry.bytes - existingOffset)
        try Self.checkFreeDiskSpace(
            at: parentDir,
            requiredBytes: remainingBytes,
            safetyMarginBytes: safetyMarginBytes
        )

        if existingOffset < entry.bytes {
            var request = URLRequest(url: remoteURL)
            request.httpMethod = "GET"
            if existingOffset > 0 {
                request.setValue("bytes=\(existingOffset)-", forHTTPHeaderField: "Range")
            }
            if let bearerToken, !bearerToken.isEmpty {
                request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
            }

            try await performStreamingDownload(
                request: request,
                partURL: partURL,
                existingOffset: existingOffset,
                expectedTotalBytes: entry.bytes,
                sessionConfiguration: sessionConfiguration,
                onProgress: onProgress
            )
        }

        // Verify full streaming SHA-256 before atomic promotion into final path.
        let actualHash = try Self.streamingSHA256(of: partURL)
        let expectedHash = entry.sha256.lowercased()
        guard actualHash == expectedHash else {
            try? fm.removeItem(at: partURL)
            throw ModelDownloadError.checksumMismatch(expected: expectedHash, actual: actualHash)
        }

        do {
            if fm.fileExists(atPath: finalURL.path) {
                _ = try fm.replaceItemAt(finalURL, withItemAt: partURL)
            } else {
                try fm.moveItem(at: partURL, to: finalURL)
            }
        } catch {
            throw ModelDownloadError.ioError("Atomic move failed for \(finalURL.path): \(error.localizedDescription)")
        }

        // Prepare persistent litert-cache/ alongside the installed model.
        _ = try? LiteRTCacheDirectory.ensureCacheDirectory(forModel: finalURL, fileManager: fm)
        onProgress?(entry.bytes, entry.bytes)
        return finalURL
    }

    private func performStreamingDownload(
        request: URLRequest,
        partURL: URL,
        existingOffset: Int64,
        expectedTotalBytes: Int64,
        sessionConfiguration: URLSessionConfiguration,
        onProgress: (@Sendable (Int64, Int64) -> Void)?
    ) async throws {
        let delegate = StreamingPartDownloadDelegate(
            partURL: partURL,
            existingOffset: existingOffset,
            expectedTotalBytes: expectedTotalBytes,
            onProgress: onProgress
        )
        let session = URLSession(configuration: sessionConfiguration, delegate: delegate, delegateQueue: nil)
        defer { session.finishTasksAndInvalidate() }

        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            delegate.start(continuation: continuation)
            let task = session.dataTask(with: request)
            task.resume()
        }
    }

    private static func fileSize(at url: URL, fileManager: FileManager) -> Int64 {
        guard let attrs = try? fileManager.attributesOfItem(atPath: url.path),
              let num = attrs[.size] as? NSNumber
        else {
            return 0
        }
        return num.int64Value
    }
}

private final class StreamingPartDownloadDelegate: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let lock = NSLock()
    private let partURL: URL
    private let existingOffset: Int64
    private let expectedTotalBytes: Int64
    private let onProgress: (@Sendable (Int64, Int64) -> Void)?

    private var continuation: CheckedContinuation<Void, Error>?
    private var fileHandle: FileHandle?
    private var writtenBytes: Int64 = 0
    private var responseError: ModelDownloadError?
    private var treated416AsComplete: Bool = false

    init(
        partURL: URL,
        existingOffset: Int64,
        expectedTotalBytes: Int64,
        onProgress: (@Sendable (Int64, Int64) -> Void)?
    ) {
        self.partURL = partURL
        self.existingOffset = existingOffset
        self.expectedTotalBytes = expectedTotalBytes
        self.onProgress = onProgress
    }

    func start(continuation: CheckedContinuation<Void, Error>) {
        lock.lock()
        self.continuation = continuation
        lock.unlock()
    }

    func urlSession(
        _ session: URLSession,
        dataTask: URLSessionDataTask,
        didReceive response: URLResponse,
        completionHandler: @escaping (URLSession.ResponseDisposition) -> Void
    ) {
        guard let http = response as? HTTPURLResponse else {
            finishWithError(ModelDownloadError.networkError("Non-HTTP response."))
            completionHandler(.cancel)
            return
        }

        let fm = FileManager.default
        do {
            switch http.statusCode {
            case 206:
                if !fm.fileExists(atPath: partURL.path) {
                    fm.createFile(atPath: partURL.path, contents: nil, attributes: [.posixPermissions: 0o600])
                }
                let handle = try FileHandle(forWritingTo: partURL)
                try handle.seek(toOffset: UInt64(max(0, existingOffset)))
                lock.lock()
                self.fileHandle = handle
                self.writtenBytes = existingOffset
                lock.unlock()
                completionHandler(.allow)

            case 200:
                fm.createFile(atPath: partURL.path, contents: nil, attributes: [.posixPermissions: 0o600])
                let handle = try FileHandle(forWritingTo: partURL)
                try handle.truncate(atOffset: 0)
                lock.lock()
                self.fileHandle = handle
                self.writtenBytes = 0
                lock.unlock()
                completionHandler(.allow)

            case 416 where existingOffset == expectedTotalBytes:
                lock.lock()
                self.treated416AsComplete = true
                lock.unlock()
                completionHandler(.cancel)

            default:
                lock.lock()
                self.responseError = .httpError(statusCode: http.statusCode)
                lock.unlock()
                completionHandler(.cancel)
            }
        } catch {
            lock.lock()
            self.responseError = .ioError("Cannot open partial file \(partURL.path): \(error.localizedDescription)")
            lock.unlock()
            completionHandler(.cancel)
        }
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        lock.lock()
        let handle = self.fileHandle
        lock.unlock()
        guard let handle else { return }

        do {
            try handle.write(contentsOf: data)
            lock.lock()
            self.writtenBytes += Int64(data.count)
            let progress = self.writtenBytes
            lock.unlock()
            onProgress?(progress, expectedTotalBytes)
        } catch {
            lock.lock()
            self.responseError = .ioError("Failed writing partial file: \(error.localizedDescription)")
            lock.unlock()
            dataTask.cancel()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        lock.lock()
        let handle = self.fileHandle
        self.fileHandle = nil
        let recordedError = self.responseError
        let done416 = self.treated416AsComplete
        let cont = self.continuation
        self.continuation = nil
        lock.unlock()

        try? handle?.synchronize()
        try? handle?.close()

        guard let cont else { return }
        if done416 {
            cont.resume(returning: ())
        } else if let recordedError {
            cont.resume(throwing: recordedError)
        } else if let error {
            cont.resume(throwing: ModelDownloadError.networkError(error.localizedDescription))
        } else {
            cont.resume(returning: ())
        }
    }

    private func finishWithError(_ error: ModelDownloadError) {
        lock.lock()
        self.responseError = error
        lock.unlock()
    }
}
