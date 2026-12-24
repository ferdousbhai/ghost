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

    public func listMessages(limit: Int = 25, mailboxFilter: String? = nil) throws -> [AppleMailMessage] {
        try queryMessages(searchQuery: nil, mailboxFilter: mailboxFilter, rowID: nil, limit: max(1, min(limit, 200)))
    }

    public func searchMessages(query: String, limit: Int = 25) throws -> [AppleMailMessage] {
        try queryMessages(searchQuery: query, mailboxFilter: nil, rowID: nil, limit: max(1, min(limit, 200)))
    }

    public func readMessage(rowID: Int64) throws -> AppleMailMessageDetail {
        let matches = try queryMessages(searchQuery: nil, mailboxFilter: nil, rowID: rowID, limit: 1)
        guard var msg = matches.first else {
            throw AppleStoreError.notFound("Mail message ROWID \(rowID) not found.")
        }

        if let emlxURL = findEMLXFile(rowID: rowID), let data = try? Data(contentsOf: emlxURL) {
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
        rowID: Int64?,
        limit: Int
    ) throws -> [AppleMailMessage] {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }

        let msgCols = ReadOnlySQLite.columnNames(db, table: "messages")
        let hasSummaries = ReadOnlySQLite.tableExists(db, name: "summaries") && msgCols.contains("summary")
        let hasDeleted = msgCols.contains("deleted")
        let hasMessageID = msgCols.contains("message_id")
        let hasFlagged = msgCols.contains("flagged")
        let hasRead = msgCols.contains("read")

        let msgIDExpr = hasMessageID ? "CAST(m.message_id AS TEXT)" : "NULL"
        let readExpr = hasRead ? "COALESCE(m.read, 0)" : "0"
        let flaggedExpr = hasFlagged ? "COALESCE(m.flagged, 0)" : "0"
        let summaryJoin = hasSummaries ? "LEFT JOIN summaries sm ON m.summary = sm.ROWID" : ""
        let summaryExpr = hasSummaries ? "sm.summary" : "NULL"

        var conditions: [String] = []
        if hasDeleted {
            conditions.append("COALESCE(m.deleted, 0) = 0")
        }
        var bindings: [String] = []
        if let rowID {
            conditions.append("m.ROWID = \(rowID)")
        }
        if let mailboxFilter, !mailboxFilter.isEmpty {
            conditions.append("mb.url LIKE ?")
            bindings.append("%\(mailboxFilter)%")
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
          AND (n.ZIDENTIFIER = ? OR CAST(n.Z_PK AS TEXT) = ?)
        LIMIT 1;
        """

        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }

        sqlite3_bind_text(stmt, 1, identifierOrPK, -1, sqliteTransient)
        sqlite3_bind_text(stmt, 2, identifierOrPK, -1, sqliteTransient)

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
