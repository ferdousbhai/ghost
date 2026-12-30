import Darwin
import Foundation

public enum GhostSourceHow: String, Codable, Equatable, Sendable {
    case read
    case listed
}

public enum GhostSourcesError: Error, LocalizedError, Equatable, Sendable {
    case invalidEntry(String)
    case insecureFile(String)
    case ioFailed(String)

    public var errorDescription: String? {
        switch self {
        case .invalidEntry(let msg): return msg
        case .insecureFile(let msg): return msg
        case .ioFailed(let msg): return msg
        }
    }
}

/// Exact `GHOST_SOURCES` JSONL contract matching `packages/daemon/src/sources.rs`.
public struct GhostSourceEntry: Codable, Equatable, Sendable {
    public let app: String
    public let id: String
    public let how: GhostSourceHow
    public let title: String
    public let from: String?
    public let at: Int64?
    public let text: String?

    public init?(
        app: String,
        id: String,
        how: GhostSourceHow,
        title: String,
        from: String? = nil,
        at: Int64? = nil,
        text: String? = nil
    ) {
        guard let cleanApp = Self.clip(app, limit: 40),
              cleanApp.utf8.allSatisfy({ b in
                  (b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9")) ||
                  (b >= UInt8(ascii: "A") && b <= UInt8(ascii: "Z")) ||
                  (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "z")) ||
                  b == UInt8(ascii: "-")
              })
        else {
            return nil
        }

        let trimmedID = id.trimmingCharacters(in: .whitespaces)
        guard !id.isEmpty,
              id.utf8.count <= 1_000,
              !trimmedID.hasPrefix("-"),
              !id.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) })
        else {
            return nil
        }

        guard let cleanTitle = Self.clip(title, limit: 160) else {
            return nil
        }

        self.app = cleanApp
        self.id = id
        self.how = how
        self.title = cleanTitle
        self.from = from.flatMap { Self.clip($0, limit: 80) }
        self.at = at
        self.text = text.flatMap { Self.clip($0, limit: 240) }
    }

    public static func clip(_ raw: String, limit: Int) -> String? {
        let collapsed = raw
            .split(whereSeparator: { $0.isWhitespace || $0.isNewline })
            .joined(separator: " ")
        guard !collapsed.isEmpty else { return nil }
        if collapsed.count <= limit {
            return collapsed
        }
        return String(collapsed.prefix(limit))
    }
}

public enum GhostSourcesWriter {
    public static let envVariable = "GHOST_SOURCES"
    public static let maxLineBytes = 8_000

    /// Encodes a single `GhostSourceEntry` to compact single-line JSON strictly <= 8,000 UTF-8 bytes.
    public static func encodeLine(_ entry: GhostSourceEntry) throws -> Data {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        var line = try encoder.encode(entry)
        if line.count <= maxLineBytes {
            return line
        }

        // Defensively trim optional text / from / title if multibyte UTF-8 characters push over 8,000 bytes.
        var reducedText = entry.text
        var reducedFrom = entry.from
        var reducedTitle = entry.title
        while line.count > maxLineBytes {
            if let t = reducedText, !t.isEmpty {
                reducedText = t.count > 16 ? String(t.prefix(t.count / 2)) : nil
            } else if let f = reducedFrom, !f.isEmpty {
                reducedFrom = f.count > 8 ? String(f.prefix(f.count / 2)) : nil
            } else if reducedTitle.count > 8 {
                reducedTitle = String(reducedTitle.prefix(reducedTitle.count / 2))
            } else {
                throw GhostSourcesError.invalidEntry("Serialized GHOST_SOURCES line exceeds \(maxLineBytes) bytes.")
            }
            guard let rebuilt = GhostSourceEntry(
                app: entry.app,
                id: entry.id,
                how: entry.how,
                title: reducedTitle,
                from: reducedFrom,
                at: entry.at,
                text: reducedText
            ) else {
                throw GhostSourcesError.invalidEntry("Cannot shrink GHOST_SOURCES entry within \(maxLineBytes) bytes.")
            }
            line = try encoder.encode(rebuilt)
        }
        return line
    }

    /// Appends entries to `fileURL` enforcing owner-only `0600` permissions and refusing symlinks.
    public static func append(_ entries: [GhostSourceEntry], to fileURL: URL) throws {
        guard !entries.isEmpty else { return }

        var payload = Data()
        for entry in entries {
            let line = try encodeLine(entry)
            payload.append(line)
            payload.append(UInt8(ascii: "\n"))
        }

        let path = fileURL.path
        let parent = fileURL.deletingLastPathComponent()
        if !FileManager.default.fileExists(atPath: parent.path) {
            try FileManager.default.createDirectory(
                at: parent,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        }

        let fd = Darwin.open(path, O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW, mode_t(0o600))
        if fd < 0 {
            if errno == ELOOP {
                throw GhostSourcesError.insecureFile("Refusing to write GHOST_SOURCES symlink: \(path)")
            }
            throw GhostSourcesError.ioFailed("Cannot open \(path): \(String(cString: strerror(errno)))")
        }
        defer { Darwin.close(fd) }

        var st = stat()
        guard fstat(fd, &st) == 0 else {
            throw GhostSourcesError.ioFailed("Cannot stat \(path): \(String(cString: strerror(errno)))")
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            throw GhostSourcesError.insecureFile("GHOST_SOURCES target is not a regular file: \(path)")
        }
        guard st.st_uid == geteuid(), (st.st_mode & 0o077) == 0 else {
            throw GhostSourcesError.insecureFile("GHOST_SOURCES file must be owner-only (mode 0600): \(path)")
        }

        try payload.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var written = 0
            while written < raw.count {
                let n = Darwin.write(fd, base.advanced(by: written), raw.count - written)
                if n < 0 {
                    if errno == EINTR { continue }
                    throw GhostSourcesError.ioFailed("Write failed for \(path): \(String(cString: strerror(errno)))")
                }
                written += n
            }
        }
    }

    /// Appends entries to `$GHOST_SOURCES` when set; no-ops silently otherwise.
    public static func appendFromEnvironment(
        _ entries: [GhostSourceEntry],
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) {
        guard !entries.isEmpty,
              let path = environment[envVariable]?.trimmingCharacters(in: .whitespacesAndNewlines),
              !path.isEmpty
        else {
            return
        }
        try? append(entries, to: URL(fileURLWithPath: path))
    }
}

// MARK: - Native macOS Deep Links

public enum MacDeepLink {
    private static let messageAllowed: CharacterSet = {
        var set = CharacterSet.urlHostAllowed
        set.remove(charactersIn: "<>@/?#[]")
        return set
    }()

    private static let queryValueAllowed: CharacterSet = {
        var set = CharacterSet.urlQueryAllowed
        set.remove(charactersIn: "&=?+#")
        return set
    }()

    private static let pathSegmentAllowed: CharacterSet = {
        var set = CharacterSet.urlPathAllowed
        set.remove(charactersIn: "/?#")
        return set
    }()

    /// `message://%3Cmessage-id%40host%3E`
    public static func mail(messageID: String) -> URL? {
        let trimmed = messageID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let angleBracketed: String
        if trimmed.hasPrefix("<") && trimmed.hasSuffix(">") {
            angleBracketed = trimmed
        } else {
            angleBracketed = "<\(trimmed)>"
        }
        guard let encoded = angleBracketed.addingPercentEncoding(withAllowedCharacters: messageAllowed) else {
            return nil
        }
        return URL(string: "message://\(encoded)")
    }

    /// `messages://open?chat=<encoded>`
    public static func messages(chatIdentifier: String) -> URL? {
        let trimmed = chatIdentifier.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let encoded = trimmed.addingPercentEncoding(withAllowedCharacters: queryValueAllowed)
        else {
            return nil
        }
        return URL(string: "messages://open?chat=\(encoded)")
    }

    /// `whatsapp://send?phone=<digits>`, which opens the chat and sends nothing; nil for a group, which has no link.
    public static func whatsapp(chatIdentifier: String) -> URL? {
        guard chatIdentifier.hasSuffix("@s.whatsapp.net"), let user = chatIdentifier.split(separator: "@").first,
              user.allSatisfy({ ("0"..."9").contains($0) })
        else {
            return nil
        }
        return URL(string: "whatsapp://send?phone=\(user)")
    }

    /// `sgnl://signal.me/#p/+<digits>`; nil for a chat without a phone number.
    public static func signal(chatIdentifier: String) -> URL? {
        guard chatIdentifier.hasPrefix("+"), chatIdentifier.count > 1, chatIdentifier.dropFirst().allSatisfy({ ("0"..."9").contains($0) }) else {
            return nil
        }
        return URL(string: "sgnl://signal.me/#p/\(chatIdentifier)")
    }

    /// `mobilenotes://showNote?identifier=<encoded>`
    public static func note(identifier: String) -> URL? {
        let trimmed = identifier.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let encoded = trimmed.addingPercentEncoding(withAllowedCharacters: queryValueAllowed)
        else {
            return nil
        }
        return URL(string: "mobilenotes://showNote?identifier=\(encoded)")
    }

    /// `x-apple-reminderkit://REMCDReminder/<encoded>`
    public static func reminder(identifier: String) -> URL? {
        let trimmed = identifier.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let encoded = trimmed.addingPercentEncoding(withAllowedCharacters: pathSegmentAllowed)
        else {
            return nil
        }
        return URL(string: "x-apple-reminderkit://REMCDReminder/\(encoded)")
    }

    /// `ical://ekevent/<encoded>`
    public static func calendarEvent(identifier: String) -> URL? {
        let trimmed = identifier.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let encoded = trimmed.addingPercentEncoding(withAllowedCharacters: pathSegmentAllowed)
        else {
            return nil
        }
        return URL(string: "ical://ekevent/\(encoded)")
    }

    /// `file:///path/to/file`
    public static func file(path: String) -> URL? {
        let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.hasPrefix("/") else { return nil }
        return URL(fileURLWithPath: trimmed)
    }

    /// Resolves any `GhostSourceCard` into a native clickable macOS URL when possible.
    public static func url(for card: GhostSourceCard) -> URL? {
        let rawID = card.id
        if rawID.hasPrefix("message://") ||
            rawID.hasPrefix("messages://") ||
            rawID.hasPrefix("mobilenotes://") ||
            rawID.hasPrefix("x-apple-reminderkit://") ||
            rawID.hasPrefix("ical://") ||
            rawID.hasPrefix("https://") ||
            rawID.hasPrefix("file://") {
            return URL(string: rawID)
        }
        if rawID.hasPrefix("mail:") {
            return mail(messageID: String(rawID.dropFirst(5)))
        }
        if rawID.hasPrefix("messages:") {
            return messages(chatIdentifier: String(rawID.dropFirst(9)))
        }
        if rawID.hasPrefix("whatsapp:") {
            return whatsapp(chatIdentifier: String(rawID.dropFirst(9)))
        }
        if rawID.hasPrefix("signal:") {
            return signal(chatIdentifier: String(rawID.dropFirst(7)))
        }
        if rawID.hasPrefix("notes:") {
            return note(identifier: String(rawID.dropFirst(6)))
        }
        if rawID.hasPrefix("note:") {
            return note(identifier: String(rawID.dropFirst(5)))
        }
        if rawID.hasPrefix("calendar:") {
            return calendarEvent(identifier: String(rawID.dropFirst(9)))
        }
        if rawID.hasPrefix("cal:") {
            return calendarEvent(identifier: String(rawID.dropFirst(4)))
        }
        if rawID.hasPrefix("reminders:") {
            return reminder(identifier: String(rawID.dropFirst(10)))
        }
        if rawID.hasPrefix("reminder:") {
            return reminder(identifier: String(rawID.dropFirst(9)))
        }
        if rawID.hasPrefix("chat:") {
            return messages(chatIdentifier: String(rawID.dropFirst(5)))
        }
        if rawID.hasPrefix("file:") {
            return file(path: String(rawID.dropFirst(5)))
        }

        switch card.app.lowercased() {
        case "apple-mail", "mail":
            return mail(messageID: rawID)
        case "apple-messages", "messages":
            return messages(chatIdentifier: rawID)
        case "apple-notes", "notes":
            return note(identifier: rawID)
        case "apple-reminders", "reminders":
            return reminder(identifier: rawID)
        case "apple-calendar", "calendar":
            return calendarEvent(identifier: rawID)
        case "files", "mdfind":
            return file(path: rawID)
        default:
            if rawID.hasPrefix("/") {
                return file(path: rawID)
            }
            return nil
        }
    }
}
