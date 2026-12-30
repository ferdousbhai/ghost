import Compression
import Foundation
import SQLite3

private let sqliteTransient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

// MARK: - Errors

public enum AppleStoreError: Error, LocalizedError, Equatable, Sendable {
    case databaseNotFound(String)
    case databaseOpenFailed(String)
    case queryFailed(String)
    case notFound(String)
    case invalidGzip(String)
    case decompressionLimitExceeded(Int)
    case invalidProtobuf(String)
    case passwordProtected
    case keyUnavailable(String)

    public var errorDescription: String? {
        switch self {
        case .databaseNotFound(let path): return "Apple database not found: \(path)"
        case .databaseOpenFailed(let msg): return "Cannot open SQLite database read-only: \(msg)"
        case .queryFailed(let msg): return "SQLite query failed: \(msg)"
        case .notFound(let msg): return msg
        case .invalidGzip(let msg): return "Invalid gzip stream: \(msg)"
        case .decompressionLimitExceeded(let limit): return "Decompressed payload exceeded limit (\(limit) bytes)."
        case .invalidProtobuf(let msg): return "Invalid Apple Notes protobuf: \(msg)"
        case .passwordProtected: return "Note is password-protected."
        case .keyUnavailable(let msg): return msg
        }
    }
}

// MARK: - Pure-Swift RFC 1952 Gzip Codec (via Apple Compression framework)

public enum GzipCodec {
    public static let defaultMaxBytes = 8 * 1024 * 1024

    public static func isGzip(_ data: Data) -> Bool {
        data.count >= 2 && data[data.startIndex] == 0x1F && data[data.index(after: data.startIndex)] == 0x8B
    }

    /// Decompresses an RFC 1952 gzip container using Apple's `Compression` (`OutputFilter(.decompress, using: .zlib)` raw DEFLATE).
    public static func decompressGzip(_ data: Data, maxBytes: Int = defaultMaxBytes) throws -> Data {
        let bytes = [UInt8](data)
        guard bytes.count >= 18 else {
            throw AppleStoreError.invalidGzip("Truncated gzip buffer (\(bytes.count) bytes).")
        }
        guard bytes[0] == 0x1F, bytes[1] == 0x8B, bytes[2] == 0x08 else {
            throw AppleStoreError.invalidGzip("Unexpected gzip header magic or method.")
        }

        let flags = bytes[3]
        var offset = 10

        // FEXTRA (0x04)
        if (flags & 0x04) != 0 {
            guard offset + 2 <= bytes.count else {
                throw AppleStoreError.invalidGzip("Truncated FEXTRA length.")
            }
            let xlen = Int(bytes[offset]) | (Int(bytes[offset + 1]) << 8)
            offset += 2 + xlen
        }
        // FNAME (0x08)
        if (flags & 0x08) != 0 {
            guard let nul = bytes[min(offset, bytes.count)...].firstIndex(of: 0) else {
                throw AppleStoreError.invalidGzip("Unterminated FNAME.")
            }
            offset = nul + 1
        }
        // FCOMMENT (0x10)
        if (flags & 0x10) != 0 {
            guard let nul = bytes[min(offset, bytes.count)...].firstIndex(of: 0) else {
                throw AppleStoreError.invalidGzip("Unterminated FCOMMENT.")
            }
            offset = nul + 1
        }
        // FHCRC (0x02)
        if (flags & 0x02) != 0 {
            offset += 2
        }

        let payloadEnd = bytes.count - 8
        guard offset <= payloadEnd else {
            throw AppleStoreError.invalidGzip("Corrupt gzip header offset.")
        }

        let rawDeflate = Data(bytes[offset..<payloadEnd])
        var output = Data()
        do {
            let filter = try OutputFilter(.decompress, using: .zlib) { (chunk: Data?) in
                if let chunk {
                    if output.count + chunk.count > maxBytes {
                        throw AppleStoreError.decompressionLimitExceeded(maxBytes)
                    }
                    output.append(chunk)
                }
            }
            try filter.write(rawDeflate)
            try filter.finalize()
        } catch let storeErr as AppleStoreError {
            throw storeErr
        } catch {
            throw AppleStoreError.invalidGzip(error.localizedDescription)
        }
        return output
    }

    /// Compresses `data` into a standard RFC 1952 gzip stream (10-byte header + raw DEFLATE + IEEE CRC32 + ISIZE).
    public static func compressGzip(_ data: Data) throws -> Data {
        var rawDeflate = Data()
        do {
            let filter = try OutputFilter(.compress, using: .zlib) { (chunk: Data?) in
                if let chunk {
                    rawDeflate.append(chunk)
                }
            }
            try filter.write(data)
            try filter.finalize()
        } catch {
            throw AppleStoreError.invalidGzip("Compression failed: \(error.localizedDescription)")
        }

        var out = Data(capacity: 10 + rawDeflate.count + 8)
        // RFC 1952 header: ID1, ID2, CM=8 (deflate), FLG=0, MTIME=0, XFL=0, OS=255.
        out.append(contentsOf: [0x1F, 0x8B, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF])
        out.append(rawDeflate)

        let crc = crc32(data)
        let isize = UInt32(truncatingIfNeeded: data.count)
        appendLittleEndian(crc, to: &out)
        appendLittleEndian(isize, to: &out)
        return out
    }

    private static func appendLittleEndian(_ value: UInt32, to data: inout Data) {
        data.append(UInt8(value & 0xFF))
        data.append(UInt8((value >> 8) & 0xFF))
        data.append(UInt8((value >> 16) & 0xFF))
        data.append(UInt8((value >> 24) & 0xFF))
    }

    /// Standard IEEE 802.3 CRC-32 used by RFC 1952 gzip trailers.
    public static func crc32(_ data: Data) -> UInt32 {
        var crc: UInt32 = 0xFFFF_FFFF
        for byte in data {
            crc ^= UInt32(byte)
            for _ in 0..<8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >>= 1
                }
            }
        }
        return ~crc
    }
}

// MARK: - Apple Notes Protobuf Decoder

/// Minimal zero-dependency protobuf wire decoder for Apple Notes `NoteStoreProto`:
/// `NoteStoreProto` (field 2: `Document`) -> `Document` (field 3: `Note`) -> `Note` (field 2: `note_text`).
public enum AppleNoteProtobufDecoder {
    public static func decodeNoteBody(from blob: Data) throws -> String {
        let protoBytes: Data
        if GzipCodec.isGzip(blob) {
            protoBytes = try GzipCodec.decompressGzip(blob)
        } else {
            protoBytes = blob
        }

        let bytes = [UInt8](protoBytes)
        guard let documentBytes = findLengthDelimitedField(in: bytes, fieldNumber: 2) else {
            throw AppleStoreError.invalidProtobuf("Missing NoteStoreProto.document (field 2).")
        }
        guard let noteBytes = findLengthDelimitedField(in: documentBytes, fieldNumber: 3) else {
            throw AppleStoreError.invalidProtobuf("Missing Document.note (field 3).")
        }
        guard let textBytes = findLengthDelimitedField(in: noteBytes, fieldNumber: 2) else {
            return ""
        }
        return String(decoding: textBytes, as: UTF8.self)
    }

    /// Encodes a minimal valid `NoteStoreProto` carrying `text` (useful for testing and fixture generation).
    public static func encodeNoteStoreProto(text: String) -> Data {
        let textField = encodeLengthDelimited(fieldNumber: 2, payload: [UInt8](text.utf8))
        let noteField = encodeLengthDelimited(fieldNumber: 3, payload: textField)
        let docField = encodeLengthDelimited(fieldNumber: 2, payload: noteField)
        return Data(docField)
    }

    private static func findLengthDelimitedField(in bytes: [UInt8], fieldNumber target: UInt64) -> [UInt8]? {
        var idx = 0
        while idx < bytes.count {
            guard let tag = readVarint(bytes, index: &idx) else { return nil }
            let fieldNumber = tag >> 3
            let wireType = tag & 0x07
            switch wireType {
            case 0: // Varint
                guard readVarint(bytes, index: &idx) != nil else { return nil }
            case 1: // 64-bit
                guard idx + 8 <= bytes.count else { return nil }
                idx += 8
            case 2: // Length-delimited
                guard let len64 = readVarint(bytes, index: &idx),
                      len64 <= UInt64(bytes.count - idx)
                else { return nil }
                let length = Int(len64)
                let slice = Array(bytes[idx..<(idx + length)])
                idx += length
                if fieldNumber == target {
                    return slice
                }
            case 5: // 32-bit
                guard idx + 4 <= bytes.count else { return nil }
                idx += 4
            default:
                return nil
            }
        }
        return nil
    }

    private static func readVarint(_ bytes: [UInt8], index: inout Int) -> UInt64? {
        var result: UInt64 = 0
        var shift: UInt64 = 0
        while index < bytes.count && shift < 64 {
            let byte = bytes[index]
            index += 1
            result |= UInt64(byte & 0x7F) << shift
            if (byte & 0x80) == 0 {
                return result
            }
            shift += 7
        }
        return nil
    }

    private static func encodeVarint(_ value: UInt64) -> [UInt8] {
        var v = value
        var out: [UInt8] = []
        repeat {
            var byte = UInt8(v & 0x7F)
            v >>= 7
            if v != 0 {
                byte |= 0x80
            }
            out.append(byte)
        } while v != 0
        return out
    }

    private static func encodeLengthDelimited(fieldNumber: UInt64, payload: [UInt8]) -> [UInt8] {
        let tag = (fieldNumber << 3) | 2
        var out = encodeVarint(tag)
        out.append(contentsOf: encodeVarint(UInt64(payload.count)))
        out.append(contentsOf: payload)
        return out
    }
}

// MARK: - Read-Only SQLite Helper

enum ReadOnlySQLite {
    static func open(at url: URL) throws -> OpaquePointer {
        guard FileManager.default.fileExists(atPath: url.path) else {
            throw AppleStoreError.databaseNotFound(url.path)
        }

        let encodedPath = url.path.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? url.path
        let candidates = [
            "file:\(encodedPath)?mode=ro",
            "file:\(encodedPath)?mode=ro&immutable=1",
        ]

        var lastMessage = "unknown error"
        for uri in candidates {
            var db: OpaquePointer?
            let rc = sqlite3_open_v2(uri, &db, SQLITE_OPEN_READONLY | SQLITE_OPEN_URI, nil)
            if rc == SQLITE_OK, let handle = db {
                _ = sqlite3_exec(handle, "PRAGMA query_only = ON;", nil, nil, nil)
                return handle
            }
            if let handle = db {
                lastMessage = String(cString: sqlite3_errmsg(handle))
                sqlite3_close(handle)
            }
        }
        throw AppleStoreError.databaseOpenFailed("\(url.path): \(lastMessage)")
    }

    static func tableExists(_ db: OpaquePointer, name: String) -> Bool {
        var stmt: OpaquePointer?
        let sql = "SELECT 1 FROM sqlite_master WHERE type='table' AND name=? LIMIT 1;"
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            return false
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_text(stmt, 1, name, -1, sqliteTransient)
        return sqlite3_step(stmt) == SQLITE_ROW
    }

    static func columnNames(_ db: OpaquePointer, table: String) -> Set<String> {
        var stmt: OpaquePointer?
        let sql = "PRAGMA table_info(\(table));"
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            return []
        }
        defer { sqlite3_finalize(stmt) }
        var cols: Set<String> = []
        while sqlite3_step(stmt) == SQLITE_ROW {
            if let ptr = sqlite3_column_text(stmt, 1) {
                cols.insert(String(cString: ptr).lowercased())
            }
        }
        return cols
    }

    static func text(_ stmt: OpaquePointer, column: Int32) -> String? {
        guard sqlite3_column_type(stmt, column) != SQLITE_NULL,
              let ptr = sqlite3_column_text(stmt, column)
        else {
            return nil
        }
        return String(cString: ptr)
    }

    static func int64(_ stmt: OpaquePointer, column: Int32) -> Int64? {
        guard sqlite3_column_type(stmt, column) != SQLITE_NULL else { return nil }
        return sqlite3_column_int64(stmt, column)
    }

    static func double(_ stmt: OpaquePointer, column: Int32) -> Double? {
        guard sqlite3_column_type(stmt, column) != SQLITE_NULL else { return nil }
        return sqlite3_column_double(stmt, column)
    }

    static func blob(_ stmt: OpaquePointer, column: Int32) -> Data? {
        guard sqlite3_column_type(stmt, column) != SQLITE_NULL,
              let ptr = sqlite3_column_blob(stmt, column)
        else {
            return nil
        }
        let count = Int(sqlite3_column_bytes(stmt, column))
        guard count > 0 else { return Data() }
        return Data(bytes: ptr, count: count)
    }
}

// MARK: - Apple Mail Store (Read-Only Envelope Index + .emlx)

public struct AppleMailMessage: Codable, Equatable, Sendable, Identifiable {
    public var id: Int64 { rowID }
    public let rowID: Int64
    public let messageID: String?
    public let subject: String
    public let senderName: String?
    public let senderAddress: String?
    public let mailbox: String?
    public let receivedAtMs: Int64?
    public let isRead: Bool
    public let isFlagged: Bool
    public let summary: String?
    public let deepLink: String?

    public var displaySender: String {
        if let name = senderName, !name.isEmpty, let addr = senderAddress, !addr.isEmpty, name != addr {
            return "\(name) <\(addr)>"
        }
        return senderAddress ?? senderName ?? "Unknown"
    }
}

public struct EMLXMessage: Codable, Equatable, Sendable {
    public let headers: [String: String]
    public let body: String
    public let messageID: String?
    public let subject: String?
    public let from: String?
    public let to: String?
    public let date: String?
}

public struct AppleMailMessageDetail: Codable, Equatable, Sendable {
    public let message: AppleMailMessage
    public let body: String
    public let emlxPath: String?
    public let headers: [String: String]
}

public enum EMLXParser {
    /// Parses an Apple Mail `.emlx` file (`<byte-count>\n<RFC5322 bytes><plist>`).
    public static func parse(_ data: Data) -> EMLXMessage {
        let rawRFC5322: Data
        if let newlineIdx = data.firstIndex(of: UInt8(ascii: "\n")),
           let countStr = String(data: data[data.startIndex..<newlineIdx], encoding: .ascii)?
               .trimmingCharacters(in: .whitespacesAndNewlines),
           let byteCount = Int(countStr),
           byteCount > 0 {
            let start = data.index(after: newlineIdx)
            let end = min(start + byteCount, data.endIndex)
            rawRFC5322 = Data(data[start..<end])
        } else {
            rawRFC5322 = data
        }

        let text = String(data: rawRFC5322, encoding: .utf8)
            ?? String(data: rawRFC5322, encoding: .isoLatin1)
            ?? String(decoding: rawRFC5322, as: UTF8.self)

        let (headers, rawBody) = splitHeadersAndBody(text)
        let body = extractBody(headers: headers, rawBody: rawBody)

        return EMLXMessage(
            headers: headers,
            body: body.trimmingCharacters(in: .whitespacesAndNewlines),
            messageID: headers["message-id"],
            subject: headers["subject"],
            from: headers["from"],
            to: headers["to"],
            date: headers["date"]
        )
    }

    private static func splitHeadersAndBody(_ raw: String) -> ([String: String], String) {
        let normalized = raw.replacingOccurrences(of: "\r\n", with: "\n")
        let headerSection: String
        let bodySection: String
        if let range = normalized.range(of: "\n\n") {
            headerSection = String(normalized[..<range.lowerBound])
            bodySection = String(normalized[range.upperBound...])
        } else {
            headerSection = normalized
            bodySection = ""
        }

        var unfoldedLines: [String] = []
        for line in headerSection.split(separator: "\n", omittingEmptySubsequences: false) {
            if (line.hasPrefix(" ") || line.hasPrefix("\t")), !unfoldedLines.isEmpty {
                unfoldedLines[unfoldedLines.count - 1] += " " + line.trimmingCharacters(in: .whitespaces)
            } else {
                unfoldedLines.append(String(line))
            }
        }

        var headers: [String: String] = [:]
        for line in unfoldedLines {
            guard let colon = line.firstIndex(of: ":") else { continue }
            let key = String(line[..<colon]).trimmingCharacters(in: .whitespaces).lowercased()
            let val = String(line[line.index(after: colon)...]).trimmingCharacters(in: .whitespaces)
            if headers[key] == nil {
                headers[key] = val
            }
        }
        return (headers, bodySection)
    }

    private static func extractBody(headers: [String: String], rawBody: String) -> String {
        let contentType = (headers["content-type"] ?? "text/plain").lowercased()
        let transferEncoding = (headers["content-transfer-encoding"] ?? "").lowercased()

        if contentType.contains("multipart/"),
           let boundary = extractBoundary(from: headers["content-type"] ?? "") {
            let delimiter = "--\(boundary)"
            let parts = rawBody.components(separatedBy: delimiter)
            var plainText: String?
            var htmlFallback: String?

            for part in parts.dropFirst() {
                let trimmed = part.trimmingCharacters(in: .whitespacesAndNewlines)
                if trimmed.isEmpty || trimmed.hasPrefix("--") { continue }
                let cleanedPart = part.hasPrefix("\n") ? String(part.dropFirst()) : part
                let (partHeaders, partBody) = splitHeadersAndBody(cleanedPart)
                let partType = (partHeaders["content-type"] ?? "text/plain").lowercased()
                let decoded = extractBody(headers: partHeaders, rawBody: partBody)
                if partType.contains("text/plain") && !decoded.isEmpty {
                    plainText = decoded
                    break
                } else if partType.contains("text/html") && htmlFallback == nil && !decoded.isEmpty {
                    htmlFallback = stripHTMLTags(decoded)
                }
            }
            if let plainText { return plainText }
            if let htmlFallback { return htmlFallback }
        }

        let decoded: String
        if transferEncoding.contains("base64") {
            let compact = rawBody.filter { !$0.isWhitespace && !$0.isNewline }
            if let data = Data(base64Encoded: compact),
               let str = String(data: data, encoding: .utf8) ?? String(data: data, encoding: .isoLatin1) {
                decoded = str
            } else {
                decoded = rawBody
            }
        } else if transferEncoding.contains("quoted-printable") {
            decoded = decodeQuotedPrintable(rawBody)
        } else {
            decoded = rawBody
        }

        return contentType.contains("text/html") ? stripHTMLTags(decoded) : decoded
    }

    private static func extractBoundary(from contentType: String) -> String? {
        for segment in contentType.split(separator: ";") {
            let trimmed = segment.trimmingCharacters(in: .whitespaces)
            let lower = trimmed.lowercased()
            if lower.hasPrefix("boundary=") {
                var value = String(trimmed.dropFirst("boundary=".count)).trimmingCharacters(in: .whitespaces)
                if value.hasPrefix("\"") && value.hasSuffix("\"") && value.count >= 2 {
                    value = String(value.dropFirst().dropLast())
                }
                return value.isEmpty ? nil : value
            }
        }
        return nil
    }

    private static func decodeQuotedPrintable(_ input: String) -> String {
        let joined = input.replacingOccurrences(of: "=\n", with: "")
        var bytes: [UInt8] = []
        let utf8 = Array(joined.utf8)
        var i = 0
        while i < utf8.count {
            if utf8[i] == UInt8(ascii: "="),
               i + 2 < utf8.count,
               let hi = hexVal(utf8[i + 1]),
               let lo = hexVal(utf8[i + 2]) {
                bytes.append((hi << 4) | lo)
                i += 3
            } else {
                bytes.append(utf8[i])
                i += 1
            }
        }
        return String(decoding: bytes, as: UTF8.self)
    }

    private static func hexVal(_ b: UInt8) -> UInt8? {
        switch b {
        case UInt8(ascii: "0")...UInt8(ascii: "9"): return b - UInt8(ascii: "0")
        case UInt8(ascii: "A")...UInt8(ascii: "F"): return b - UInt8(ascii: "A") + 10
        case UInt8(ascii: "a")...UInt8(ascii: "f"): return b - UInt8(ascii: "a") + 10
        default: return nil
        }
    }

    private static func stripHTMLTags(_ html: String) -> String {
        var out = ""
        var inTag = false
        for ch in html {
            if ch == "<" {
                inTag = true
            } else if ch == ">" {
                inTag = false
                out.append(" ")
            } else if !inTag {
                out.append(ch)
            }
        }
        return out
            .replacingOccurrences(of: "&nbsp;", with: " ")
            .replacingOccurrences(of: "&amp;", with: "&")
            .replacingOccurrences(of: "&lt;", with: "<")
            .replacingOccurrences(of: "&gt;", with: ">")
            .replacingOccurrences(of: "&quot;", with: "\"")
    }
}

public struct AppleMailStore: Sendable {
    public let databaseURL: URL
    public let mailRootURL: URL

    public init(databaseURL: URL, mailRootURL: URL) {
        self.databaseURL = databaseURL
        self.mailRootURL = mailRootURL
    }

    /// Discovers the newest `~/Library/Mail/V*/MailData/Envelope Index` on this Mac.
    public static func discoverDefault(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) throws -> AppleMailStore {
        let mailDir = homeDirectory.appendingPathComponent("Library/Mail", isDirectory: true)
        guard let entries = try? FileManager.default.contentsOfDirectory(
            at: mailDir,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) else {
            throw AppleStoreError.databaseNotFound(mailDir.path)
        }

        let versions: [(Int, URL)] = entries.compactMap { url in
            let name = url.lastPathComponent
            guard name.hasPrefix("V"), let num = Int(name.dropFirst()) else { return nil }
            let db = url.appendingPathComponent("MailData/Envelope Index")
            guard FileManager.default.fileExists(atPath: db.path) else { return nil }
            return (num, url)
        }.sorted { $0.0 > $1.0 }

        guard let newest = versions.first else {
            throw AppleStoreError.databaseNotFound(mailDir.appendingPathComponent("V*/MailData/Envelope Index").path)
        }
        return AppleMailStore(
            databaseURL: newest.1.appendingPathComponent("MailData/Envelope Index"),
            mailRootURL: newest.1
        )
    }

    public func listMessages(
        limit: Int = 15,
        mailboxFilter: String? = "inbox",
        unreadOnly: Bool = false
    ) throws -> [AppleMailMessage] {
        try queryMessages(
            searchQuery: nil,
            mailboxFilter: mailboxFilter,
            unreadOnly: unreadOnly,
            rowID: nil,
            messageIDMatch: nil,
            limit: max(1, min(limit, 200))
        )
    }

    public func searchMessages(query: String, limit: Int = 15) throws -> [AppleMailMessage] {
        try queryMessages(
            searchQuery: query,
            mailboxFilter: nil,
            unreadOnly: false,
            rowID: nil,
            messageIDMatch: nil,
            limit: max(1, min(limit, 200))
        )
    }

    public func readMessage(id: String) throws -> AppleMailMessageDetail {
        let trimmed = id.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw AppleStoreError.notFound("Mail message identifier is empty.")
        }
        if let rowID = Int64(trimmed) {
            return try readMessage(rowID: rowID)
        }
        let matches = try queryMessages(
            searchQuery: nil,
            mailboxFilter: nil,
            unreadOnly: false,
            rowID: nil,
            messageIDMatch: trimmed,
            limit: 1
        )
        guard let msg = matches.first else {
            throw AppleStoreError.notFound("Mail message not found: \(trimmed)")
        }
        return try loadDetail(for: msg)
    }

    public func resolveRFCMessageID(id: String) -> String? {
        let bare = ICloudMailSummary.stripAngleBrackets(id)
        if bare.contains("@") {
            return bare
        }
        if let detail = try? readMessage(id: bare),
           let msgID = detail.message.messageID {
            let resolved = ICloudMailSummary.stripAngleBrackets(msgID)
            if resolved.contains("@") {
                return resolved
            }
        }
        return nil
    }

    public func readMessage(rowID: Int64) throws -> AppleMailMessageDetail {
        let matches = try queryMessages(
            searchQuery: nil,
            mailboxFilter: nil,
            unreadOnly: false,
            rowID: rowID,
            messageIDMatch: nil,
            limit: 1
        )
        guard let msg = matches.first else {
            throw AppleStoreError.notFound("Mail message ROWID \(rowID) not found.")
        }
        return try loadDetail(for: msg)
    }

    private func loadDetail(for initial: AppleMailMessage) throws -> AppleMailMessageDetail {
        var msg = initial
        if let emlxURL = findEMLXFile(rowID: msg.rowID), let data = try? Data(contentsOf: emlxURL) {
            let parsed = EMLXParser.parse(data)
            let resolvedMessageID = parsed.messageID ?? msg.messageID
            let resolvedLink = resolvedMessageID.flatMap { MacDeepLink.mail(messageID: $0)?.absoluteString } ?? msg.deepLink
            msg = AppleMailMessage(
                rowID: msg.rowID,
                messageID: resolvedMessageID,
                subject: parsed.subject ?? msg.subject,
                senderName: msg.senderName,
                senderAddress: msg.senderAddress ?? parsed.from,
                mailbox: msg.mailbox,
                receivedAtMs: msg.receivedAtMs,
                isRead: msg.isRead,
                isFlagged: msg.isFlagged,
                summary: msg.summary,
                deepLink: resolvedLink
            )
            return AppleMailMessageDetail(
                message: msg,
                body: parsed.body,
                emlxPath: emlxURL.path,
                headers: parsed.headers
            )
        }

        return AppleMailMessageDetail(
            message: msg,
            body: msg.summary ?? "",
            emlxPath: nil,
            headers: [:]
        )
    }

    private func queryMessages(
        searchQuery: String?,
        mailboxFilter: String?,
        unreadOnly: Bool,
        rowID: Int64?,
        messageIDMatch: String?,
        limit: Int
    ) throws -> [AppleMailMessage] {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }

        let msgCols = ReadOnlySQLite.columnNames(db, table: "messages")
        let hasSummaries = ReadOnlySQLite.tableExists(db, name: "summaries") && msgCols.contains("summary")
        let hasDeleted = msgCols.contains("deleted")
        let hasMessageID = msgCols.contains("message_id")
        let hasMessageIDHeader = msgCols.contains("message_id_header")
        let hasFlagged = msgCols.contains("flagged")
        let hasRead = msgCols.contains("read")

        let msgIDExpr: String
        if hasMessageIDHeader && hasMessageID {
            msgIDExpr = "COALESCE(NULLIF(CAST(m.message_id_header AS TEXT), ''), CAST(m.message_id AS TEXT))"
        } else if hasMessageIDHeader {
            msgIDExpr = "CAST(m.message_id_header AS TEXT)"
        } else if hasMessageID {
            msgIDExpr = "CAST(m.message_id AS TEXT)"
        } else {
            msgIDExpr = "NULL"
        }
        let readExpr = hasRead ? "COALESCE(m.read, 0)" : "0"
        let flaggedExpr = hasFlagged ? "COALESCE(m.flagged, 0)" : "0"
        let summaryJoin = hasSummaries ? "LEFT JOIN summaries sm ON m.summary = sm.ROWID" : ""
        let summaryExpr = hasSummaries ? "sm.summary" : "NULL"

        var conditions: [String] = []
        if hasDeleted {
            conditions.append("COALESCE(m.deleted, 0) = 0")
        }
        if unreadOnly && hasRead {
            conditions.append("COALESCE(m.read, 0) = 0")
        }
        var bindings: [String] = []
        if let rowID {
            conditions.append("m.ROWID = \(rowID)")
        }
        if let messageIDMatch, !messageIDMatch.isEmpty {
            let bare = ICloudMailSummary.stripAngleBrackets(messageIDMatch)
            conditions.append("(\(msgIDExpr) = ? OR \(msgIDExpr) = ?)")
            bindings.append(bare)
            bindings.append("<\(bare)>")
        }
        if let mailboxFilter {
            let normalized = mailboxFilter.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            switch normalized {
            case "", "all":
                break
            case "inbox":
                conditions.append("(LOWER(mb.url) LIKE '%/inbox%' OR LOWER(mb.url) LIKE '%inbox')")
            case "archive":
                conditions.append("(LOWER(mb.url) LIKE '%archive%' OR LOWER(mb.url) LIKE '%all%20mail%' OR LOWER(mb.url) LIKE '%all mail%')")
            case "sent":
                conditions.append("LOWER(mb.url) LIKE '%sent%'")
            default:
                conditions.append("LOWER(mb.url) LIKE ?")
                bindings.append("%\(normalized)%")
            }
        }
        if let searchQuery, !searchQuery.isEmpty {
            let pattern = "%\(searchQuery)%"
            if hasSummaries {
                conditions.append("(s.subject LIKE ? OR a.address LIKE ? OR a.comment LIKE ? OR sm.summary LIKE ?)")
                bindings.append(contentsOf: [pattern, pattern, pattern, pattern])
            } else {
                conditions.append("(s.subject LIKE ? OR a.address LIKE ? OR a.comment LIKE ?)")
                bindings.append(contentsOf: [pattern, pattern, pattern])
            }
        }

        let whereClause = conditions.isEmpty ? "" : "WHERE " + conditions.joined(separator: " AND ")
        let sql = """
        SELECT m.ROWID, \(msgIDExpr), s.subject, a.comment, a.address, mb.url,
               m.date_received, \(readExpr), \(flaggedExpr), \(summaryExpr)
        FROM messages m
        LEFT JOIN subjects s ON m.subject = s.ROWID
        LEFT JOIN addresses a ON m.sender = a.ROWID
        LEFT JOIN mailboxes mb ON m.mailbox = mb.ROWID
        \(summaryJoin)
        \(whereClause)
        ORDER BY m.date_received DESC
        LIMIT ?;
        """

        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }

        var bindIndex: Int32 = 1
        for value in bindings {
            sqlite3_bind_text(stmt, bindIndex, value, -1, sqliteTransient)
            bindIndex += 1
        }
        sqlite3_bind_int64(stmt, bindIndex, Int64(limit))

        var results: [AppleMailMessage] = []
        while sqlite3_step(stmt) == SQLITE_ROW {
            let id = sqlite3_column_int64(stmt, 0)
            let rawMsgID = ReadOnlySQLite.text(stmt, column: 1)
            let subject = ReadOnlySQLite.text(stmt, column: 2) ?? "(No Subject)"
            let senderName = ReadOnlySQLite.text(stmt, column: 3)
            let senderAddr = ReadOnlySQLite.text(stmt, column: 4)
            let mailbox = ReadOnlySQLite.text(stmt, column: 5)
            let dateReceived = ReadOnlySQLite.double(stmt, column: 6).map { Int64($0 * 1000.0) }
            let isRead = (ReadOnlySQLite.int64(stmt, column: 7) ?? 0) != 0
            let isFlagged = (ReadOnlySQLite.int64(stmt, column: 8) ?? 0) != 0
            let summary = ReadOnlySQLite.text(stmt, column: 9)

            let deepLink: String?
            if let rawMsgID, rawMsgID.contains("@") {
                deepLink = MacDeepLink.mail(messageID: rawMsgID)?.absoluteString
            } else {
                deepLink = nil
            }

            results.append(AppleMailMessage(
                rowID: id,
                messageID: rawMsgID,
                subject: subject,
                senderName: senderName,
                senderAddress: senderAddr,
                mailbox: mailbox,
                receivedAtMs: dateReceived,
                isRead: isRead,
                isFlagged: isFlagged,
                summary: summary,
                deepLink: deepLink
            ))
        }
        return results
    }

    private func findEMLXFile(rowID: Int64) -> URL? {
        let targets = ["\(rowID).emlx", "\(rowID).partial.emlx"]
        guard let enumerator = FileManager.default.enumerator(
            at: mailRootURL,
            includingPropertiesForKeys: [.isRegularFileKey],
            options: [.skipsHiddenFiles]
        ) else {
            return nil
        }
        for case let url as URL in enumerator {
            if targets.contains(url.lastPathComponent) {
                return url
            }
        }
        return nil
    }
}

// MARK: - Apple Notes Store (Read-Only NoteStore.sqlite + Gzipped Protobuf)

public struct AppleNoteSummary: Codable, Equatable, Sendable, Identifiable {
    public var id: String { identifier }
    public let pk: Int64
    public let identifier: String
    public let title: String
    public let snippet: String?
    public let folder: String?
    public let modifiedAtMs: Int64?
    public let isPasswordProtected: Bool
    public let deepLink: String?
}

public struct AppleNoteDetail: Codable, Equatable, Sendable {
    public let summary: AppleNoteSummary
    public let body: String
}

public struct AppleNotesStore: Sendable {
    /// Core Data epoch (`2001-01-01T00:00:00Z`) offset in seconds from Unix epoch (`1970-01-01T00:00:00Z`).
    public static let coreDataEpochOffset: Double = 978_307_200.0

    public let databaseURL: URL

    public init(databaseURL: URL) {
        self.databaseURL = databaseURL
    }

    public static func defaultDatabaseURL(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> URL {
        homeDirectory
            .appendingPathComponent("Library/Group Containers/group.com.apple.notes/NoteStore.sqlite")
    }

    public static func discoverDefault(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> AppleNotesStore {
        AppleNotesStore(databaseURL: defaultDatabaseURL(homeDirectory: homeDirectory))
    }

    public func listNotes(limit: Int = 25, folder: String? = nil) throws -> [AppleNoteSummary] {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }

        var conditions = [
            "n.ZNOTEDATA IS NOT NULL",
            "COALESCE(n.ZMARKEDFORDELETION, 0) = 0",
        ]
        var bindings: [String] = []
        if let folder, !folder.isEmpty {
            conditions.append("f.ZTITLE2 LIKE ?")
            bindings.append("%\(folder)%")
        }

        let sql = """
        SELECT n.Z_PK, COALESCE(n.ZIDENTIFIER, CAST(n.Z_PK AS TEXT)),
               n.ZTITLE1, n.ZSNIPPET, f.ZTITLE2, n.ZMODIFICATIONDATE1,
               COALESCE(n.ZISPASSWORDPROTECTED, 0)
        FROM ZICCLOUDSYNCINGOBJECT n
        LEFT JOIN ZICCLOUDSYNCINGOBJECT f ON n.ZFOLDER = f.Z_PK
        WHERE \(conditions.joined(separator: " AND "))
        ORDER BY n.ZMODIFICATIONDATE1 DESC
        LIMIT ?;
        """

        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }

        var idx: Int32 = 1
        for val in bindings {
            sqlite3_bind_text(stmt, idx, val, -1, sqliteTransient)
            idx += 1
        }
        sqlite3_bind_int64(stmt, idx, Int64(max(1, min(limit, 200))))

        return collectSummaries(from: stmt)
    }

    public func searchNotes(query: String, limit: Int = 25) throws -> [AppleNoteSummary] {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return try listNotes(limit: limit)
        }
        let needle = trimmed.lowercased()
        let cap = max(1, min(limit, 200))

        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }

        let sql = """
        SELECT n.Z_PK, COALESCE(n.ZIDENTIFIER, CAST(n.Z_PK AS TEXT)),
               n.ZTITLE1, n.ZSNIPPET, f.ZTITLE2, n.ZMODIFICATIONDATE1,
               COALESCE(n.ZISPASSWORDPROTECTED, 0), d.ZDATA
        FROM ZICCLOUDSYNCINGOBJECT n
        LEFT JOIN ZICCLOUDSYNCINGOBJECT f ON n.ZFOLDER = f.Z_PK
        LEFT JOIN ZICNOTEDATA d ON n.ZNOTEDATA = d.Z_PK
        WHERE n.ZNOTEDATA IS NOT NULL AND COALESCE(n.ZMARKEDFORDELETION, 0) = 0
        ORDER BY n.ZMODIFICATIONDATE1 DESC
        LIMIT 500;
        """

        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }

        var matches: [AppleNoteSummary] = []
        while sqlite3_step(stmt) == SQLITE_ROW && matches.count < cap {
            let summary = parseSummaryRow(stmt)
            if summary.title.lowercased().contains(needle)
                || (summary.snippet?.lowercased().contains(needle) ?? false)
                || (summary.folder?.lowercased().contains(needle) ?? false) {
                matches.append(summary)
                continue
            }
            if !summary.isPasswordProtected,
               let blob = ReadOnlySQLite.blob(stmt, column: 7),
               let body = try? AppleNoteProtobufDecoder.decodeNoteBody(from: blob),
               body.lowercased().contains(needle) {
                matches.append(summary)
            }
        }
        return matches
    }

    public func readNote(identifierOrPK: String) throws -> AppleNoteDetail {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }

        let sql = """
        SELECT n.Z_PK, COALESCE(n.ZIDENTIFIER, CAST(n.Z_PK AS TEXT)),
               n.ZTITLE1, n.ZSNIPPET, f.ZTITLE2, n.ZMODIFICATIONDATE1,
               COALESCE(n.ZISPASSWORDPROTECTED, 0), d.ZDATA
        FROM ZICCLOUDSYNCINGOBJECT n
        LEFT JOIN ZICCLOUDSYNCINGOBJECT f ON n.ZFOLDER = f.Z_PK
        LEFT JOIN ZICNOTEDATA d ON n.ZNOTEDATA = d.Z_PK
        WHERE n.ZNOTEDATA IS NOT NULL
          AND COALESCE(n.ZMARKEDFORDELETION, 0) = 0
          AND (n.ZIDENTIFIER = ? OR CAST(n.Z_PK AS TEXT) = ? OR LOWER(n.ZTITLE1) = LOWER(?))
        ORDER BY CASE WHEN n.ZIDENTIFIER = ? THEN 0 WHEN CAST(n.Z_PK AS TEXT) = ? THEN 1 ELSE 2 END, n.ZMODIFICATIONDATE1 DESC
        LIMIT 1;
        """

        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }

        sqlite3_bind_text(stmt, 1, identifierOrPK, -1, sqliteTransient)
        sqlite3_bind_text(stmt, 2, identifierOrPK, -1, sqliteTransient)
        sqlite3_bind_text(stmt, 3, identifierOrPK, -1, sqliteTransient)
        sqlite3_bind_text(stmt, 4, identifierOrPK, -1, sqliteTransient)
        sqlite3_bind_text(stmt, 5, identifierOrPK, -1, sqliteTransient)

        guard sqlite3_step(stmt) == SQLITE_ROW else {
            throw AppleStoreError.notFound("Apple Note not found: \(identifierOrPK)")
        }

        let summary = parseSummaryRow(stmt)
        if summary.isPasswordProtected {
            throw AppleStoreError.passwordProtected
        }

        let body: String
        if let blob = ReadOnlySQLite.blob(stmt, column: 7), !blob.isEmpty {
            body = try AppleNoteProtobufDecoder.decodeNoteBody(from: blob)
        } else {
            body = summary.snippet ?? summary.title
        }
        return AppleNoteDetail(summary: summary, body: body)
    }

    private func collectSummaries(from stmt: OpaquePointer) -> [AppleNoteSummary] {
        var out: [AppleNoteSummary] = []
        while sqlite3_step(stmt) == SQLITE_ROW {
            out.append(parseSummaryRow(stmt))
        }
        return out
    }

    private func parseSummaryRow(_ stmt: OpaquePointer) -> AppleNoteSummary {
        let pk = sqlite3_column_int64(stmt, 0)
        let identifier = ReadOnlySQLite.text(stmt, column: 1) ?? String(pk)
        let title = ReadOnlySQLite.text(stmt, column: 2) ?? "(Untitled)"
        let snippet = ReadOnlySQLite.text(stmt, column: 3)
        let folder = ReadOnlySQLite.text(stmt, column: 4)
        let modifiedCoreData = ReadOnlySQLite.double(stmt, column: 5)
        let modifiedAtMs = modifiedCoreData.map { Int64(($0 + Self.coreDataEpochOffset) * 1000.0) }
        let locked = (ReadOnlySQLite.int64(stmt, column: 6) ?? 0) != 0
        let link = MacDeepLink.note(identifier: identifier)?.absoluteString

        return AppleNoteSummary(
            pk: pk,
            identifier: identifier,
            title: title,
            snippet: snippet,
            folder: folder,
            modifiedAtMs: modifiedAtMs,
            isPasswordProtected: locked,
            deepLink: link
        )
    }
}

// MARK: - Apple Messages attributedBody Decoder (NSKeyedArchiver + typedstream)

/// Pure-Swift, zero-dependency decoder for Apple Messages `chat.db` `attributedBody` blobs.
/// Supports both `NSKeyedArchiver` (`bplist00`) and Apple `typedstream` (`\x04\x0bstreamtyped`).
public enum AppleAttributedBodyDecoder {
    private static let bplistMagic: [UInt8] = Array("bplist00".utf8)
    private static let nsStringMarker: [UInt8] = Array("NSString".utf8)
    private static let nsMutableStringMarker: [UInt8] = Array("NSMutableString".utf8)
    private static let maxDecodedBytes = 4 * 1024 * 1024

    public static func decodeText(from data: Data) -> String? {
        guard !data.isEmpty else { return nil }
        let bytes = [UInt8](data)

        if bytes.count >= bplistMagic.count && Array(bytes[0..<bplistMagic.count]) == bplistMagic {
            if let decoded = decodeNSKeyedArchive(data) {
                return decoded
            }
        }
        return decodeTypedStream(bytes)
    }

    /// Strips Messages attachment placeholder characters (`U+FFFC`) and trims outer whitespace.
    public static func cleanMessageText(_ raw: String) -> String? {
        let stripped = raw.replacingOccurrences(of: "\u{FFFC}", with: "")
        let trimmed = stripped.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    /// Encodes a valid Apple `typedstream` `NSAttributedString` blob carrying `text` (for fixtures/tests).
    public static func encodeTypedStream(text: String) -> Data {
        let utf8 = [UInt8](text.utf8)
        var out: [UInt8] = [
            0x04, 0x0B,
        ]
        out.append(contentsOf: Array("streamtyped".utf8))
        out.append(contentsOf: [
            0x81, 0xE8, 0x03,
            0x84, 0x01, 0x40,
            0x84, 0x84, 0x84, 0x12,
        ])
        out.append(contentsOf: Array("NSAttributedString".utf8))
        out.append(contentsOf: [0x00, 0x84, 0x84, 0x08])
        out.append(contentsOf: Array("NSObject".utf8))
        out.append(contentsOf: [0x00, 0x85, 0x92, 0x84, 0x84, 0x84, 0x08])
        out.append(contentsOf: Array("NSString".utf8))
        out.append(contentsOf: [0x01, 0x94, 0x84, 0x01, 0x2B])

        if utf8.count < 0x80 {
            out.append(UInt8(utf8.count))
        } else if utf8.count <= Int(UInt16.max) {
            out.append(0x81)
            out.append(UInt8(utf8.count & 0xFF))
            out.append(UInt8((utf8.count >> 8) & 0xFF))
        } else {
            let count32 = UInt32(utf8.count)
            out.append(0x82)
            out.append(UInt8(count32 & 0xFF))
            out.append(UInt8((count32 >> 8) & 0xFF))
            out.append(UInt8((count32 >> 16) & 0xFF))
            out.append(UInt8((count32 >> 24) & 0xFF))
        }

        out.append(contentsOf: utf8)
        out.append(0x86)
        return Data(out)
    }

    private static func decodeNSKeyedArchive(_ data: Data) -> String? {
        if let attributed = try? NSKeyedUnarchiver.unarchivedObject(ofClass: NSAttributedString.self, from: data),
           let cleaned = cleanMessageText(attributed.string) {
            return cleaned
        }
        if let str = try? NSKeyedUnarchiver.unarchivedObject(ofClass: NSString.self, from: data),
           let cleaned = cleanMessageText(str as String) {
            return cleaned
        }

        // Safe property-list fallback for keyed archives with AppKit attribute classes.
        guard let plist = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil) as? [String: Any],
              let objects = plist["$objects"] as? [Any]
        else {
            return nil
        }
        for obj in objects {
            if let dict = obj as? [String: Any],
               let raw = dict["NS.string"] as? String,
               let cleaned = cleanMessageText(raw) {
                return cleaned
            }
        }
        let skippedNames: Set<String> = [
            "$null", "NSObject", "NSString", "NSMutableString",
            "NSAttributedString", "NSMutableAttributedString",
            "NSDictionary", "NSMutableDictionary", "NSArray", "NSMutableArray",
        ]
        for obj in objects {
            if let raw = obj as? String,
               !skippedNames.contains(raw),
               !raw.hasPrefix("__kIM"),
               let cleaned = cleanMessageText(raw) {
                return cleaned
            }
        }
        return nil
    }

    private static func decodeTypedStream(_ bytes: [UInt8]) -> String? {
        let markerEnd: Int
        if let end = findSubsequence(nsStringMarker, in: bytes, from: 0) {
            markerEnd = end
        } else if let end = findSubsequence(nsMutableStringMarker, in: bytes, from: 0) {
            markerEnd = end
        } else {
            return nil
        }

        // Locate the typedstream string payload prefix (0x01 0x2B, i.e. '\x01+') shortly after the class marker.
        let searchLimit = min(bytes.count, markerEnd + 64)
        var lengthStart: Int?
        var i = markerEnd
        while i + 1 < searchLimit {
            if bytes[i] == 0x01 && bytes[i + 1] == 0x2B {
                lengthStart = i + 2
                break
            }
            i += 1
        }
        if lengthStart == nil {
            var j = markerEnd
            while j < searchLimit {
                if bytes[j] == 0x2B {
                    lengthStart = j + 1
                    break
                }
                j += 1
            }
        }
        guard var idx = lengthStart, idx < bytes.count else {
            return nil
        }

        let length: Int
        let prefix = bytes[idx]
        idx += 1
        if prefix < 0x80 {
            length = Int(prefix)
        } else if prefix == 0x81 {
            guard idx + 2 <= bytes.count else { return nil }
            length = Int(bytes[idx]) | (Int(bytes[idx + 1]) << 8)
            idx += 2
        } else if prefix == 0x82 {
            guard idx + 4 <= bytes.count else { return nil }
            let raw = UInt32(bytes[idx])
                | (UInt32(bytes[idx + 1]) << 8)
                | (UInt32(bytes[idx + 2]) << 16)
                | (UInt32(bytes[idx + 3]) << 24)
            guard raw <= UInt32(maxDecodedBytes) else { return nil }
            length = Int(raw)
            idx += 4
        } else if prefix == 0x83 {
            guard idx + 8 <= bytes.count else { return nil }
            var raw: UInt64 = 0
            for shift in 0..<8 {
                raw |= UInt64(bytes[idx + shift]) << UInt64(shift * 8)
            }
            guard raw <= UInt64(maxDecodedBytes) else { return nil }
            length = Int(raw)
            idx += 8
        } else {
            return nil
        }

        guard length > 0, length <= maxDecodedBytes, idx + length <= bytes.count else {
            return nil
        }
        guard let decoded = String(bytes: bytes[idx..<(idx + length)], encoding: .utf8) else {
            return nil
        }
        return cleanMessageText(decoded)
    }

    private static func findSubsequence(_ needle: [UInt8], in haystack: [UInt8], from start: Int) -> Int? {
        guard !needle.isEmpty, haystack.count >= start + needle.count else { return nil }
        let lastStart = haystack.count - needle.count
        var idx = start
        while idx <= lastStart {
            var matched = true
            for k in 0..<needle.count {
                if haystack[idx + k] != needle[k] {
                    matched = false
                    break
                }
            }
            if matched {
                return idx + needle.count
            }
            idx += 1
        }
        return nil
    }
}

// MARK: - Apple Messages Store (Read-Only ~/Library/Messages/chat.db)

public struct AppleMessageChat: Codable, Equatable, Sendable, Identifiable {
    public var id: Int64 { rowID }
    public let rowID: Int64
    public let guid: String
    public let chatIdentifier: String
    public let displayName: String
    public let serviceName: String
    public let isGroup: Bool
    public let participants: [String]
    public let lastMessageText: String?
    public let lastMessageAtMs: Int64?
    public let lastMessageFromMe: Bool
    public let unreadCount: Int
    public let deepLink: String?

    public init(
        rowID: Int64,
        guid: String,
        chatIdentifier: String,
        displayName: String,
        serviceName: String,
        isGroup: Bool,
        participants: [String],
        lastMessageText: String?,
        lastMessageAtMs: Int64?,
        lastMessageFromMe: Bool,
        unreadCount: Int,
        deepLink: String?
    ) {
        self.rowID = rowID
        self.guid = guid
        self.chatIdentifier = chatIdentifier
        self.displayName = displayName
        self.serviceName = serviceName
        self.isGroup = isGroup
        self.participants = participants
        self.lastMessageText = lastMessageText
        self.lastMessageAtMs = lastMessageAtMs
        self.lastMessageFromMe = lastMessageFromMe
        self.unreadCount = unreadCount
        self.deepLink = deepLink
    }
}

public struct AppleMessageItem: Codable, Equatable, Sendable, Identifiable {
    public var id: Int64 { rowID }
    public let rowID: Int64
    public let guid: String
    public let chatRowID: Int64
    public let chatGUID: String
    public let chatIdentifier: String
    public let sender: String
    public let isFromMe: Bool
    public let isRead: Bool
    public let sentAtMs: Int64?
    public let serviceName: String
    public let text: String
    public let deepLink: String?

    public init(
        rowID: Int64,
        guid: String,
        chatRowID: Int64,
        chatGUID: String,
        chatIdentifier: String,
        sender: String,
        isFromMe: Bool,
        isRead: Bool,
        sentAtMs: Int64?,
        serviceName: String,
        text: String,
        deepLink: String?
    ) {
        self.rowID = rowID
        self.guid = guid
        self.chatRowID = chatRowID
        self.chatGUID = chatGUID
        self.chatIdentifier = chatIdentifier
        self.sender = sender
        self.isFromMe = isFromMe
        self.isRead = isRead
        self.sentAtMs = sentAtMs
        self.serviceName = serviceName
        self.text = text
        self.deepLink = deepLink
    }
}

public struct AppleMessagesStore: Sendable {
    /// Apple Core Data epoch (`2001-01-01T00:00:00Z`) offset in seconds from Unix epoch (`1970-01-01T00:00:00Z`).
    public static let appleEpochOffsetSeconds: Double = 978_307_200.0

    public let databaseURL: URL

    public init(databaseURL: URL) {
        self.databaseURL = databaseURL
    }

    public static func defaultDatabaseURL(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> URL {
        homeDirectory.appendingPathComponent("Library/Messages/chat.db")
    }

    public static func discoverDefault(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> AppleMessagesStore {
        AppleMessagesStore(databaseURL: defaultDatabaseURL(homeDirectory: homeDirectory))
    }

    /// Converts Apple Messages timestamps (nanoseconds since 2001-01-01 on High Sierra+, or seconds on older stores)
    /// into Unix epoch milliseconds.
    public static func appleTimestampToUnixMs(_ raw: Int64?) -> Int64? {
        guard let raw, raw != 0 else { return nil }
        let seconds: Double
        if raw.magnitude > 100_000_000_000 {
            seconds = Double(raw) / 1_000_000_000.0
        } else {
            seconds = Double(raw)
        }
        return Int64((seconds + appleEpochOffsetSeconds) * 1000.0)
    }

    public func listChats(limit: Int = 25) throws -> [AppleMessageChat] {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }

        let cap = max(1, min(limit, 200))
        let chatCols = ReadOnlySQLite.columnNames(db, table: "chat")
        let msgCols = ReadOnlySQLite.columnNames(db, table: "message")

        let hasStyle = chatCols.contains("style")
        let hasDisplayName = chatCols.contains("display_name")
        let hasServiceName = chatCols.contains("service_name")
        let hasIsRead = msgCols.contains("is_read")
        let hasAttributedBody = msgCols.contains("attributedbody")
        let msgFilter = messageFilterSQL(columns: msgCols)

        let styleExpr = hasStyle ? "COALESCE(c.style, 0)" : "0"
        let displayNameExpr = hasDisplayName ? "c.display_name" : "NULL"
        let serviceExpr = hasServiceName ? "COALESCE(c.service_name, 'iMessage')" : "'iMessage'"
        let unreadCondition = hasIsRead ? "COALESCE(m.is_from_me, 0) = 0 AND COALESCE(m.is_read, 0) = 0" : "0"

        let sql = """
        SELECT
            c.ROWID,
            COALESCE(c.guid, CAST(c.ROWID AS TEXT)),
            COALESCE(c.chat_identifier, ''),
            \(displayNameExpr),
            \(serviceExpr),
            \(styleExpr),
            (SELECT m.ROWID FROM message m
             INNER JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
             WHERE cmj.chat_id = c.ROWID \(msgFilter)
             ORDER BY m.date DESC, m.ROWID DESC LIMIT 1) AS last_msg_id,
            (SELECT COUNT(*) FROM message m
             INNER JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
             WHERE cmj.chat_id = c.ROWID AND \(unreadCondition) \(msgFilter)) AS unread_count
        FROM chat c
        ORDER BY COALESCE(
            (SELECT MAX(m.date) FROM message m
             INNER JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
             WHERE cmj.chat_id = c.ROWID \(msgFilter)),
            0
        ) DESC, c.ROWID DESC
        LIMIT ?;
        """

        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int64(stmt, 1, Int64(cap))

        struct RawChat {
            let rowID: Int64
            let guid: String
            let chatIdentifier: String
            let rawDisplayName: String?
            let serviceName: String
            let style: Int64
            let lastMsgID: Int64?
            let unreadCount: Int
        }

        var rows: [RawChat] = []
        while sqlite3_step(stmt) == SQLITE_ROW {
            let rowID = sqlite3_column_int64(stmt, 0)
            let guid = ReadOnlySQLite.text(stmt, column: 1) ?? String(rowID)
            let chatIdentifier = ReadOnlySQLite.text(stmt, column: 2) ?? ""
            let rawDisplayName = ReadOnlySQLite.text(stmt, column: 3)
            let serviceName = ReadOnlySQLite.text(stmt, column: 4) ?? "iMessage"
            let style = ReadOnlySQLite.int64(stmt, column: 5) ?? 0
            let lastMsgID = ReadOnlySQLite.int64(stmt, column: 6)
            let unreadCount = Int(ReadOnlySQLite.int64(stmt, column: 7) ?? 0)
            rows.append(RawChat(
                rowID: rowID,
                guid: guid,
                chatIdentifier: chatIdentifier,
                rawDisplayName: rawDisplayName,
                serviceName: serviceName,
                style: style,
                lastMsgID: lastMsgID,
                unreadCount: unreadCount
            ))
        }

        var out: [AppleMessageChat] = []
        out.reserveCapacity(rows.count)
        for row in rows {
            let participants = fetchParticipants(db: db, chatRowID: row.rowID)
            let lastMsg = row.lastMsgID.flatMap { fetchLastMessageSummary(db: db, rowID: $0, hasAttributedBody: hasAttributedBody) }
            let trimmedName = row.rawDisplayName?.trimmingCharacters(in: .whitespacesAndNewlines)
            let displayName: String
            if let trimmedName, !trimmedName.isEmpty {
                displayName = trimmedName
            } else if !participants.isEmpty {
                displayName = participants.joined(separator: ", ")
            } else if !row.chatIdentifier.isEmpty {
                displayName = row.chatIdentifier
            } else {
                displayName = row.guid
            }
            let isGroup = row.style == 43 || participants.count > 1 || row.guid.contains(";+;")
            let link = MacDeepLink.messages(chatIdentifier: row.guid)?.absoluteString

            out.append(AppleMessageChat(
                rowID: row.rowID,
                guid: row.guid,
                chatIdentifier: row.chatIdentifier,
                displayName: displayName,
                serviceName: row.serviceName,
                isGroup: isGroup,
                participants: participants,
                lastMessageText: lastMsg?.text,
                lastMessageAtMs: lastMsg?.sentAtMs,
                lastMessageFromMe: lastMsg?.isFromMe ?? false,
                unreadCount: row.unreadCount,
                deepLink: link
            ))
        }
        return out
    }

    /// The newest `limit` messages of one chat, newest first. `before` is the id (`rowID`) of a message already read:
    /// only those older than it come back, so a chat of any length can be read in pages.
    public func readHistory(chat: String, limit: Int = 30, before: Int64? = nil) throws -> [AppleMessageItem] {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }
        return try fetchMessages(db: db, chatRowID: try resolveChat(db: db, chat), limit: limit, before: before)
    }

    /// The newest `limit` messages whose text has `query` in it, whatever its case, in every chat or in `chat` alone.
    /// The text is often only in `attributedBody`, which SQL can't search, so every message is decoded and compared.
    public func searchMessages(query: String, chat: String? = nil, limit: Int = 15) throws -> [AppleMessageItem] {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !needle.isEmpty else { return [] }
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }
        let chatRowID = try chat.map { try resolveChat(db: db, $0) }
        return try fetchMessages(db: db, chatRowID: chatRowID, limit: limit, matching: needle)
    }

    private func resolveChat(db: OpaquePointer, _ chat: String) throws -> Int64 {
        let trimmedChat = chat.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedChat.isEmpty else {
            throw AppleStoreError.notFound("Apple Messages chat identifier is empty.")
        }
        let sql = """
        SELECT ROWID FROM chat
        WHERE CAST(ROWID AS TEXT) = ?1 OR guid = ?1 OR chat_identifier = ?1
        LIMIT 1;
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_text(stmt, 1, trimmedChat, -1, sqliteTransient)
        guard sqlite3_step(stmt) == SQLITE_ROW else {
            throw AppleStoreError.notFound("Apple Messages chat not found: \(trimmedChat)")
        }
        return sqlite3_column_int64(stmt, 0)
    }

    private func fetchMessages(
        db: OpaquePointer,
        chatRowID: Int64?,
        limit: Int,
        before: Int64? = nil,
        matching needle: String? = nil
    ) throws -> [AppleMessageItem] {
        let cap = max(1, min(limit, 200))
        let chatCols = ReadOnlySQLite.columnNames(db, table: "chat")
        let msgCols = ReadOnlySQLite.columnNames(db, table: "message")
        let chatServiceExpr = chatCols.contains("service_name") ? "COALESCE(c.service_name, 'iMessage')" : "'iMessage'"
        let bodyExpr = msgCols.contains("attributedbody") ? "m.attributedBody" : "NULL"
        let readExpr = msgCols.contains("is_read") ? "COALESCE(m.is_read, 0)" : "0"
        let serviceExpr = msgCols.contains("service") ? "COALESCE(m.service, \(chatServiceExpr))" : chatServiceExpr

        // Row ids are integers of ours, not text from outside: they go into the statement as they are.
        var scope = messageFilterSQL(columns: msgCols)
        if let chatRowID { scope += " AND cmj.chat_id = \(chatRowID)" }
        if let before {
            guard messageExists(db: db, rowID: before) else {
                throw AppleStoreError.notFound("Apple Messages message not found: \(before)")
            }
            scope += " AND (m.date, m.ROWID) < (SELECT date, ROWID FROM message WHERE ROWID = \(before))"
        }

        let sql = """
        SELECT
            m.ROWID,
            COALESCE(m.guid, CAST(m.ROWID AS TEXT)),
            m.text,
            \(bodyExpr),
            m.date,
            COALESCE(m.is_from_me, 0),
            \(readExpr),
            \(serviceExpr),
            h.id,
            c.ROWID,
            COALESCE(c.guid, CAST(c.ROWID AS TEXT)),
            COALESCE(c.chat_identifier, '')
        FROM message m
        INNER JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
        INNER JOIN chat c ON c.ROWID = cmj.chat_id
        LEFT JOIN handle h ON m.handle_id = h.ROWID
        WHERE 1 = 1 \(scope)
        ORDER BY m.date DESC, m.ROWID DESC;
        """

        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }

        var items: [AppleMessageItem] = []
        while items.count < cap, sqlite3_step(stmt) == SQLITE_ROW {
            let rowID = sqlite3_column_int64(stmt, 0)
            let text = Self.extractMessageText(
                text: ReadOnlySQLite.text(stmt, column: 2),
                attributedBody: ReadOnlySQLite.blob(stmt, column: 3)
            ) ?? ""
            if let needle, text.range(of: needle, options: .caseInsensitive) == nil { continue }

            let isFromMe = (ReadOnlySQLite.int64(stmt, column: 5) ?? 0) != 0
            let isReadFlag = (ReadOnlySQLite.int64(stmt, column: 6) ?? 0) != 0
            let itemChatRowID = sqlite3_column_int64(stmt, 9)
            let chatGUID = ReadOnlySQLite.text(stmt, column: 10) ?? String(itemChatRowID)
            let chatIdentifier = ReadOnlySQLite.text(stmt, column: 11) ?? ""
            let handleID = ReadOnlySQLite.text(stmt, column: 8)

            items.append(AppleMessageItem(
                rowID: rowID,
                guid: ReadOnlySQLite.text(stmt, column: 1) ?? String(rowID),
                chatRowID: itemChatRowID,
                chatGUID: chatGUID,
                chatIdentifier: chatIdentifier,
                sender: isFromMe ? "me" : (handleID ?? (chatIdentifier.isEmpty ? chatGUID : chatIdentifier)),
                isFromMe: isFromMe,
                isRead: isFromMe || isReadFlag,
                sentAtMs: Self.appleTimestampToUnixMs(ReadOnlySQLite.int64(stmt, column: 4)),
                serviceName: ReadOnlySQLite.text(stmt, column: 7) ?? "iMessage",
                text: text,
                deepLink: MacDeepLink.messages(chatIdentifier: chatGUID)?.absoluteString
            ))
        }
        return items
    }

    private func messageExists(db: OpaquePointer, rowID: Int64) -> Bool {
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, "SELECT 1 FROM message WHERE ROWID = ?;", -1, &stmt, nil) == SQLITE_OK, let stmt else {
            return false
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int64(stmt, 1, rowID)
        return sqlite3_step(stmt) == SQLITE_ROW
    }

    public static func extractMessageText(text: String?, attributedBody: Data?) -> String? {
        if let text, let cleaned = AppleAttributedBodyDecoder.cleanMessageText(text) {
            return cleaned
        }
        if let attributedBody, let decoded = AppleAttributedBodyDecoder.decodeText(from: attributedBody) {
            return decoded
        }
        return nil
    }

    private func messageFilterSQL(columns: Set<String>) -> String {
        var clauses: [String] = []
        if columns.contains("item_type") {
            clauses.append("COALESCE(m.item_type, 0) = 0")
        }
        if columns.contains("associated_message_type") {
            clauses.append("COALESCE(m.associated_message_type, 0) = 0")
        }
        guard !clauses.isEmpty else { return "" }
        return "AND " + clauses.joined(separator: " AND ")
    }

    private func fetchParticipants(db: OpaquePointer, chatRowID: Int64) -> [String] {
        guard ReadOnlySQLite.tableExists(db, name: "chat_handle_join"),
              ReadOnlySQLite.tableExists(db, name: "handle")
        else {
            return []
        }
        let sql = """
        SELECT h.id
        FROM handle h
        INNER JOIN chat_handle_join chj ON chj.handle_id = h.ROWID
        WHERE chj.chat_id = ?
        ORDER BY h.ROWID ASC;
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            return []
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int64(stmt, 1, chatRowID)

        var out: [String] = []
        while sqlite3_step(stmt) == SQLITE_ROW {
            if let handle = ReadOnlySQLite.text(stmt, column: 0), !handle.isEmpty, !out.contains(handle) {
                out.append(handle)
            }
        }
        return out
    }

    private func fetchLastMessageSummary(
        db: OpaquePointer,
        rowID: Int64,
        hasAttributedBody: Bool
    ) -> (text: String?, sentAtMs: Int64?, isFromMe: Bool)? {
        let bodyExpr = hasAttributedBody ? "attributedBody" : "NULL"
        let sql = "SELECT text, \(bodyExpr), date, COALESCE(is_from_me, 0) FROM message WHERE ROWID = ? LIMIT 1;"
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            return nil
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int64(stmt, 1, rowID)
        guard sqlite3_step(stmt) == SQLITE_ROW else {
            return nil
        }
        let rawText = ReadOnlySQLite.text(stmt, column: 0)
        let blob = ReadOnlySQLite.blob(stmt, column: 1)
        let rawDate = ReadOnlySQLite.int64(stmt, column: 2)
        let isFromMe = (ReadOnlySQLite.int64(stmt, column: 3) ?? 0) != 0
        return (
            text: Self.extractMessageText(text: rawText, attributedBody: blob),
            sentAtMs: Self.appleTimestampToUnixMs(rawDate),
            isFromMe: isFromMe
        )
    }
}

// MARK: - Doctor CLI Allowlist (Zero Unofficial 3rd-Party Mac Wrappers)

public enum AppleDoctorCatalog {
    /// Core Ghost daemons + built-in macOS CLIs + official upstream optional CLIs checked by `icloud doctor`.
    public static let checkedTools: [String] = [
        "ghostd",
        "for-youd",
        "litert-lm",
        "shortcuts",
        "mdfind",
        "gwscli",
        "gh",
        "hey",
    ]
}
